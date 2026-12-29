use super::*;
use std::collections::VecDeque;

pub(crate) const WAVE_FORMAT_PCM: u16 = 1;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WHDR_DONE: u32 = 0x0000_0001;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const CALLBACK_NULL: u32 = 0;
pub(crate) const BUF_COUNT: usize = 4;
pub(crate) const BUF_BYTES: usize = 1600;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WaveFormatEx {
    pub w_format_tag: u16,
    pub n_channels: u16,
    pub n_samples_per_sec: u32,
    pub n_avg_bytes_per_sec: u32,
    pub n_block_align: u16,
    pub w_bits_per_sample: u16,
    pub cb_size: u16,
}

impl WaveFormatEx {
    pub(crate) fn pcm16_mono() -> Self {
        Self {
            w_format_tag: WAVE_FORMAT_PCM,
            n_channels: CHANNELS,
            n_samples_per_sec: SAMPLE_RATE,
            n_avg_bytes_per_sec: SAMPLE_RATE * u32::from(CHANNELS) * 2,
            n_block_align: CHANNELS * 2,
            w_bits_per_sample: BITS_PER_SAMPLE,
            cb_size: 0,
        }
    }
}

/// WinMM's `WAVEHDR` ABI with atomics for the fields the driver updates while
/// it owns the buffer. The layout is unchanged; polling uses acquire loads.
#[repr(C)]
pub(crate) struct WaveHdr {
    pub lp_data: *mut u8,
    pub dw_buffer_length: u32,
    pub dw_bytes_recorded: AtomicU32,
    pub dw_user: usize,
    pub dw_flags: AtomicU32,
    pub dw_loops: u32,
    pub lp_next: *mut WaveHdr,
    pub reserved: usize,
}

pub(crate) trait WinmmDriver {
    fn open(&mut self, format: &WaveFormatEx) -> std::result::Result<(), u32>;
    fn prepare(&mut self, index: usize) -> std::result::Result<(), u32>;
    fn add_buffer(&mut self, index: usize) -> std::result::Result<(), u32>;
    fn start(&mut self) -> std::result::Result<(), u32>;
    fn reset(&mut self) -> std::result::Result<(), u32>;
    fn unprepare(&mut self, index: usize) -> std::result::Result<(), u32>;
    fn close(&mut self) -> std::result::Result<(), u32>;
    /// Copies a completed buffer into `out` and returns the driver's recorded
    /// byte count, or `None` while the buffer is still owned by the driver.
    fn completed(&mut self, index: usize, out: &mut [u8]) -> Option<usize>;
    fn sleep(&mut self, duration: Duration);
    fn elapsed_ms(&mut self) -> u32;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WinmmFailure {
    pub operation: String,
    pub code: u32,
}

impl std::fmt::Display for WinmmFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed (winmm error {})", self.operation, self.code)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WinmmSessionError {
    pub first: WinmmFailure,
    pub additional: Vec<WinmmFailure>,
}

impl std::fmt::Display for WinmmSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.first)?;
        for failure in &self.additional {
            write!(f, "; {failure}")?;
        }
        Ok(())
    }
}

impl std::error::Error for WinmmSessionError {}

fn failure(operation: impl Into<String>, code: u32) -> WinmmFailure {
    WinmmFailure {
        operation: operation.into(),
        code,
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub(crate) fn record_capture<D: WinmmDriver>(
    driver: &mut D,
    stop_flag: &AtomicBool,
    cancel_flag: &AtomicBool,
    vad_done: &AtomicBool,
    level_milli: &AtomicU32,
    elapsed_ms: &AtomicU32,
    samples: &Mutex<Vec<i16>>,
    vad_auto: bool,
    vad_silence_ms: u32,
    max_ms: u32,
) -> std::result::Result<(), WinmmSessionError> {
    let format = WaveFormatEx::pcm16_mono();
    let mut prepared = [false; BUF_COUNT];
    let mut order: VecDeque<usize> = VecDeque::with_capacity(BUF_COUNT);
    let mut opened = false;
    let mut started = false;
    let mut first: Option<WinmmFailure> = None;

    if let Err(code) = driver.open(&format) {
        first = Some(failure("waveInOpen", code));
    } else {
        opened = true;
        for (index, slot) in prepared.iter_mut().enumerate() {
            if let Err(code) = driver.prepare(index) {
                first = Some(failure(format!("waveInPrepareHeader[{index}]"), code));
                break;
            }
            *slot = true;
            if let Err(code) = driver.add_buffer(index) {
                first = Some(failure(format!("waveInAddBuffer[{index}]"), code));
                break;
            }
            order.push_back(index);
        }
        if first.is_none() {
            match driver.start() {
                Ok(()) => started = true,
                Err(code) => first = Some(failure("waveInStart", code)),
            }
        }
    }

    if opened && first.is_none() {
        let mut vad = VadTracker::new(vad_auto, vad_silence_ms);
        let mut scratch = [0u8; BUF_BYTES];
        'outer: loop {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let ms = driver.elapsed_ms();
            elapsed_ms.store(ms, Ordering::Relaxed);
            if ms >= max_ms {
                vad_done.store(true, Ordering::Relaxed);
                stop_flag.store(true, Ordering::SeqCst);
                break;
            }
            let mut processed_any = false;
            while let Some(&index) = order.front() {
                let Some(recorded) = driver.completed(index, &mut scratch) else {
                    break;
                };
                order.pop_front();
                processed_any = true;
                let valid = recorded.min(BUF_BYTES);
                let mut chunk = Vec::with_capacity(valid / 2);
                for pair in scratch[..valid].as_chunks::<2>().0 {
                    chunk.push(i16::from_le_bytes([pair[0], pair[1]]));
                }
                let (rms, trigger) = vad.push(&chunk);
                level_milli.store((rms * 1000.0).min(1000.0) as u32, Ordering::Relaxed);
                if !cancel_flag.load(Ordering::Relaxed)
                    && let Ok(mut guard) = samples.lock()
                {
                    guard.extend_from_slice(&chunk);
                }
                if trigger {
                    vad_done.store(true, Ordering::Relaxed);
                    stop_flag.store(true, Ordering::SeqCst);
                    break 'outer;
                }
                if stop_flag.load(Ordering::Relaxed) || cancel_flag.load(Ordering::Relaxed) {
                    break 'outer;
                }
                let ms = driver.elapsed_ms();
                elapsed_ms.store(ms, Ordering::Relaxed);
                if ms >= max_ms {
                    vad_done.store(true, Ordering::Relaxed);
                    stop_flag.store(true, Ordering::SeqCst);
                    break 'outer;
                }
                match driver.add_buffer(index) {
                    Ok(()) => order.push_back(index),
                    Err(code) => {
                        first = Some(failure(format!("waveInAddBuffer[{index}]"), code));
                        break 'outer;
                    }
                }
            }
            if !processed_any {
                driver.sleep(Duration::from_millis(12));
            }
        }
    }

    let mut cleanup = Vec::new();
    if opened {
        let any_queued = !order.is_empty();
        let mut reset_ok = true;
        if started || any_queued {
            match driver.reset() {
                Ok(()) => order.clear(),
                Err(code) => {
                    reset_ok = false;
                    cleanup.push(failure("waveInReset", code));
                }
            }
        }
        if reset_ok {
            for (index, slot) in prepared.iter_mut().enumerate() {
                if *slot {
                    match driver.unprepare(index) {
                        Ok(()) => *slot = false,
                        Err(code) => cleanup.push(failure(
                            format!("waveInUnprepareHeader[{index}]"),
                            code,
                        )),
                    }
                }
            }
        }
        if let Err(code) = driver.close() {
            cleanup.push(failure("waveInClose", code));
        }
    }

    let mut failures = first.into_iter().chain(cleanup).collect::<Vec<_>>();
    if failures.is_empty() {
        Ok(())
    } else {
        stop_flag.store(true, Ordering::SeqCst);
        let first = failures.remove(0);
        Err(WinmmSessionError {
            first,
            additional: failures,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Clone)]
    struct Frame {
        data: Vec<u8>,
        reported: Option<usize>,
    }

    impl Frame {
        fn pcm(amplitude: i16, samples: usize) -> Self {
            let mut data = Vec::with_capacity(samples * 2);
            for _ in 0..samples {
                data.extend_from_slice(&amplitude.to_le_bytes());
            }
            Self {
                data,
                reported: None,
            }
        }
    }

    struct FakeWinmm {
        frames: VecDeque<Frame>,
        indexed_frames: Option<Vec<VecDeque<Frame>>>,
        release_wave: Option<(usize, Vec<(usize, Frame)>)>,
        in_driver: [bool; BUF_COUNT],
        calls: Vec<String>,
        submissions: usize,
        add_attempts: usize,
        frames_done: usize,
        elapsed: u32,
        frame_ms: u32,
        format_seen: Option<WaveFormatEx>,
        fail_open: Option<u32>,
        fail_prepare: Option<(usize, u32)>,
        fail_add_at: Option<(usize, u32)>,
        fail_start: Option<u32>,
        fail_reset: Option<u32>,
        fail_unprepare: Option<(usize, u32)>,
        fail_close: Option<u32>,
        stop_on_frame: Option<usize>,
        cancel_on_frame: Option<usize>,
        stop: Arc<AtomicBool>,
        cancel: Arc<AtomicBool>,
        max_sleeps: usize,
    }

    impl FakeWinmm {
        fn new(frames: Vec<Frame>) -> Self {
            Self {
                frames: frames.into(),
                indexed_frames: None,
                release_wave: None,
                in_driver: [false; BUF_COUNT],
                calls: Vec::new(),
                submissions: 0,
                add_attempts: 0,
                frames_done: 0,
                elapsed: 0,
                frame_ms: 50,
                format_seen: None,
                fail_open: None,
                fail_prepare: None,
                fail_add_at: None,
                fail_start: None,
                fail_reset: None,
                fail_unprepare: None,
                fail_close: None,
                stop_on_frame: None,
                cancel_on_frame: None,
                stop: Arc::new(AtomicBool::new(false)),
                cancel: Arc::new(AtomicBool::new(false)),
                max_sleeps: 10_000,
            }
        }

        fn schedule_indexed(&mut self, index: usize, frame: Frame) {
            let queues = self.indexed_frames.get_or_insert_with(|| {
                (0..BUF_COUNT).map(|_| VecDeque::new()).collect()
            });
            queues[index].push_back(frame);
        }

        fn schedule_wave_after(&mut self, after: usize, frames: Vec<(usize, Frame)>) {
            self.release_wave = Some((after, frames));
        }
    }

    impl WinmmDriver for FakeWinmm {
        fn open(&mut self, format: &WaveFormatEx) -> std::result::Result<(), u32> {
            self.calls.push("open".into());
            self.format_seen = Some(*format);
            if let Some(code) = self.fail_open {
                return Err(code);
            }
            Ok(())
        }

        fn prepare(&mut self, index: usize) -> std::result::Result<(), u32> {
            self.calls.push(format!("prepare[{index}]"));
            if let Some((fail_index, code)) = self.fail_prepare
                && fail_index == index
            {
                return Err(code);
            }
            Ok(())
        }

        fn add_buffer(&mut self, index: usize) -> std::result::Result<(), u32> {
            self.calls.push(format!("add[{index}]"));
            self.add_attempts += 1;
            if let Some((at, code)) = self.fail_add_at
                && self.add_attempts == at
            {
                return Err(code);
            }
            self.in_driver[index] = true;
            self.submissions += 1;
            Ok(())
        }

        fn start(&mut self) -> std::result::Result<(), u32> {
            self.calls.push("start".into());
            if let Some(code) = self.fail_start {
                return Err(code);
            }
            Ok(())
        }

        fn reset(&mut self) -> std::result::Result<(), u32> {
            self.calls.push("reset".into());
            if let Some(code) = self.fail_reset {
                return Err(code);
            }
            self.in_driver = [false; BUF_COUNT];
            Ok(())
        }

        fn unprepare(&mut self, index: usize) -> std::result::Result<(), u32> {
            self.calls.push(format!("unprepare[{index}]"));
            if let Some((fail_index, code)) = self.fail_unprepare
                && fail_index == index
            {
                return Err(code);
            }
            Ok(())
        }

        fn close(&mut self) -> std::result::Result<(), u32> {
            self.calls.push("close".into());
            if let Some(code) = self.fail_close {
                return Err(code);
            }
            Ok(())
        }

        fn completed(&mut self, index: usize, out: &mut [u8]) -> Option<usize> {
            if !self.in_driver[index] {
                return None;
            }
            let frame = if let Some(queues) = self.indexed_frames.as_mut() {
                queues[index].pop_front()?
            } else {
                self.frames.pop_front()?
            };
            self.in_driver[index] = false;
            self.frames_done += 1;
            self.elapsed += self.frame_ms;
            if matches!(self.release_wave.as_ref(), Some((after, _)) if *after == self.frames_done)
            {
                let (_, pending) = self.release_wave.take().expect("wave matched");
                let queues = self.indexed_frames.get_or_insert_with(|| {
                    (0..BUF_COUNT).map(|_| VecDeque::new()).collect()
                });
                for (queued_index, pending_frame) in pending {
                    queues[queued_index].push_back(pending_frame);
                }
            }
            let valid = frame.data.len().min(out.len());
            out[..valid].copy_from_slice(&frame.data[..valid]);
            if self.stop_on_frame == Some(self.frames_done) {
                self.stop.store(true, Ordering::SeqCst);
            }
            if self.cancel_on_frame == Some(self.frames_done) {
                self.cancel.store(true, Ordering::SeqCst);
            }
            Some(frame.reported.unwrap_or(frame.data.len()))
        }

        fn sleep(&mut self, duration: Duration) {
            self.calls.push("sleep".into());
            self.elapsed += duration.as_millis() as u32;
            self.max_sleeps = self.max_sleeps.saturating_sub(1);
            assert!(self.max_sleeps > 0, "capture loop failed to terminate");
        }

        fn elapsed_ms(&mut self) -> u32 {
            self.elapsed
        }
    }

    struct FakeRun {
        result: std::result::Result<(), WinmmSessionError>,
        stop: bool,
        cancel: bool,
        vad_done: bool,
        elapsed: u32,
        samples: Vec<i16>,
        calls: Vec<String>,
        submissions: usize,
        frames_done: usize,
        format: WaveFormatEx,
    }

    fn run_fake(
        fake: &mut FakeWinmm,
        vad_auto: bool,
        vad_silence_ms: u32,
        max_ms: u32,
    ) -> FakeRun {
        let stop = fake.stop.clone();
        let cancel = fake.cancel.clone();
        let vad_done = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU32::new(0));
        let elapsed = Arc::new(AtomicU32::new(0));
        let samples = Arc::new(Mutex::new(Vec::new()));
        let result = record_capture(
            fake,
            &stop,
            &cancel,
            &vad_done,
            &level,
            &elapsed,
            &samples,
            vad_auto,
            vad_silence_ms,
            max_ms,
        );
        let samples = std::mem::take(&mut *samples.lock().unwrap());
        FakeRun {
            result,
            stop: stop.load(Ordering::SeqCst),
            cancel: cancel.load(Ordering::SeqCst),
            vad_done: vad_done.load(Ordering::SeqCst),
            elapsed: elapsed.load(Ordering::SeqCst),
            samples,
            calls: fake.calls.clone(),
            submissions: fake.submissions,
            frames_done: fake.frames_done,
            format: fake.format_seen.expect("open called"),
        }
    }

    #[test]
    fn wavehdr_abi_and_format_are_preserved() {
        let format = WaveFormatEx::pcm16_mono();
        assert_eq!(format.w_format_tag, WAVE_FORMAT_PCM);
        assert_eq!(format.n_channels, 1);
        assert_eq!(format.n_samples_per_sec, 16_000);
        assert_eq!(format.n_avg_bytes_per_sec, 32_000);
        assert_eq!(format.n_block_align, 2);
        assert_eq!(format.w_bits_per_sample, 16);
        assert_eq!(format.cb_size, 0);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<WaveHdr>(), 48);
            assert_eq!(std::mem::align_of::<WaveHdr>(), 8);
            assert_eq!(std::mem::offset_of!(WaveHdr, lp_data), 0);
            assert_eq!(std::mem::offset_of!(WaveHdr, dw_buffer_length), 8);
            assert_eq!(std::mem::offset_of!(WaveHdr, dw_bytes_recorded), 12);
            assert_eq!(std::mem::offset_of!(WaveHdr, dw_user), 16);
            assert_eq!(std::mem::offset_of!(WaveHdr, dw_flags), 24);
            assert_eq!(std::mem::offset_of!(WaveHdr, dw_loops), 28);
            assert_eq!(std::mem::offset_of!(WaveHdr, lp_next), 32);
            assert_eq!(std::mem::offset_of!(WaveHdr, reserved), 40);
        }
    }

    #[test]
    fn win_p1_15_vad_fake_driver_contract_captures_13600_samples_in_20_submissions() {
        let mut frames = vec![Frame::pcm(1200, 800); 5];
        frames.extend((0..12).map(|_| Frame::pcm(0, 800)));
        let mut fake = FakeWinmm::new(frames);
        let run = run_fake(&mut fake, true, 600, 30_000);
        assert!(run.result.is_ok(), "{:?}", run.result);
        assert_eq!(run.format, WaveFormatEx::pcm16_mono());
        assert_eq!(run.samples.len(), 13_600);
        assert!(run.samples[..4000].iter().all(|&s| s == 1200));
        assert!(run.samples[4000..].iter().all(|&s| s == 0));
        assert_eq!(run.frames_done, 17);
        assert_eq!(run.submissions, 20, "4 initial + 16 requeues, trigger buffer not requeued");
        assert!(run.vad_done);
        assert!(run.stop);
        assert_eq!(run.calls.iter().filter(|c| *c == "reset").count(), 1);
        assert_eq!(run.calls.iter().filter(|c| *c == "close").count(), 1);
        for idx in 0..BUF_COUNT {
            assert_eq!(
                run.calls.iter().filter(|c| *c == &format!("unprepare[{idx}]")).count(),
                1
            );
        }
        let reset_pos = run.calls.iter().position(|c| c == "reset").unwrap();
        let unprepare_first = run
            .calls
            .iter()
            .position(|c| c == "unprepare[0]")
            .unwrap();
        let close_pos = run.calls.iter().position(|c| c == "close").unwrap();
        assert!(reset_pos < unprepare_first && unprepare_first < close_pos);
    }

    #[test]
    fn win_p1_15_startup_failures_report_first_error_and_clean_partial_init() {
        let mut fake = FakeWinmm::new(vec![]);
        fake.fail_open = Some(10);
        let run = run_fake(&mut fake, true, 600, 5_000);
        let error = run.result.unwrap_err();
        assert_eq!(error.first, failure("waveInOpen", 10));
        assert_eq!(run.calls, ["open"]);
        assert!(run.stop);

        let mut fake = FakeWinmm::new(vec![]);
        fake.fail_prepare = Some((2, 11));
        let run = run_fake(&mut fake, true, 600, 5_000);
        let error = run.result.unwrap_err();
        assert_eq!(error.first, failure("waveInPrepareHeader[2]", 11));
        assert_eq!(run.submissions, 2);
        assert_eq!(
            run.calls,
            [
                "open",
                "prepare[0]",
                "add[0]",
                "prepare[1]",
                "add[1]",
                "prepare[2]",
                "reset",
                "unprepare[0]",
                "unprepare[1]",
                "close"
            ]
        );

        let mut fake = FakeWinmm::new(vec![]);
        fake.fail_add_at = Some((2, 12));
        let run = run_fake(&mut fake, true, 600, 5_000);
        let error = run.result.unwrap_err();
        assert_eq!(error.first, failure("waveInAddBuffer[1]", 12));
        assert_eq!(run.submissions, 1);
        assert!(!run.calls.contains(&"start".to_string()));
        assert!(run.calls.contains(&"reset".to_string()));
        assert!(run.calls.contains(&"unprepare[1]".to_string()));
        assert_eq!(run.calls.last().map(String::as_str), Some("close"));

        let mut fake = FakeWinmm::new(vec![]);
        fake.fail_start = Some(13);
        let run = run_fake(&mut fake, true, 600, 5_000);
        let error = run.result.unwrap_err();
        assert_eq!(error.first, failure("waveInStart", 13));
        assert_eq!(run.submissions, 4);
        assert_eq!(run.calls.iter().filter(|c| c.starts_with("unprepare")).count(), 4);
        assert_eq!(run.calls.last().map(String::as_str), Some("close"));
    }

    #[test]
    fn win_p1_15_requeue_failure_preserves_first_error_and_cleanup_failures_follow() {
        let mut fake = FakeWinmm::new(vec![Frame::pcm(1200, 800); 6]);
        fake.fail_add_at = Some((5, 33));
        let run = run_fake(&mut fake, true, 600, 5_000);
        let error = run.result.unwrap_err();
        assert_eq!(error.first, failure("waveInAddBuffer[0]", 33));
        assert_eq!(run.samples.len(), 800);
        assert_eq!(run.frames_done, 1);
        assert_eq!(run.submissions, 4);
        assert!(run.calls.contains(&"reset".to_string()));
        assert_eq!(run.calls.iter().filter(|c| c.starts_with("unprepare")).count(), 4);
        assert_eq!(run.calls.last().map(String::as_str), Some("close"));
        assert!(run.stop);

        let mut fake = FakeWinmm::new(vec![Frame::pcm(1200, 800); 6]);
        fake.fail_add_at = Some((5, 33));
        fake.fail_reset = Some(21);
        fake.fail_close = Some(22);
        let run = run_fake(&mut fake, true, 600, 5_000);
        let error = run.result.unwrap_err();
        assert_eq!(error.first, failure("waveInAddBuffer[0]", 33));
        assert_eq!(
            error.additional,
            vec![failure("waveInReset", 21), failure("waveInClose", 22)]
        );
        assert_eq!(
            run.calls.iter().filter(|c| c.starts_with("unprepare")).count(),
            0,
            "reset failure means buffers may still be owned by WinMM"
        );
    }

    #[test]
    fn win_p1_15_cleanup_failures_are_reported_and_unprepare_attempts_continue() {
        let mut fake = FakeWinmm::new(vec![]);
        fake.stop.store(true, Ordering::SeqCst);
        fake.fail_reset = Some(21);
        let run = run_fake(&mut fake, true, 600, 5_000);
        let error = run.result.unwrap_err();
        assert_eq!(error.first, failure("waveInReset", 21));
        assert_eq!(run.calls.iter().filter(|c| *c == "close").count(), 1);
        assert_eq!(run.calls.iter().filter(|c| c.starts_with("unprepare")).count(), 0);

        let mut fake = FakeWinmm::new(vec![]);
        fake.stop.store(true, Ordering::SeqCst);
        fake.fail_unprepare = Some((1, 31));
        let run = run_fake(&mut fake, true, 600, 5_000);
        let error = run.result.unwrap_err();
        assert_eq!(error.first, failure("waveInUnprepareHeader[1]", 31));
        assert_eq!(
            run.calls
                .iter()
                .filter(|c| c.starts_with("unprepare"))
                .cloned()
                .collect::<Vec<_>>(),
            [
                "unprepare[0]",
                "unprepare[1]",
                "unprepare[2]",
                "unprepare[3]"
            ]
        );
        assert_eq!(run.calls.last().map(String::as_str), Some("close"));
    }

    #[test]
    fn win_p1_15_cancel_stop_odd_lengths_max_duration_and_vad_disabled() {
        let mut fake = FakeWinmm::new(vec![Frame::pcm(1200, 800); 6]);
        fake.cancel_on_frame = Some(2);
        let run = run_fake(&mut fake, true, 600, 5_000);
        assert!(run.result.is_ok(), "{:?}", run.result);
        assert_eq!(run.samples, vec![1200; 800], "canceled in-flight chunk not retained");
        assert_eq!(run.submissions, 5, "first frame requeued, canceled frame not");
        assert!(run.cancel);
        assert!(run.calls.contains(&"reset".to_string()));
        assert_eq!(run.calls.iter().filter(|c| c.starts_with("unprepare")).count(), 4);

        let odd = Frame {
            data: vec![0x34, 0x12, 0x7f],
            reported: None,
        };
        let mut data = Vec::with_capacity(BUF_BYTES);
        for _ in 0..(BUF_BYTES / 2) {
            data.extend_from_slice(&4660i16.to_le_bytes());
        }
        let oversized = Frame {
            data,
            reported: Some(99_999),
        };
        let mut fake = FakeWinmm::new(vec![odd, oversized]);
        fake.stop_on_frame = Some(2);
        let run = run_fake(&mut fake, true, 600, 5_000);
        assert!(run.result.is_ok(), "{:?}", run.result);
        assert_eq!(run.samples.len(), 801);
        assert!(run.samples.iter().all(|&sample| sample == 4660));

        let mut fake = FakeWinmm::new((0..40).map(|_| Frame::pcm(1200, 800)).collect());
        let run = run_fake(&mut fake, true, 600, 200);
        assert!(run.result.is_ok(), "{:?}", run.result);
        assert_eq!(run.samples.len(), 3200);
        assert_eq!(run.submissions, 7);
        assert_eq!(run.elapsed, 200);
        assert!(run.vad_done);
        assert!(run.stop);

        let mut fake = FakeWinmm::new(vec![
            Frame::pcm(1200, 800);
            5
        ]
        .into_iter()
        .chain((0..15).map(|_| Frame::pcm(0, 800)))
        .collect());
        fake.stop_on_frame = Some(20);
        let run = run_fake(&mut fake, false, 600, 30_000);
        assert!(run.result.is_ok(), "{:?}", run.result);
        assert_eq!(run.samples.len(), 16_000);
        assert!(!run.vad_done, "manual mode must ignore trailing silence");
        assert!(run.stop);
        assert_eq!(run.submissions, 23);
    }

    #[test]
    fn win_p1_15_completed_buffers_are_consumed_in_fifo_order_across_ring_wrap() {
        let mut fake = FakeWinmm::new(vec![]);
        fake.schedule_indexed(0, Frame::pcm(111, 10));
        fake.schedule_indexed(1, Frame::pcm(222, 10));
        fake.schedule_wave_after(
            2,
            vec![
                (2, Frame::pcm(333, 10)),
                (3, Frame::pcm(444, 10)),
                (0, Frame::pcm(555, 10)),
                (1, Frame::pcm(666, 10)),
            ],
        );
        fake.stop_on_frame = Some(6);
        let run = run_fake(&mut fake, false, 600, 60_000);
        assert!(run.result.is_ok(), "{:?}", run.result);
        let chunks: Vec<Vec<i16>> = run.samples.as_chunks::<10>().0.iter().map(|chunk| chunk.to_vec()).collect();
        assert_eq!(chunks.len(), 6, "{:?}", run.samples);
        for (chunk, expected) in chunks.iter().zip([111, 222, 333, 444, 555, 666]) {
            assert!(chunk.iter().all(|&sample| sample == expected), "{chunks:?}");
        }
    }

    #[test]
    fn win_p1_15_no_completed_buffers_reaches_max_duration_and_releases_cleanly() {
        let mut fake = FakeWinmm::new(vec![]);
        let run = run_fake(&mut fake, true, 600, 48);
        assert!(run.result.is_ok(), "{:?}", run.result);
        assert!(run.samples.is_empty());
        assert_eq!(run.submissions, 4);
        assert_eq!(run.elapsed, 48);
        assert!(run.vad_done);
        assert!(run.stop);
        assert_eq!(run.calls.iter().filter(|c| *c == "reset").count(), 1);
        assert_eq!(run.calls.iter().filter(|c| c.starts_with("unprepare")).count(), 4);
        assert_eq!(run.calls.iter().filter(|c| *c == "close").count(), 1);
    }
}
