use super::{Result, SAMPLE_RATE, frame_rms};

pub(super) const SPEECH_RMS: f32 = 0.015;
const FRAME: usize = SAMPLE_RATE as usize / 50;

#[derive(Default)]
pub(super) struct PreviewCursor(usize);

impl PreviewCursor {
    pub(super) fn next<'a>(&mut self, pcm: &'a [i16], max: usize) -> Option<&'a [i16]> {
        // Capture writes can split frames. Neither consume nor decode the unfinished tail.
        let end = pcm.len() / FRAME * FRAME;
        if self.0 > end { self.0 = 0; }
        let max = max / FRAME * FRAME;
        let start = end.saturating_sub(max);
        // The warm decoder rejects shorter input. Retain early speech until
        // enough complete frames (possibly padding silence) have arrived.
        if end - start < SAMPLE_RATE as usize / 3 { return None; }
        let new = &pcm[self.0.max(start)..end];
        self.0 = end;
        new.chunks_exact(FRAME).any(|f| frame_rms(f) >= SPEECH_RMS)
            .then_some(&pcm[start..end])
    }
}

fn split_point(pcm: &[i16], rate: usize) -> usize {
    let limit = rate.saturating_mul(27);
    if pcm.len() <= limit { return pcm.len(); }
    // Leave at least a second in the next chunk even for a 27s + 1 sample recording.
    let end = limit.min(pcm.len() - rate);
    let frame = (rate / 50).max(1);
    let mut cut = end;
    let mut best = SPEECH_RMS;
    for offset in (0..rate * 2).step_by(frame) {
        let pos = end - offset;
        let rms = frame_rms(&pcm[pos-frame..pos]);
        if rms < best {
            best = rms;
            cut = pos;
            if rms == 0.0 { break; }
        }
    }
    cut
}

pub(super) async fn transcribe<'a, F, Fut>(
    mut pcm: &'a [i16], rate: u32, mut decode: F,
) -> Result<(String, String, String)>
where
    F: FnMut(&'a [i16]) -> Fut,
    Fut: std::future::Future<Output = Result<(String, String, String)>>,
{
    if rate == 0 || pcm.is_empty() { return Err("invalid PCM input".into()); }
    let mut chunks = Vec::new();
    let mut language = String::new();
    let mut backend = String::new();
    let mut number = 0;
    while !pcm.is_empty() {
        let (part, rest) = pcm.split_at(split_point(pcm,rate as usize));
        pcm = rest;
        number += 1;
        // Long, completely silent pauses would cause false transcripts or a no-speech error.
        if part.iter().all(|&s| s == 0) { continue; }
        let (text, lang, source) = decode(part).await.map_err(|e| format!("Whisper 第 {number} 段识别失败：{e}"))?;
        if text.trim().is_empty() { return Err(format!("Whisper 第 {number} 段识别结果为空").into()); }
        chunks.push(text.trim().to_owned());
        if language.is_empty() { language = lang; }
        if backend.is_empty() { backend = source; }
        else if backend != source { backend = "local:whisper-mixed".into(); }
    }
    if chunks.is_empty() { return Err("未检测到有效语音内容".into()); }
    Ok((chunks.join(" "), language, backend))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_never_reuses_speech_across_partial_frames_or_long_silence() {
        let mut cursor = PreviewCursor::default();
        let mut pcm = vec![i16::MIN; 10*SAMPLE_RATE as usize+FRAME/2];
        let max = SAMPLE_RATE as usize*8;
        assert_eq!(cursor.next(&pcm,max).unwrap().len(),max);
        assert!(cursor.next(&pcm,max).is_none());
        pcm.extend_from_slice(&vec![0; FRAME/2]);
        assert!(cursor.next(&pcm,max).is_some());
        for _ in 0..500 {
            pcm.extend_from_slice(&[0; FRAME]);
            assert!(cursor.next(&pcm,max).is_none());
        }
        pcm.extend_from_slice(&[1024; FRAME]);
        assert!(cursor.next(&pcm,max).is_some());
        assert!(PreviewCursor::default().next(&[1024;FRAME],max).is_none());
        assert_eq!(pcm.len(),20*SAMPLE_RATE as usize+2*FRAME);
    }

    #[test]
    fn preview_waits_for_whole_frames_and_decoder_minimum() {
        let max = SAMPLE_RATE as usize * 8;
        let mut cursor = PreviewCursor::default();
        let pcm = vec![3000; 50 * FRAME];
        let mut ends = Vec::new();
        for n in (0..pcm.len()).step_by(7) {
            if let Some(part) = cursor.next(&pcm[..n], max) { ends.push(part.len()); }
        }
        assert_eq!(ends, (17..=49).map(|i| i * FRAME).collect::<Vec<_>>());
        let mut cursor = PreviewCursor::default();
        let mut short = vec![3000; 4 * FRAME];
        assert!(cursor.next(&short, max).is_none());
        short.resize(17 * FRAME - 1, 0);
        assert!(cursor.next(&short, max).is_none());
        short.push(0);
        assert_eq!(cursor.next(&short, max), Some(short.as_slice()));
        short.resize(18 * FRAME, 0);
        assert!(cursor.next(&short, max).is_none());
    }

    #[test]
    fn preview_expires_only_frames_outside_busy_window() {
        let rate = SAMPLE_RATE as usize;
        let mut pcm = vec![0; 10 * rate];
        pcm[rate..rate+FRAME].fill(3000);
        assert!(PreviewCursor::default().next(&pcm, 8 * rate).is_none());
        pcm[6*rate..6*rate+FRAME].fill(4000);
        let mut cursor = PreviewCursor::default();
        let snap = cursor.next(&pcm, 8 * rate).unwrap();
        assert_eq!(snap, &pcm[2*rate..]);
        assert!(cursor.next(&pcm, 8 * rate).is_none());
    }

    #[tokio::test]
    async fn whisper_silence_never_invokes_decoder() {
        let err = transcribe(&vec![0; 60*16000], 16000, |_| async {
            panic!("silent segment reached decoder")
        }).await.unwrap_err();
        assert!(err.to_string().contains("未检测到"));
    }

    #[tokio::test]
    async fn whisper_boundaries_round_trip_every_sample_in_order() {
        for rate in [16000usize, 44100] {
            for n in [27*rate-1,27*rate,27*rate+1,60*rate,122*rate+3] {
                let mut pcm:Vec<_>=(0..n).map(|i|(i%16384+1024) as i16).collect();
                if n>30*rate {pcm[26*rate-rate/50..26*rate].fill(0);}
                let mut cursor=0;
                let mut calls=0;
                let (text,lang,_)=transcribe(&pcm,rate as u32,|part|{
                    assert!(part.len()<=27*rate);
                    if n>30*rate && cursor==0 {assert_eq!(part.len(),26*rate);}
                    assert_eq!(part,&pcm[cursor..cursor+part.len()]);
                    cursor+=part.len(); calls+=1;
                    std::future::ready(Ok((format!("段{calls}"),"zh".into(),"local".into())))
                }).await.unwrap();
                assert_eq!(cursor,n);
                assert_eq!(calls,n.div_ceil(27*rate));
                assert_eq!(lang,"zh");
                assert_eq!(text.split_whitespace().count(),calls);
            }
        }
    }

    #[tokio::test]
    async fn whisper_failure_reports_segment_without_silent_truncation() {
        let mut calls=0;
        let err=transcribe(&vec![2000;60*16000],16000,|_| {
            calls+=1;
            std::future::ready(if calls==2 { Err("decoder failed".into()) } else {Ok(("一".into(),"zh".into(),"test".into()))})
        }).await.unwrap_err();
        assert_eq!(calls,2);
        assert!(err.to_string().contains("第 2 段"));
    }
}
