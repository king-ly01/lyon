use super::{Result, SAMPLE_RATE, frame_rms};

pub(crate) const SPEECH_RMS: f32 = 0.015;
const FRAME: usize = SAMPLE_RATE as usize / 50;

/// How often the rolling tail preview is re-transcribed while the user speaks.
pub const PREVIEW_INTERVAL_MS: u64 = 350;
/// Silence that ends a clause mid-speech (the user paused for a breath).
pub const PAUSE_COMMIT_MS: u32 = 400;
/// A clause is frozen at this length even mid-word so previews stay bounded.
pub const MAX_CLAUSE_MS: u32 = 9_000;

/// Decides what the streaming transcriber works on. `cursor` is the first
/// sample that is not yet frozen into the committed transcript; everything
/// before it is never decoded again.
#[derive(Default, Clone)]
pub(crate) struct ClauseCommitter {
    cursor: usize,
    /// Frames of speech in the current clause; 0 before the first voiced frame.
    speech_frames: u32,
    /// Silent frames after the last voiced frame in the clause.
    pause_frames: u32,
    /// Position (in samples) where the current clause began.
    clause_start: usize,
    /// Frame counter at the last committed clause, for the max-length cutoff.
    clause_frames: u32,
}

/// What the capture loop should do after feeding `ClauseCommitter::tick`.
/// `start..start+samples` is always relative to the buffer that was fed in.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Tick {
    /// Nothing new to decode.
    Idle,
    /// Decode the uncommitted tail for a live preview; it may still change.
    Preview { start: usize, samples: usize },
    /// The tail ended on a pause or hit the clause limit: decode it once more,
    /// freeze the text into the committed transcript and advance the cursor.
    Commit { start: usize, samples: usize, reason: CommitReason },
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum CommitReason {
    Pause,
    MaxClause,
}

impl ClauseCommitter {
    /// Feeds the whole capture buffer (it grows as the mic delivers) and returns
    /// the next action. Only frames at or after the committed cursor are read.
    pub(crate) fn tick(&mut self, pcm: &[i16]) -> Tick {
        let end = pcm.len() / FRAME * FRAME;
        if end < self.cursor {
            // A new recording reuses the buffer: start over.
            *self = Self::default();
        }
        while self.cursor + FRAME <= end {
            let frame = &pcm[self.cursor..self.cursor + FRAME];
            let voiced = frame_rms(frame) >= SPEECH_RMS;
            if voiced {
                if self.speech_frames == 0 {
                    self.clause_start = self.cursor;
                    self.clause_frames = 0;
                }
                self.speech_frames += 1;
                self.pause_frames = 0;
            } else if self.speech_frames > 0 {
                self.pause_frames += 1;
            }
            self.cursor += FRAME;
            if self.speech_frames > 0 {
                self.clause_frames += 1;
            }
            let paused = self.pause_frames >= PAUSE_COMMIT_MS / 20;
            let too_long = self.clause_frames >= MAX_CLAUSE_MS / 20;
            if paused || too_long {
                // The clause ends at the last voiced frame, not in the silence.
                let samples = self.cursor - self.pause_frames as usize * FRAME - self.clause_start;
                let start = self.clause_start;
                self.speech_frames = 0;
                self.pause_frames = 0;
                self.clause_start = self.cursor;
                self.clause_frames = 0;
                return Tick::Commit {
                    start,
                    samples,
                    reason: if paused { CommitReason::Pause } else { CommitReason::MaxClause },
                };
            }
        }
        if self.speech_frames == 0 {
            return Tick::Idle;
        }
        let tail_end = self.cursor - self.pause_frames as usize * FRAME;
        let samples = tail_end.saturating_sub(self.clause_start);
        if samples < FRAME {
            return Tick::Idle;
        }
        Tick::Preview { start: self.clause_start, samples }
    }

    /// The still-uncommitted tail for the final decode on stop: from the clause
    /// start to the last voiced frame, or `None` when nothing is pending.
    pub(crate) fn final_tail(&self) -> Option<(usize, usize)> {
        if self.speech_frames == 0 {
            return None;
        }
        let end = self.cursor - self.pause_frames as usize * FRAME;
        let samples = end.saturating_sub(self.clause_start);
        (samples >= FRAME).then_some((self.clause_start, samples))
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

pub(crate) async fn transcribe<'a, F, Fut>(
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
