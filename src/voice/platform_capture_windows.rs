use super::*;
use super::winmm_capture::{
    BUF_BYTES, BUF_COUNT, CALLBACK_NULL, WAVE_MAPPER, WaveFormatEx, WaveHdr, WHDR_DONE,
    WinmmDriver,
};
use std::cell::UnsafeCell;
use std::ffi::c_void;

#[link(name = "winmm")]
unsafe extern "system" {
    fn waveInGetNumDevs() -> u32;
    fn waveInOpen(
        phwi: *mut *mut c_void,
        u_device_id: u32,
        pwfx: *const WaveFormatEx,
        dw_callback: usize,
        dw_instance: usize,
        fdw_open: u32,
    ) -> u32;
    fn waveInPrepareHeader(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveInUnprepareHeader(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveInAddBuffer(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveInStart(hwi: *mut c_void) -> u32;
    fn waveInReset(hwi: *mut c_void) -> u32;
    fn waveInClose(hwi: *mut c_void) -> u32;
}

pub fn probe_capture_backend() -> Option<String> {
    let count = unsafe { waveInGetNumDevs() };
    if count > 0 {
        Some("winmm".into())
    } else {
        None
    }
}

pub fn missing_capture_help() -> String {
    "Windows 未检测到可用麦克风输入设备（waveInGetNumDevs = 0）。请检查系统声音输入设置，或使用 `/voice <音频路径>` 转写本地文件。".into()
}

struct RealWinmm {
    hwi: *mut c_void,
    backing: Option<Vec<Box<UnsafeCell<[u8; BUF_BYTES]>>>>,
    hdrs: Option<Vec<Box<UnsafeCell<WaveHdr>>>>,
    hdr_size: u32,
    opened: bool,
    prepared: usize,
    any_added: bool,
    reset_ok: bool,
    closed: bool,
    started: Option<Instant>,
}

impl RealWinmm {
    fn new() -> Self {
        let backing: Vec<Box<UnsafeCell<[u8; BUF_BYTES]>>> = (0..BUF_COUNT)
            .map(|_| Box::new(UnsafeCell::new([0u8; BUF_BYTES])))
            .collect();
        let hdrs = backing
            .iter()
            .map(|buffer| {
                Box::new(UnsafeCell::new(WaveHdr {
                    lp_data: buffer.get().cast::<u8>(),
                    dw_buffer_length: BUF_BYTES as u32,
                    dw_bytes_recorded: AtomicU32::new(0),
                    dw_user: 0,
                    dw_flags: AtomicU32::new(0),
                    dw_loops: 0,
                    lp_next: std::ptr::null_mut(),
                    reserved: 0,
                }))
            })
            .collect();
        Self {
            hwi: std::ptr::null_mut(),
            backing: Some(backing),
            hdrs: Some(hdrs),
            hdr_size: std::mem::size_of::<WaveHdr>() as u32,
            opened: false,
            prepared: 0,
            any_added: false,
            reset_ok: false,
            closed: false,
            started: None,
        }
    }

    // The driver owns the headers while buffers are queued; hand it raw pointers
    // only after clearing completion fields through atomics, never a live &mut.
    fn hdr_ptr(&self, index: usize) -> *mut WaveHdr {
        self.hdrs
            .as_ref()
            .map(|headers| headers[index].get())
            .unwrap_or(std::ptr::null_mut())
    }
}

impl WinmmDriver for RealWinmm {
    fn open(&mut self, format: &WaveFormatEx) -> std::result::Result<(), u32> {
        let mut hwi: *mut c_void = std::ptr::null_mut();
        let rc = unsafe {
            waveInOpen(
                &mut hwi,
                WAVE_MAPPER,
                format as *const WaveFormatEx,
                0,
                0,
                CALLBACK_NULL,
            )
        };
        if rc != 0 {
            return Err(rc);
        }
        if hwi.is_null() {
            return Err(0);
        }
        self.hwi = hwi;
        self.opened = true;
        Ok(())
    }

    fn prepare(&mut self, index: usize) -> std::result::Result<(), u32> {
        let header = self.hdr_ptr(index);
        let rc = unsafe { waveInPrepareHeader(self.hwi, header, self.hdr_size) };
        if rc == 0 {
            self.prepared += 1;
            Ok(())
        } else {
            Err(rc)
        }
    }

    fn add_buffer(&mut self, index: usize) -> std::result::Result<(), u32> {
        let header = self.hdr_ptr(index);
        if header.is_null() {
            return Err(0);
        }
        unsafe {
            (*header).dw_bytes_recorded.store(0, Ordering::Release);
            let flags = (*header).dw_flags.load(Ordering::Acquire);
            (*header).dw_flags.store(flags & !WHDR_DONE, Ordering::Release);
        }
        let rc = unsafe { waveInAddBuffer(self.hwi, header, self.hdr_size) };
        if rc == 0 {
            self.any_added = true;
            Ok(())
        } else {
            Err(rc)
        }
    }

    fn start(&mut self) -> std::result::Result<(), u32> {
        let rc = unsafe { waveInStart(self.hwi) };
        if rc == 0 {
            self.started = Some(Instant::now());
            Ok(())
        } else {
            Err(rc)
        }
    }

    fn reset(&mut self) -> std::result::Result<(), u32> {
        let rc = unsafe { waveInReset(self.hwi) };
        if rc == 0 {
            self.reset_ok = true;
            Ok(())
        } else {
            Err(rc)
        }
    }

    fn unprepare(&mut self, index: usize) -> std::result::Result<(), u32> {
        let header = self.hdr_ptr(index);
        let rc = unsafe { waveInUnprepareHeader(self.hwi, header, self.hdr_size) };
        if rc == 0 {
            self.prepared = self.prepared.saturating_sub(1);
            Ok(())
        } else {
            Err(rc)
        }
    }

    fn close(&mut self) -> std::result::Result<(), u32> {
        if self.hwi.is_null() {
            self.closed = true;
            return Ok(());
        }
        let rc = unsafe { waveInClose(self.hwi) };
        if rc == 0 {
            self.hwi = std::ptr::null_mut();
            self.closed = true;
            Ok(())
        } else {
            Err(rc)
        }
    }

    fn completed(&mut self, index: usize, out: &mut [u8]) -> Option<usize> {
        if self.hwi.is_null() || index >= BUF_COUNT {
            return None;
        }
        let headers = self.hdrs.as_ref()?;
        let header = headers[index].get();
        if unsafe { (*header).dw_flags.load(Ordering::Acquire) } & WHDR_DONE == 0 {
            return None;
        }
        let recorded =
            unsafe { (*header).dw_bytes_recorded.load(Ordering::Acquire) } as usize;
        let valid = recorded.min(BUF_BYTES).min(out.len());
        let backing = self.backing.as_ref()?;
        unsafe {
            std::ptr::copy_nonoverlapping(
                backing[index].get().cast::<u8>(),
                out.as_mut_ptr(),
                valid,
            );
        }
        Some(recorded)
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn elapsed_ms(&mut self) -> u32 {
        self.started
            .map(|started| started.elapsed().as_millis() as u32)
            .unwrap_or(0)
    }
}

impl Drop for RealWinmm {
    fn drop(&mut self) {
        // If WinMM never released the headers, freeing their memory could let the
        // driver write into freed buffers. Leak the allocations deliberately.
        let safe_to_free = !self.opened
            || (self.closed
                && self.prepared == 0
                && (!self.any_added || self.reset_ok));
        if !safe_to_free {
            if let Some(headers) = self.hdrs.take() {
                std::mem::forget(headers);
            }
            if let Some(backing) = self.backing.take() {
                std::mem::forget(backing);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn record_loop(
    _backend: &str,
    stop_flag: Arc<AtomicBool>,
    cancel_flag: Arc<AtomicBool>,
    vad_done: Arc<AtomicBool>,
    level_milli: Arc<AtomicU32>,
    elapsed_ms: Arc<AtomicU32>,
    samples: Arc<Mutex<Vec<i16>>>,
    vad_auto: bool,
    vad_silence_ms: u32,
    max_ms: u32,
) -> Result<()> {
    let mut driver = RealWinmm::new();
    winmm_capture::record_capture(
        &mut driver,
        &stop_flag,
        &cancel_flag,
        &vad_done,
        &level_milli,
        &elapsed_ms,
        &samples,
        vad_auto,
        vad_silence_ms,
        max_ms,
    )
    .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
}
