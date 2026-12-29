//! The file layer: the one place the program opens files and directories for its own
//! configuration and for the tools. On Unix a directory is a descriptor and everything
//! below it is reached with `openat` and `NOFOLLOW`, so no link on the way is followed and
//! no listing is redirected. On Windows a directory is a canonical path, and every
//! component of a chain is opened by path with `FILE_FLAG_OPEN_REPARSE_POINT`, then the
//! handle is asked what it is: only ordinary entries and explicit Cloud Files reparse
//! tags are accepted; symbolic links, junctions/mount points, unknown tags and anything
//! but the expected kind of entry are refused.
//!
//! The process layer lives here as well: the shell a command runs through, the tree a
//! child leads, and the signal that ends this program. The Unix arm of each is the system
//! call; the Windows arm is built from `std` and the few Win32 calls declared here.

use crate::Result;
use std::{
    ffi::{OsStr, OsString},
    fmt,
    fs::{File, Permissions},
    io::Write,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use {
    rustix::{
        fs::{
            AtFlags, CWD, Dir as RawDir, FileType, Mode, OFlags, fchmod, mkdirat, openat, renameat,
            statat, unlinkat,
        },
        io::Errno,
        process::{Pid, Signal, kill_process, kill_process_group},
    },
    std::os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
};

#[cfg(windows)]
use std::{
    fs::OpenOptions,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::OwnedHandle,
    },
};

/// Names temporary files take between their creation and the rename over the real name.
static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// A number no temporary file and no test directory shares.
pub(crate) fn serial() -> u64 {
    NEXT_FILE.fetch_add(1, Ordering::Relaxed)
}

fn temporary_name() -> String {
    format!(".lyon-{}-{}", std::process::id(), serial())
}

/// Windows transient policy: a scanner/process hold is access denied (5), sharing
/// violation (32) or lock violation (33). A destination collision (80/183) is never
/// transient. Kept separate from native classification so Unix raw codes are not read
/// through the Win32 table.
#[cfg(any(windows, test))]
pub(crate) fn windows_transient_io(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
        || (error.raw_os_error().is_none()
            && error.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Native classifier: only Windows reads the Win32 transient table. Unix keeps the
/// installer's original rule and retries a genuine permission denial however it was
/// classified; no errno is ever read through the Win32 table, so EIO (5) on Unix is not
/// mistaken for a scanner hold.
pub(crate) fn transient_io(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        windows_transient_io(error)
    }
    #[cfg(not(windows))]
    {
        error.kind() == std::io::ErrorKind::PermissionDenied
    }
}

/// Bounded transient retry shared by updater and publication paths. Sleeps are
/// injected so tests observe the exact policy and attempts without waiting.
pub(crate) fn retry_transient_with<T, F, S>(op: F, sleep: S) -> std::io::Result<T>
where
    F: FnMut() -> std::io::Result<T>,
    S: FnMut(std::time::Duration),
{
    retry_transient_with_policy(op, sleep, transient_io)
}

pub(crate) fn retry_transient_with_policy<T, F, S, P>(
    mut op: F,
    mut sleep: S,
    transient: P,
) -> std::io::Result<T>
where
    F: FnMut() -> std::io::Result<T>,
    S: FnMut(std::time::Duration),
    P: Fn(&std::io::Error) -> bool,
{
    const DELAYS: [u64; 5] = [100, 200, 400, 800, 1000];
    let mut last = None;
    for (i, ms) in std::iter::once(&0u64).chain(DELAYS.iter()).enumerate() {
        if i > 0 {
            sleep(std::time::Duration::from_millis(*ms));
        }
        match op() {
            Ok(value) => return Ok(value),
            Err(error) if transient(&error) => last = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "transient filesystem operation failed",
        )
    }))
}

pub(crate) fn retry_transient<T, F>(op: F) -> std::io::Result<T>
where
    F: FnMut() -> std::io::Result<T>,
{
    retry_transient_with(op, std::thread::sleep)
}

// The Win32 values, which `std` keeps to itself; the `windows` crate is not a dependency.
#[cfg(any(windows, test))]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
#[cfg_attr(not(test), allow(dead_code))]
const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;
#[cfg_attr(not(test), allow(dead_code))]
const IO_REPARSE_TAG_CLOUD_MASK: u32 = 0x0000_F000;
/// Opens the entry itself, never what it points to.
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
/// Allows the entry to be a directory.
#[cfg(windows)]
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
#[cfg(windows)]
const ERROR_DIRECTORY: i32 = 267;
/// Starts the child suspended on Windows so [`Group::of`] can assign it to a job object
/// before it can spawn any descendant processes.
#[cfg(windows)]
const CREATE_SUSPENDED: u32 = 0x0000_0004;
/// Keeps a console Ctrl+C from reaching the child on Windows, where the tree it leads is
/// a job object, not a group.
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// Prevents child console tools (cmd.exe, powershell.exe, bash.exe) from attaching to
/// Lyon's live console/ConPTY buffer on Windows, where they would alter ConsoleMode or
/// wipe/jump the terminal viewport; GUI apps launched via `start ""` still show normally.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// `JobObjectExtendedLimitInformation`: the class of information a job's limits go in as.
#[cfg(windows)]
#[allow(non_upper_case_globals)]
const JobObjectExtendedLimitInformation: i32 = 9;
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: the job ends every process in it once its last
/// handle closes.
#[cfg(windows)]
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

/// A path component that is a symbolic link, a junction or another reparse point.
#[cfg(windows)]
#[derive(Debug)]
struct Reparse;

#[cfg(windows)]
impl fmt::Display for Reparse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("path is a symbolic link, junction or reparse point")
    }
}

#[cfg(windows)]
impl std::error::Error for Reparse {}

/// `GetFileInformationByHandle`: the number of names an open file has. Stable `std` keeps
/// that number behind an unstable API, and NTFS hard links are the same risk as on Unix,
/// so the one Win32 call is declared here rather than adding a crate for it. The job
/// object calls below it are here for the same reason: `std` has no job at all.
#[cfg(windows)]
mod raw {
    use super::{JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JobObjectExtendedLimitInformation};
    use std::{
        ffi::c_void,
        fs::File,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    /// `BY_HANDLE_FILE_INFORMATION`.
    #[repr(C)]
    struct BY_HANDLE_FILE_INFORMATION {
        attributes: u32,
        created: FileTime,
        accessed: FileTime,
        written: FileTime,
        volume: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }

    /// `FILE_ATTRIBUTE_TAG_INFO`.
    #[repr(C)]
    struct FILE_ATTRIBUTE_TAG_INFO {
        attributes: u32,
        reparse_tag: u32,
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        #[link_name = "SHGetFolderPathW"]
        fn sh_get_folder_path(
            hwnd: *mut c_void,
            csidl: i32,
            token: *mut c_void,
            flags: u32,
            path: *mut u16,
        ) -> i32;
    }

    /// The user's local application data directory, as the system's own configuration
    /// names it. Reading it from the environment instead would let two processes of one
    /// user that were started with different `TEMP` values disagree about a lock.
    pub(super) fn local_app_data() -> std::io::Result<std::ffi::OsString> {
        use std::os::windows::ffi::OsStringExt;
        const CSIDL_LOCAL_APPDATA: i32 = 0x001c;
        const CSIDL_FLAG_CREATE: i32 = 0x8000;
        const MAX_PATH: usize = 260;
        let mut buffer = [0u16; MAX_PATH + 1];
        // SAFETY: `buffer` holds `MAX_PATH + 1` units and the call writes at most
        // `MAX_PATH` of them, terminating the path with NUL.
        let code = unsafe {
            sh_get_folder_path(
                std::ptr::null_mut(),
                CSIDL_LOCAL_APPDATA | CSIDL_FLAG_CREATE,
                std::ptr::null_mut(),
                0,
                buffer.as_mut_ptr(),
            )
        };
        if code < 0 {
            return Err(std::io::Error::other(format!(
                "no local application data directory: {code:#x}"
            )));
        }
        let end = buffer
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(buffer.len());
        Ok(std::ffi::OsString::from_wide(&buffer[..end]))
    }

    unsafe extern "system" {
        #[link_name = "MoveFileW"]
        pub(super) fn move_file(from: *const u16, to: *const u16) -> i32;

        #[link_name = "GetFileInformationByHandle"]
        fn get_file_information_by_handle(
            handle: *mut c_void,
            info: *mut BY_HANDLE_FILE_INFORMATION,
        ) -> i32;

        #[link_name = "GetFileInformationByHandleEx"]
        fn get_file_information_by_handle_ex(
            handle: *mut c_void,
            class: i32,
            info: *mut c_void,
            size: u32,
        ) -> i32;

        #[link_name = "GetSystemDirectoryW"]
        fn get_system_directory_w(buffer: *mut u16, size: u32) -> u32;
    }

    /// The Windows system directory (`C:\Windows\System32`), via the wide API.
    pub(super) fn system_directory() -> std::io::Result<std::path::PathBuf> {
        use std::os::windows::ffi::OsStringExt;
        let mut buffer = vec![0u16; 261];
        loop {
            let written = unsafe {
                get_system_directory_w(buffer.as_mut_ptr(), buffer.len() as u32)
            } as usize;
            if written == 0 {
                return Err(std::io::Error::last_os_error());
            }
            if written < buffer.len() {
                return Ok(std::path::PathBuf::from(std::ffi::OsString::from_wide(
                    &buffer[..written],
                )));
            }
            buffer.resize(written + 1, 0);
        }
    }

    fn file_info(file: &File) -> std::io::Result<BY_HANDLE_FILE_INFORMATION> {
        let time = FileTime { low: 0, high: 0 };
        let mut info = BY_HANDLE_FILE_INFORMATION {
            attributes: 0,
            created: time,
            accessed: time,
            written: time,
            volume: 0,
            size_high: 0,
            size_low: 0,
            links: 0,
            index_high: 0,
            index_low: 0,
        };
        // SAFETY: the handle is open for the call and the buffer is one whole
        // `BY_HANDLE_FILE_INFORMATION`.
        if unsafe { get_file_information_by_handle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(info)
    }

    pub(super) fn links(file: &File) -> std::io::Result<u32> {
        Ok(file_info(file)?.links)
    }

    pub(super) fn lock_key(file: &File) -> std::io::Result<(u64, u64)> {
        let info = file_info(file)?;
        Ok((
            u64::from(info.volume),
            (u64::from(info.index_high) << 32) | u64::from(info.index_low),
        ))
    }

    pub(super) fn reparse_tag(file: &File) -> std::io::Result<u32> {
        const FILE_ATTRIBUTE_TAG_INFO_CLASS: i32 = 9;
        let mut info = FILE_ATTRIBUTE_TAG_INFO {
            attributes: 0,
            reparse_tag: 0,
        };
        // SAFETY: the handle is open for the call and the buffer is one whole
        // `FILE_ATTRIBUTE_TAG_INFO`.
        if unsafe {
            get_file_information_by_handle_ex(
                file.as_raw_handle(),
                FILE_ATTRIBUTE_TAG_INFO_CLASS,
                (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast::<c_void>(),
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(info.reparse_tag)
    }

    /// `JOBOBJECT_BASIC_LIMIT_INFORMATION`.
    #[repr(C)]
    #[allow(non_snake_case)]
    struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
        PerProcessUserTimeLimit: i64,
        PerJobUserTimeLimit: i64,
        LimitFlags: u32,
        MinimumWorkingSetSize: usize,
        MaximumWorkingSetSize: usize,
        ActiveProcessLimit: u32,
        Affinity: usize,
        PriorityClass: u32,
        SchedulingClass: u32,
    }

    /// `IO_COUNTERS`.
    #[repr(C)]
    #[allow(non_snake_case)]
    struct IO_COUNTERS {
        ReadOperationCount: u64,
        WriteOperationCount: u64,
        OtherOperationCount: u64,
        ReadTransferCount: u64,
        WriteTransferCount: u64,
        OtherTransferCount: u64,
    }

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
    #[repr(C)]
    #[allow(non_snake_case)]
    struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION,
        IoInfo: IO_COUNTERS,
        ProcessMemoryLimit: usize,
        JobMemoryLimit: usize,
        PeakProcessMemoryUsed: usize,
        PeakJobMemoryUsed: usize,
    }

    unsafe extern "system" {
        #[link_name = "CreateJobObjectW"]
        fn create_job_object_w(attributes: *const c_void, name: *const u16) -> *mut c_void;
        #[link_name = "SetInformationJobObject"]
        fn set_information_job_object(
            job: *mut c_void,
            class: i32,
            info: *const c_void,
            length: u32,
        ) -> i32;
        #[link_name = "AssignProcessToJobObject"]
        fn assign_process_to_job_object(job: *mut c_void, process: *mut c_void) -> i32;
        #[link_name = "TerminateJobObject"]
        fn terminate_job_object(job: *mut c_void, exit_code: u32) -> i32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        #[link_name = "NtResumeProcess"]
        fn nt_resume_process(process: *mut c_void) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        #[link_name = "RegGetValueW"]
        fn reg_get_value_w(
            hkey: isize,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            data_type: *mut u32,
            data: *mut c_void,
            data_len: *mut u32,
        ) -> i32;
    }

    const HKEY_CURRENT_USER: isize = -2147483647; // 0x8000_0001
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    }

    fn reg_dword(sub_key: &[u16], name: &str) -> Result<u32, ()> {
        let value_name = wide(name);
        let mut enabled: u32 = 0;
        let mut len: u32 = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            reg_get_value_w(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                value_name.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut enabled as *mut u32).cast::<c_void>(),
                &mut len,
            )
        };
        if status != 0 || len != std::mem::size_of::<u32>() as u32 {
            return Err(());
        }
        Ok(enabled)
    }

    fn reg_sz(sub_key: &[u16], name: &str, limit: u32) -> Result<Option<String>, ()> {
        let value_name = wide(name);
        let mut bytes: u32 = 0;
        let status = unsafe {
            reg_get_value_w(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                value_name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut bytes,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != 0 || bytes == 0 || bytes > limit {
            return Err(());
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        let mut out_bytes = (buf.len() * 2) as u32;
        let status = unsafe {
            reg_get_value_w(
                HKEY_CURRENT_USER,
                sub_key.as_ptr(),
                value_name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast::<c_void>(),
                &mut out_bytes,
            )
        };
        if status != 0 || out_bytes as usize > buf.len() * 2 {
            return Err(());
        }
        let units = (out_bytes as usize) / 2;
        let trimmed = buf
            .get(..units)
            .unwrap_or(&buf)
            .iter()
            .copied()
            .take_while(|&u| u != 0)
            .collect::<Vec<_>>();
        String::from_utf16(&trimmed).map(Some).map_err(|_| ())
    }

    pub(super) fn system_proxy_policy() -> Option<super::ProxyPolicy> {
        let sub_key = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
        let enabled = reg_dword(&sub_key, "ProxyEnable").ok()?;
        if enabled == 0 {
            return None;
        }
        let server = reg_sz(&sub_key, "ProxyServer", 8192).ok()??;
        let overrides = reg_sz(&sub_key, "ProxyOverride", 8192).ok()?;
        super::windows_proxy_policy(true, Some(&server), overrides.as_deref())
    }

    /// A job object that ends every process in it once its last handle closes, with
    /// the suspended `child` assigned as its first process and resumed only after
    /// assignment succeeds. Returns `None` if any step fails so callers fail closed
    /// (dropping the child with `kill_on_drop(true)`).
    pub(super) fn job(child: &tokio::process::Child) -> Option<OwnedHandle> {
        // SAFETY: no attributes and no name make a job nobody else holds a handle to; a
        // null handle is the only failure.
        let handle = unsafe { create_job_object_w(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: the handle was just created and nothing else owns it.
        let job = unsafe { OwnedHandle::from_raw_handle(handle) };
        let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                PerProcessUserTimeLimit: 0,
                PerJobUserTimeLimit: 0,
                LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                MinimumWorkingSetSize: 0,
                MaximumWorkingSetSize: 0,
                ActiveProcessLimit: 0,
                Affinity: 0,
                PriorityClass: 0,
                SchedulingClass: 0,
            },
            IoInfo: IO_COUNTERS {
                ReadOperationCount: 0,
                WriteOperationCount: 0,
                OtherOperationCount: 0,
                ReadTransferCount: 0,
                WriteTransferCount: 0,
                OtherTransferCount: 0,
            },
            ProcessMemoryLimit: 0,
            JobMemoryLimit: 0,
            PeakProcessMemoryUsed: 0,
            PeakJobMemoryUsed: 0,
        };
        // SAFETY: the handle is an open job and the buffer is one whole
        // `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
        let set = unsafe {
            set_information_job_object(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if set == 0 {
            return None;
        }
        // The handle is gone once the child has exited; there is nothing left to lead.
        let process = child.raw_handle()?;
        // SAFETY: the process handle is open for as long as the child runs and is only
        // lent to the job, never closed here.
        if unsafe { assign_process_to_job_object(job.as_raw_handle(), process) } == 0 {
            return None;
        }
        // SAFETY: the child was spawned with CREATE_SUSPENDED and is now assigned to `job`.
        if unsafe { nt_resume_process(process) } < 0 {
            terminate(&job);
            return None;
        }
        Some(job)
    }

    /// Clears `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so surviving processes (such as a GUI app
    /// launched by a shell command that exited normally) stay alive after the job handle closes.
    pub(super) fn clear_kill_on_close(job: &OwnedHandle) -> bool {
        let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                PerProcessUserTimeLimit: 0,
                PerJobUserTimeLimit: 0,
                LimitFlags: 0,
                MinimumWorkingSetSize: 0,
                MaximumWorkingSetSize: 0,
                ActiveProcessLimit: 0,
                Affinity: 0,
                PriorityClass: 0,
                SchedulingClass: 0,
            },
            IoInfo: IO_COUNTERS {
                ReadOperationCount: 0,
                WriteOperationCount: 0,
                OtherOperationCount: 0,
                ReadTransferCount: 0,
                WriteTransferCount: 0,
                OtherTransferCount: 0,
            },
            ProcessMemoryLimit: 0,
            JobMemoryLimit: 0,
            PeakProcessMemoryUsed: 0,
            PeakJobMemoryUsed: 0,
        };
        // SAFETY: the handle is an open job and the buffer is one whole
        // `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
        unsafe {
            set_information_job_object(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0
        }
    }

    /// Ends every process in the job now.
    pub(super) fn terminate(job: &OwnedHandle) {
        // SAFETY: the handle is an open job object.
        unsafe { terminate_job_object(job.as_raw_handle(), 1) };
    }
}

#[cfg(unix)]
pub(crate) fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

#[cfg(unix)]
pub(crate) fn file_flags() -> OFlags {
    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
}

/// Whether a failed `openat` means the entry is a link or socket, or has vanished since
/// the listing; anything else is a real failure.
#[cfg(unix)]
pub(crate) fn is_link_or_gone(error: &Errno) -> bool {
    *error == Errno::LOOP || *error == Errno::NOENT || *error == Errno::NXIO
}

/// Windows PowerShell 5.1 writes a UTF-8 BOM even for JSON configuration files.
pub(crate) fn config_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let text = std::str::from_utf8(bytes).ok()?.trim_start_matches('\u{FEFF}');
    serde_json::from_str(text).ok()
}

/// Why a path could not be opened: nothing of that name, a link (or something that is
/// not the directory it should be) where a plain directory or file was required, or a
/// file that is not a single-link regular one where one was required.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Missing,
    Link,
    Irregular,
}

/// The entry is there but is not a single-link regular file: a directory, a device, or
/// a file with other names. The message says whether it was to be read or replaced.
#[derive(Debug)]
struct Irregular(&'static str);

impl fmt::Display for Irregular {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Irregular {}

/// Classifies an error of this module as one of the [`Refusal`]s; `None` for every other
/// failure.
pub fn refusal(error: &(dyn std::error::Error + Send + Sync + 'static)) -> Option<Refusal> {
    if error.downcast_ref::<Irregular>().is_some() {
        return Some(Refusal::Irregular);
    }
    #[cfg(unix)]
    {
        match error.downcast_ref::<Errno>() {
            Some(&Errno::NOENT) => Some(Refusal::Missing),
            Some(&Errno::LOOP | &Errno::NOTDIR | &Errno::NXIO) => Some(Refusal::Link),
            _ => None,
        }
    }
    #[cfg(windows)]
    {
        if error.downcast_ref::<Reparse>().is_some() {
            return Some(Refusal::Link);
        }
        match error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
        {
            // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND
            Some(2 | 3) => Some(Refusal::Missing),
            Some(ERROR_DIRECTORY) => Some(Refusal::Link),
            _ => None,
        }
    }
}

/// Whether the error says the entry does not exist.
fn missing(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    refusal(error) == Some(Refusal::Missing)
}

/// Whether a directory that was opened turned out to be a file (`ENOTDIR`,
/// `ERROR_DIRECTORY`): the entry is there, but not a directory.
pub fn not_directory(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    #[cfg(unix)]
    {
        error.downcast_ref::<Errno>() == Some(&Errno::NOTDIR)
    }
    #[cfg(windows)]
    {
        error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            == Some(ERROR_DIRECTORY)
    }
}

/// An open directory: the only way to reach what lies below it. On Unix a descriptor
/// opened with `NOFOLLOW`, on Windows the path of a directory every component of which
/// was checked on the way down.
#[derive(Debug)]
pub struct Dir {
    #[cfg(unix)]
    file: File,
    #[cfg(windows)]
    path: PathBuf,
}

impl Dir {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn handle(&self) -> &File {
        &self.file
    }

    /// Opens an absolute directory by its path: on Unix the kernel resolves the path, so
    /// a link on the way is followed (the system temp directory and a workspace root may
    /// be reached through one) while a link at the last component is refused; on Windows
    /// the path is canonicalized first and every component below the drive root is
    /// checked.
    pub fn open_absolute(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                file: File::from(openat(CWD, path, dir_flags(), Mode::empty())?),
            })
        }
        #[cfg(windows)]
        {
            let canonical = path.canonicalize()?;
            let (root, parts) = rooted(&canonical)?;
            descend(Self::open_root(root)?, &parts, false)
        }
    }

    /// A fresh handle to the same directory, checked again on Windows.
    pub fn reopen(&self) -> Result<Self> {
        #[cfg(unix)]
        {
            self.child(".")
        }
        #[cfg(windows)]
        {
            let (root, parts) = rooted(&self.path)?;
            descend(Self::open_root(root)?, &parts, false)
        }
    }

    /// The directory `name` directly below this one. A link, a file or anything else
    /// but a directory is an error.
    pub fn child(&self, name: &str) -> Result<Self> {
        #[cfg(unix)]
        {
            let file = open_entry(&self.file, name.as_ref(), dir_flags())?;
            Ok(Self { file: File::from(file) })
        }
        #[cfg(windows)]
        {
            let path = self.below(name)?;
            open_checked(&path, true)?;
            Ok(Self { path })
        }
    }

    /// [`Self::child`] for a name exactly as the directory spells it (one that is not
    /// UTF-8, for one), without the `%XX` fallback.
    #[cfg(unix)]
    pub fn child_os(&self, name: &OsStr) -> Result<Self> {
        checked_name(name)?;
        Ok(Self {
            file: File::from(openat(&self.file, name, dir_flags(), Mode::empty())?),
        })
    }

    /// [`Self::child`], creating the directory when it is missing, readable by everyone
    /// like any directory.
    pub fn child_or_create(&self, name: &str) -> Result<Self> {
        self.make(name, false)
    }

    /// [`Self::child`], creating the directory when it is missing, private to the user.
    #[cfg(unix)]
    pub fn create_private(&self, name: &str) -> Result<Self> {
        self.make(name, true)
    }

    /// Creates `name` below this directory unless it exists, then opens it like
    /// [`Self::child`]. `private` asks for owner-only permissions, which only Unix has.
    fn make(&self, name: &str, private: bool) -> Result<Self> {
        #[cfg(unix)]
        {
            let mode = if private {
                Mode::RWXU
            } else {
                Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH
            };
            match mkdirat(&self.file, name, mode) {
                Ok(()) | Err(Errno::EXIST) => (),
                Err(error) => return Err(error.into()),
            }
            let created = self.child(name)?;
            if private {
                fchmod(created.file(), Mode::RWXU)?;
            }
            Ok(created)
        }
        #[cfg(windows)]
        {
            // Permissions are a Unix concept; the profile directory is the user's own.
            let _ = private;
            let path = self.below(name)?;
            match std::fs::create_dir(&path) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error.into()),
            }
            self.child(name)
        }
    }

    /// A regular file directly below this directory, opened without following a link at
    /// its own name, with its permissions. `None` when it is missing; anything but a
    /// regular file with a single link is an error.
    pub fn open_file(&self, name: impl AsRef<OsStr>) -> Result<Option<(File, Permissions)>> {
        #[cfg(unix)]
        {
            let file = match open_entry(&self.file, name.as_ref(), file_flags()) {
                Ok(file) => File::from(file),
                Err(error) if missing(error.as_ref()) => return Ok(None),
                Err(error) => return Err(error),
            };
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.nlink() != 1 {
                return Err(Irregular("refusing non-regular or hardlinked file").into());
            }
            let mode = PermissionsExt::from_mode(metadata.mode() & 0o777);
            Ok(Some((file, mode)))
        }
        #[cfg(windows)]
        {
            let path = self.below(name)?;
            let file = match open_checked(&path, false) {
                Ok(file) => file,
                Err(error) if missing(error.as_ref()) => return Ok(None),
                Err(error) => return Err(error),
            };
            let metadata = file.metadata()?;
            if !metadata.is_file() || raw::links(&file)? != 1 {
                return Err(Irregular("refusing non-regular or hardlinked file").into());
            }
            Ok(Some((file, metadata.permissions())))
        }
    }

    /// A regular file directly below this directory, opened without following a link at
    /// its own name. `None` when it is missing, a symlink, or anything but a regular file.
    pub fn open_plain(&self, name: impl AsRef<OsStr>) -> Option<File> {
        #[cfg(unix)]
        {
            let file = File::from(open_entry(&self.file, name.as_ref(), file_flags()).ok()?);
            file.metadata()
                .ok()
                .filter(|meta| meta.is_file())
                .map(|_| file)
        }
        #[cfg(windows)]
        {
            if checked_name(name.as_ref()).is_err() { return None; }
            let file = open_checked(&self.below(name).ok()?, false).ok()?;
            file.metadata()
                .ok()
                .filter(|meta| meta.is_file())
                .map(|_| file)
        }
    }

    /// The names of the entries of this directory, read through its descriptor on Unix:
    /// the directory is never named by a path, so no link on the way can redirect the
    /// listing.
    pub fn entry_names(&self) -> std::io::Result<Vec<OsString>> {
        #[cfg(unix)]
        {
            let mut names = Vec::new();
            for entry in RawDir::read_from(&self.file)? {
                let entry = entry?;
                let name = OsStr::from_bytes(entry.file_name().to_bytes());
                if name != "." && name != ".." {
                    names.push(name.to_owned());
                }
            }
            Ok(names)
        }
        #[cfg(windows)]
        {
            std::fs::read_dir(&self.path)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect()
        }
    }

    /// Used to take a batch's directory locks once each, in a consistent order.
    #[cfg(unix)]
    pub(crate) fn lock_key(&self) -> Result<(u64, u64)> {
        let meta = self.file.metadata()?;
        match usable_identity((meta.dev(), meta.ino())) {
            Some(key) => Ok(key),
            // Without a stable identity two directories could share a lock or patch-map
            // entry. Names are not available through this descriptor, so fail closed.
            None => Err("filesystem does not expose a usable directory identity".into()),
        }
    }

    #[cfg(windows)]
    pub(crate) fn lock_key(&self) -> Result<(u64, u64)> {
        let checked = open_checked(&self.path, true)?;
        let identity = identity_query(raw::lock_key(&checked))?;
        Ok(lock_hash(identity, &self.path))
    }

    /// Unlike child_or_create, never claims an existing directory for rollback.
    pub(crate) fn mkdir(&self, name: &str) -> Result<()> {
        #[cfg(unix)]
        mkdirat(
            &self.file,
            name,
            Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH,
        )?;
        #[cfg(windows)]
        std::fs::create_dir(self.below(name)?)?;
        Ok(())
    }

    pub(crate) fn rmdir(&self, name: &str) -> Result<()> {
        #[cfg(unix)]
        unlinkat(&self.file, name, AtFlags::REMOVEDIR)?;
        #[cfg(windows)]
        std::fs::remove_dir(self.below(name)?)?;
        Ok(())
    }

    /// Replaces `name` below this directory by `content`: a private temporary file is
    /// written, flushed and renamed over the name, so a link planted there is never
    /// followed. `mode` is what the replaced file had, so permissions are kept.
    pub fn write(
        &self,
        name: impl AsRef<OsStr>,
        content: &[u8],
        mode: Option<Permissions>,
    ) -> Result<()> {
        self.stage(content, mode)?.publish(name.as_ref(), true)
    }

    pub(crate) fn stage(&self, content: &[u8], mode: Option<Permissions>) -> Result<Staged<'_>> {
        self.stage_with(mode, |file| Ok(file.write_all(content)?))
    }

    pub(crate) fn stage_with(&self, mode: Option<Permissions>, write: impl FnOnce(&mut File) -> Result<()>) -> Result<Staged<'_>> {
        let name = temporary_name();
        let mut file = self.create_exclusive(&name)?;
        let staged = Staged { dir: self, name };
        write(&mut file)?;
        if let Some(mode) = mode {
            file.set_permissions(mode)?;
        }
        file.sync_all()?;
        Ok(staged)
    }

    /// A new file `name` below this directory, written through a fresh descriptor that no
    /// link can redirect: created exclusively, private to the user, never following a link
    /// at its own name.
    pub fn create_exclusive(&self, name: impl AsRef<OsStr>) -> std::io::Result<File> {
        #[cfg(unix)]
        {
            Ok(File::from(openat(
                &self.file,
                name.as_ref(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?))
        }
        #[cfg(windows)]
        {
            Ok(OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
                .open(self.below(name).map_err(std::io::Error::other)?)?)
        }
    }

    /// Removes the file `name` below this directory.
    pub fn remove(&self, name: impl AsRef<OsStr>) -> Result<()> {
        #[cfg(unix)]
        {
            Ok(unlinkat(&self.file, name.as_ref(), AtFlags::empty())?)
        }
        #[cfg(windows)]
        {
            Ok(std::fs::remove_file(self.below(name)?)?)
        }
    }

    /// Locks the directory for exclusive use until the guard is dropped. The lock is
    /// advisory: on Unix it sits on the directory itself, on Windows on one regular file
    /// per directory in the shared per-user lock directory. Either way every writer that
    /// reaches a file through this directory agrees on it.
    pub fn lock(&self) -> Result<LockGuard> {
        #[cfg(unix)]
        {
            let dir = self.reopen()?;
            dir.file.lock()?;
            Ok(LockGuard { dir })
        }
        #[cfg(windows)]
        {
            let file = self.lock_file()?;
            file.lock()?;
            Ok(LockGuard { file })
        }
    }

    /// Takes the same lock as [`Dir::lock`] only when nothing else holds it: `None` when
    /// another holder has it. A contender proves contention with it instead of racing for
    /// it and hoping a sleep was long enough.
    #[cfg(test)]
    pub fn try_lock(&self) -> Result<Option<LockGuard>> {
        #[cfg(unix)]
        {
            let dir = self.reopen()?;
            match dir.file.try_lock() {
                Ok(()) => Ok(Some(LockGuard { dir })),
                Err(std::fs::TryLockError::WouldBlock) => Ok(None),
                Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
            }
        }
        #[cfg(windows)]
        {
            let file = self.lock_file()?;
            match file.try_lock() {
                Ok(()) => Ok(Some(LockGuard { file })),
                Err(std::fs::TryLockError::WouldBlock) => Ok(None),
                Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
            }
        }
    }

    /// The regular file this directory's lock rides on. Win32 LockFileEx does not support
    /// directory handles (it answers ERROR_INVALID_PARAMETER, os error 87), so the target
    /// directory is validated first and the lock sits on a file named by its identity in
    /// the one shared per-user lock directory, so workspaces and config dirs stay clean.
    #[cfg(windows)]
    fn lock_file(&self) -> Result<File> {
        let (hash_a, hash_b) = self.lock_key()?;
        let lock_path = shared_lock_dir()?.join(format!("{hash_a:016x}{hash_b:016x}.lock"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&lock_path)?;
        let metadata = file.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !metadata.is_file() {
            return Err(Reparse.into());
        }
        Ok(file)
    }

    /// Flushes what was written below it: on Unix the directory's entries; on Windows the
    /// written file was flushed before its rename, which the file system journals itself.
    pub fn sync_all(&self) -> Result<()> {
        #[cfg(unix)]
        self.file.sync_all()?;
        Ok(())
    }

    /// The descriptor, for the `openat` calls that read a directory listing.
    #[cfg(unix)]
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    #[cfg(windows)]
    fn open_root(root: PathBuf) -> Result<Self> {
        open_checked(&root, true)?;
        Ok(Self { path: root })
    }

    /// The path of `name` below this directory: the one thing that may reach `openat` on
    /// Unix, so here it must be exactly one ordinary name: no drive or root that `join`
    /// would substitute for the whole path, no `.`, no `..`, no separator, and no `:` that
    /// Win32 would read as a stream of the entry.
    #[cfg(windows)]
    fn below(&self, name: impl AsRef<OsStr>) -> Result<PathBuf> {
        let name = name.as_ref();
        if name == "." {
            return Ok(self.path.clone());
        }
        let mut components = Path::new(name).components();
        let single = matches!(components.next(), Some(Component::Normal(part)) if part == name)
            && components.next().is_none()
            && !name.encode_wide().any(|unit| unit == u16::from(b':'));
        if !single {
            return Err("path must name an entry directly below the directory".into());
        }
        Ok(self.path.join(name))
    }
}

/// A flushed sibling of the destination. Unpublished names are cleaned on error.
pub(crate) struct Staged<'a> {
    dir: &'a Dir,
    name: String,
}

/// An identity is usable only when both its volume/device and file index are nonzero:
/// some filesystems report `(volume, 0)`, which would merge every directory on the volume.
pub(crate) fn usable_identity(identity: (u64, u64)) -> Option<(u64, u64)> {
    (identity.0 != 0 && identity.1 != 0).then_some(identity)
}

/// The one lock directory every process of this user shares. Its location comes from the
/// system's per-user configuration, never from this process's environment, so two
/// processes started with different TMP/TEMP still lock the same file for one directory.
#[cfg(windows)]
fn shared_lock_dir() -> Result<PathBuf> {
    let dir = PathBuf::from(raw::local_app_data()?).join("lyon").join("locks");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Filesystems may report that identity queries are unsupported (or answer with zero
/// indices). Those fall back to the path hash; genuine I/O errors stay errors.
#[cfg(any(windows, test))]
fn unsupported_identity_query(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(1 | 50 | 120))
}

#[cfg(any(windows, test))]
fn identity_query(
    query: std::io::Result<(u64, u64)>,
) -> std::io::Result<Option<(u64, u64)>> {
    match query {
        Ok(key) => Ok(usable_identity(key)),
        Err(error) if unsupported_identity_query(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(any(windows, test))]
fn path_lock_hash(path: &Path, fold_case: bool) -> (u64, u64) {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let spelling = canonical.to_string_lossy();
    let normalized = if fold_case {
        spelling.to_lowercase()
    } else {
        spelling.into_owned()
    };
    let mut hash_a: u64 = 0xcbf29ce484222325;
    let mut hash_b: u64 = 0x100000001b3;
    for unit in normalized.encode_utf16() {
        hash_a = (hash_a ^ u64::from(unit)).wrapping_mul(0x100000001b3);
        hash_b = (hash_b ^ u64::from(unit).rotate_left(7)).wrapping_mul(0x9e3779b97f4a7c15);
    }
    (hash_a, hash_b)
}

/// Stable key for directory locking. The checked `(volume, file index)` identity is
/// preferred because aliases and case variants of one directory agree on it. Filesystems
/// without usable IDs fall back to a deterministic case-normalized path hash, never the
/// case-sensitive UTF-16 spelling.
#[cfg(any(windows, test))]
fn lock_hash(identity: Option<(u64, u64)>, path: &Path) -> (u64, u64) {
    if let Some(key) = identity.and_then(usable_identity) {
        return key;
    }
    path_lock_hash(path, true)
}

impl Staged<'_> {
    pub(crate) fn keep(mut self) -> String {
        std::mem::take(&mut self.name)
    }

    pub(crate) fn publish(&mut self, target: &OsStr, replace: bool) -> Result<()> {
        #[cfg(unix)]
        {
            let dir = self.dir.file();
            if replace {
                renameat(dir, self.name.as_str(), dir, target)?;
            } else {
                rustix::fs::renameat_with(
                    dir,
                    self.name.as_str(),
                    dir,
                    target,
                    rustix::fs::RenameFlags::NOREPLACE,
                )?;
            }
        }
        #[cfg(windows)]
        {
            let from = self.dir.below(&self.name)?;
            let to = self.dir.below(target)?;
            if replace {
                retry_transient(|| std::fs::rename(&from, &to))?;
            } else {
                move_no_replace(&from, &to)?;
            }
        }
        self.name.clear();
        Ok(())
    }
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        if !self.name.is_empty() {
            let _ = self.dir.remove(&self.name);
        }
    }
}

/// A descriptor `openat` returned, for the one search walk that opens entries directly.
#[cfg(unix)]
impl From<rustix::fd::OwnedFd> for Dir {
    fn from(fd: rustix::fd::OwnedFd) -> Self {
        Self {
            file: File::from(fd),
        }
    }
}

/// A directory held under an exclusive lock until this is dropped.
#[derive(Debug)]
pub struct LockGuard {
    // Held for its drop alone: the lock leaves when the descriptor does.
    #[cfg(unix)]
    #[allow(dead_code)]
    dir: Dir,
    #[cfg(windows)]
    #[allow(dead_code)]
    file: File,
}

/// Opens `path` by walking down from the root of the file system through plain
/// directories only; a missing directory is created when `create` is set.
pub(crate) fn descend<S: AsRef<str>>(mut dir: Dir, parts: &[S], create: bool) -> Result<Dir> {
    for part in parts {
        let part = part.as_ref();
        dir = match dir.child(part) {
            Ok(dir) => dir,
            Err(error) if create && missing(error.as_ref()) => dir.child_or_create(part)?,
            Err(error) => return Err(error),
        };
    }
    Ok(dir)
}

/// The components of an absolute path without `..`, each UTF-8.
#[cfg(unix)]
fn absolute(path: &Path) -> Result<Vec<String>> {
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err("path must be absolute".into());
    }
    let mut parts = Vec::new();
    for component in components {
        match component {
            Component::Normal(part) => parts.push(part.to_str().ok_or("path must be UTF-8")?.to_owned()),
            Component::CurDir => (),
            _ => return Err("path must be absolute and cannot traverse parents".into()),
        }
    }
    Ok(parts)
}

/// The drive or share root of an absolute path, and the components below it without `..`,
/// each UTF-8. `path` is not resolved: a link stays a component to refuse.
#[cfg(windows)]
fn rooted(path: &Path) -> Result<(PathBuf, Vec<String>)> {
    let mut components = path.components();
    let prefix = match components.next() {
        Some(component @ Component::Prefix(_)) => component,
        _ => return Err("path must be absolute".into()),
    };
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err("path must be absolute".into());
    }
    let mut root = PathBuf::new();
    root.push(prefix.as_os_str());
    root.push(Component::RootDir);
    let mut parts = Vec::new();
    for component in components {
        match component {
            Component::Normal(part) => parts.push(part.to_str().ok_or("path must be UTF-8")?.to_owned()),
            Component::CurDir => (),
            _ => return Err("path must be absolute and cannot traverse parents".into()),
        }
    }
    Ok((root, parts))
}

/// The root of the file system holding the absolute `path`, and the components below it.
pub(crate) fn root_and_parts(path: &Path) -> Result<(Dir, Vec<String>)> {
    #[cfg(unix)]
    {
        let parts = absolute(path)?;
        if let Ok(anchor) = trusted_anchor(path) {
            return Ok(anchor);
        }
        Ok((root_dir()?, parts))
    }
    #[cfg(windows)]
    {
        let (root, parts) = rooted(path)?;
        Ok((Dir::open_root(root)?, parts))
    }
}


/// A trusted existing user anchor (HOME or an XDG base directory) reached through
/// system-managed prefix links, with every component below it kept no-follow.
#[cfg(unix)]
fn trusted_anchor(path: &Path) -> Result<(Dir, Vec<String>)> {
    let mut candidates = Vec::new();
    for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "HOME"] {
        if let Some(root) = std::env::var_os(key).filter(|v| !v.is_empty()) {
            let root = PathBuf::from(root);
            if root.is_absolute() && path.starts_with(&root) {
                candidates.push(root);
            }
        }
    }
    trusted_anchor_with_candidates(path, candidates)
}

#[cfg(unix)]
fn trusted_anchor_with_candidates(path: &Path, mut candidates: Vec<PathBuf>) -> Result<(Dir, Vec<String>)> {
    use std::os::unix::fs::MetadataExt;
    candidates.retain(|root| root.is_absolute() && path.starts_with(root));
    candidates.sort_by_key(|root| usize::MAX - root.components().count());
    for root in candidates {
        let Ok(stripped) = path.strip_prefix(&root) else { continue };
        let Ok(relative) = absolute_relative(stripped) else { continue };
        let canonical = match root.canonicalize() {
            Ok(canonical) if canonical.is_absolute() => canonical,
            _ => continue,
        };
        let canonical_parts = absolute(&canonical)?;
        let mut dir = root_dir()?;
        let allowed = |meta: &std::fs::Metadata| -> bool {
            let uid = meta.uid();
            (uid == 0 || uid == rustix::process::geteuid().as_raw())
                && (meta.mode() & 0o022 == 0 || (uid == 0 && meta.mode() & 0o1000 != 0))
        };
        if !allowed(&dir.file.metadata()?) {
            return Err("untrusted home anchor ancestor".into());
        }
        for part in &canonical_parts {
            dir = dir.child(part)?;
            let meta = dir.file.metadata()?;
            if !meta.is_dir() || !allowed(&meta) {
                return Err("untrusted home anchor".into());
            }
        }
        let home_uid = dir.file.metadata()?.uid();
        if home_uid != 0 && home_uid != rustix::process::geteuid().as_raw() {
            return Err("home anchor is not owned by the current user".into());
        }
        return Ok((dir, relative));
    }
    Err("no trusted anchor".into())
}

#[cfg(unix)]
fn absolute_relative(path: &Path) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                parts.push(part.to_str().ok_or("path must be UTF-8")?.to_owned())
            }
            Component::CurDir => (),
            _ => return Err("path cannot traverse parents".into()),
        }
    }
    Ok(parts)
}

#[cfg(unix)]
fn root_dir() -> Result<Dir> {
    Ok(Dir {
        file: File::from(openat(CWD, "/", dir_flags(), Mode::empty())?),
    })
}

#[cfg(any(windows, test))]
fn is_supported_cloud_reparse_tag(tag: u32) -> bool {
    tag & !IO_REPARSE_TAG_CLOUD_MASK == IO_REPARSE_TAG_CLOUD
}

#[cfg(any(windows, test))]
fn cloud_reparse_allowed(attributes: u32, tag: Option<std::io::Result<u32>>) -> bool {
    attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
        || matches!(tag, Some(Ok(tag)) if is_supported_cloud_reparse_tag(tag))
}

#[cfg(any(windows, test))]
fn expected_directory(directory: bool, is_dir: bool) -> bool {
    !directory || is_dir
}

/// Opens an entry by path without following a link: the handle is to the entry itself,
/// and it says whether that is a supported Cloud Files placeholder. A directory is
/// required when `directory` is set; the error is then the one the system gives for a
/// file used as a directory.
#[cfg(windows)]
fn open_checked(path: &Path, directory: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let metadata = file.metadata()?;
    let attributes = metadata.file_attributes();
    let tag = (attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0)
        .then(|| raw::reparse_tag(&file));
    if !cloud_reparse_allowed(attributes, tag) {
        return Err(Reparse.into());
    }
    if !expected_directory(directory, metadata.is_dir()) {
        return Err(std::io::Error::from_raw_os_error(ERROR_DIRECTORY).into());
    }
    Ok(file)
}

// CreateProcess can pass the caller's original pipes alongside the child's
// redirected stdio. Detached windows would then keep the caller waiting for EOF.
#[cfg(windows)]
pub fn keep_host_pipes_private() -> std::io::Result<()> {
    use std::os::windows::io::RawHandle;
    unsafe extern "system" {
        fn GetStdHandle(id: u32) -> RawHandle;
        fn GetFileType(handle: RawHandle) -> u32;
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }
    const FILE_TYPE_PIPE: u32 = 3;
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for id in [-10i32, -11, -12] {
        let handle = unsafe { GetStdHandle(id as u32) };
        if !handle.is_null() && handle as usize != usize::MAX
            && unsafe { GetFileType(handle) } == FILE_TYPE_PIPE
            && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

// Directory handles require BACKUP_SEMANTICS. An elevated host can otherwise
// pass us backup/restore privileges that override the user's file ACLs.
#[cfg(windows)]
pub fn drop_backup_privileges() -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    #[repr(C)]
    struct Privilege {
        low: u32,
        high: i32,
        attributes: u32,
    }
    #[repr(C)]
    struct Changes {
        count: u32,
        privileges: [Privilege; 2],
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
        fn AdjustTokenPrivileges(token: RawHandle, all: i32, changes: *const Changes,
            size: u32, previous: *mut Changes, returned: *mut u32) -> i32;
    }
    const TOKEN_ADJUST_PRIVILEGES: u32 = 0x20;
    const SE_PRIVILEGE_REMOVED: u32 = 4;
    const SE_BACKUP_PRIVILEGE: u32 = 17;
    const SE_RESTORE_PRIVILEGE: u32 = 18;
    let mut handle = std::ptr::null_mut();
    if unsafe { OpenProcessToken(std::ptr::without_provenance_mut(usize::MAX), TOKEN_ADJUST_PRIVILEGES, &mut handle) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    let changes = Changes {
        count: 2,
        privileges: [SE_BACKUP_PRIVILEGE, SE_RESTORE_PRIVILEGE].map(|low| Privilege {
            low, high: 0, attributes: SE_PRIVILEGE_REMOVED,
        }),
    };
    // ERROR_NOT_ALL_ASSIGNED on success means a requested privilege was already absent.
    if unsafe { AdjustTokenPrivileges(token.as_raw_handle(), 0, &changes, 0, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn audit_principal() -> Option<String> {
    Some(crate::engine::short_prefix_hash(&format!("uid:{}", rustix::process::geteuid().as_raw())))
}

#[cfg(windows)]
pub(crate) fn audit_principal() -> Option<String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
        fn GetTokenInformation(token: RawHandle, class: u32, data: RawHandle, len: u32, used: *mut u32) -> i32;
        fn GetLengthSid(sid: RawHandle) -> u32;
    }
    let mut handle = std::ptr::null_mut();
    if unsafe { OpenProcessToken(std::ptr::without_provenance_mut(usize::MAX), 8, &mut handle) } == 0 {
        return None;
    }
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    // TokenUser returns SID_AND_ATTRIBUTES followed by the SID in the same aligned buffer.
    let mut data = [0usize; 32];
    let mut used = 0;
    if unsafe { GetTokenInformation(token.as_raw_handle(), 1, data.as_mut_ptr().cast(),
        std::mem::size_of_val(&data) as u32, &mut used) } == 0 { return None; }
    let sid = unsafe { data.as_ptr().cast::<RawHandle>().read() };
    let len = unsafe { GetLengthSid(sid) } as usize;
    let bytes = unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), len) };
    Some(crate::engine::short_prefix_hash(&format!("sid:{bytes:x?}")))
}

/// A single-link regular file at the absolute `path`, reached through plain directories
/// only. `None` when the path or the file does not exist.
pub(crate) fn open_config(path: &Path) -> Result<Option<File>> {
    let (root, mut parts) = root_and_parts(path)?;
    let name = parts.pop().unwrap_or_else(|| ".".to_owned());
    let dir = match descend(root, &parts, false) {
        Ok(dir) => dir,
        Err(error) if missing(error.as_ref()) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(dir.open_file(&name)?.map(|(file, _)| file))
}

/// A single-link regular file at the absolute `path`, reached through plain directories
/// only; a missing file is an error.
pub fn open_absolute(path: &Path) -> Result<File> {
    open_config(path)?.ok_or_else(|| "file does not exist".into())
}

/// What identifies a file on its volume: device and inode on Unix, volume serial and file
/// index on Windows. Two handles name the same file exactly when these agree.
pub(crate) fn file_key(file: &File) -> Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let meta = file.metadata()?;
        usable_identity((meta.dev(), meta.ino()))
            .ok_or_else(|| "filesystem does not expose a usable file identity".into())
    }
    #[cfg(windows)]
    {
        identity_query(raw::lock_key(file))?
            .ok_or_else(|| "filesystem does not expose a usable file identity".into())
    }
}

/// `name` below `dir` must still be the file `opened` refers to: reached again without
/// following a link, a regular file with its single name, private to its owner on Unix,
/// and the same file on its volume. Anything else is an error, so a log that was opened
/// up, unlinked or replaced since it was opened is not appended to any further.
pub(crate) fn same_private_file(dir: &Dir, name: &str, opened: &File) -> Result<()> {
    let (current, mode) = dir
        .open_file(name)?
        .ok_or_else(|| format!("{name} was removed since it was opened"))?;
    if file_key(&current)? != file_key(opened)? {
        return Err(format!("{name} was replaced since it was opened").into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if mode.mode() & 0o777 != 0o600 {
            return Err(format!("{name} must be private to the current user").into());
        }
    }
    #[cfg(windows)]
    let _ = mode;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn strict_private_dir(parent: &Dir, name: &str, create: bool) -> Result<Dir> {
    let created = create && match mkdirat(parent.file(), name, Mode::RWXU) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(error) => return Err(error.into()),
    };
    let dir = parent.child(name)?;
    if created {
        fchmod(dir.file(), Mode::RWXU)?;
    }
    let meta = dir.file().metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != 0o700 {
        return Err(format!("{name} directory must be private to the current user").into());
    }
    Ok(dir)
}

/// The directory at the absolute `path`, reached through plain directories only.
pub fn open_absolute_dir(path: &Path) -> Result<Dir> {
    let (root, parts) = root_and_parts(path)?;
    descend(root, &parts, false)
}

#[cfg(target_os = "linux")]
pub fn create_absolute_dir(path: &Path) -> Result<Dir> {
    let (root, parts) = root_and_parts(path)?;
    descend(root, &parts, true)
}

/// The directory the file at `path` belongs in, created private to the user where it is
/// missing, and the file name; a directory that exists but is open to others is closed.
#[cfg(unix)]
fn private_dir(path: &Path) -> Result<(Dir, String)> {
    let mut parts = absolute(path)?;
    let name = parts
        .pop()
        .filter(|name| !name.is_empty())
        .ok_or("path must name a file")?
        .to_owned();
    let mut dir = root_dir()?;
    let last = parts.len();
    for (index, part) in parts.iter().enumerate() {
        dir = match dir.child(part) {
            Ok(dir) => dir,
            Err(error) if missing(error.as_ref()) => dir.create_private(part)?,
            Err(error) => return Err(error),
        };
        if index + 1 == last && dir.file().metadata()?.mode() & 0o777 != 0o700 {
            fchmod(dir.file(), Mode::RWXU)?;
        }
    }
    Ok((dir, name))
}

/// The directory the file at `path` belongs in, created where it is missing. Only the
/// user's profile makes a directory private on Windows; there is no mode to set.
#[cfg(windows)]
fn private_dir(path: &Path) -> Result<(Dir, String)> {
    let (root, mut parts) = root_and_parts(path)?;
    let name = parts
        .pop()
        .filter(|name| !name.is_empty())
        .ok_or("path must name a file")?
        .to_owned();
    Ok((descend(root, &parts, true)?, name))
}

/// Replaces the file at the absolute `path` by `data`, private to the user, in one
/// rename: never through a link, never over a file with other names.
pub(crate) fn atomic_config(path: &Path, data: &[u8]) -> Result<()> {
    let (dir, name) = private_dir(path)?;
    #[cfg(unix)]
    let private = Some(PermissionsExt::from_mode(0o600));
    #[cfg(windows)]
    let private: Option<Permissions> = None;
    #[cfg(unix)]
    match statat(dir.file(), name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
            return Err("refusing to replace a symbolic link".into());
        }
        Ok(stat)
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
                || stat.st_nlink != 1 =>
        {
            return Err(Irregular("refusing to replace a non-regular or hardlinked file").into());
        }
        Ok(_) => (),
        Err(Errno::NOENT) => (),
        Err(error) => return Err(error.into()),
    }
    #[cfg(windows)]
    match open_checked(&dir.below(name.as_str())?, false) {
        Err(error) if missing(error.as_ref()) => (),
        Err(error) if refusal(error.as_ref()) == Some(Refusal::Link) => {
            return Err("refusing to replace a symbolic link".into());
        }
        Err(error) => return Err(error),
        Ok(file) => {
            let stat = file.metadata()?;
            if !stat.is_file() || raw::links(&file)? != 1 {
                return Err(
                    Irregular("refusing to replace a non-regular or hardlinked file").into(),
                );
            }
        }
    }
    dir.write(&name, data, private)?;
    dir.sync_all()?;
    Ok(())
}

/// Locks the directory the file at the absolute `path` belongs in, creating it the way
/// [`atomic_config`] does; the lock lasts as long as the guard does.
pub fn config_lock(path: &Path) -> Result<LockGuard> {
    private_dir(path)?.0.lock()
}

/// The `SKILL.md` of the skill folder `folder` below `dir`. A file elsewhere, a folder
/// name that is not one component, or a missing `SKILL.md` is an error.
pub fn skill_file(dir: &Dir, folder: &str) -> Result<File> {
    if folder.contains('/') || matches!(folder, "." | "..") {
        return Err("invalid skill folder".into());
    }
    dir.child(folder)?
        .open_file("SKILL.md")?
        .map(|(file, _)| file)
        .ok_or_else(|| "missing SKILL.md".into())
}

/// A regular file directly below `dir`, opened without following a link at its own name.
/// `None` when it is missing, a symlink, or anything but a regular file.
pub fn open_plain(dir: &Dir, name: impl AsRef<OsStr>) -> Option<File> {
    dir.open_plain(name)
}

/// The way a path is shown to the user: a Windows verbatim path loses the prefix only
/// the system needs, so `\\?\UNC\server\share\dir` reads `\\server\share\dir` and
/// `\\?\C:\dir` reads `C:\dir`; anything else, Unix paths included, is unchanged.
pub fn display_path(path: &Path) -> String {
    plain(&path.display().to_string())
}

/// The text rule of [`display_path`], kept apart from `Path` so it is testable everywhere.
fn plain(text: &str) -> String {
    match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => text
            .strip_prefix(r"\\?\")
            .filter(|rest| !rest.is_empty())
            .unwrap_or(text)
            .to_owned(),
    }
}

/// Resolved system proxy routing and bypass rules. Explicit proxy environment variables
/// take precedence over the OS configuration; PAC/WPAD is not supported.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProxyPolicy {
    http: Option<String>,
    https: Option<String>,
    socks: Option<String>,
    bypass: Vec<String>,
}

impl ProxyPolicy {
    fn from_parts(http: Option<String>, https: Option<String>, socks: Option<String>) -> Option<Self> {
        (http.is_some() || https.is_some() || socks.is_some()).then_some(Self {
            http,
            https,
            socks,
            bypass: Vec::new(),
        })
    }

    fn with_bypass(mut self, raw: &str) -> Self {
        self.bypass.extend(
            raw.split([';', ','])
                .map(str::trim)
                .filter(|entry| !entry.is_empty() && !entry.chars().any(char::is_control))
                .map(str::to_ascii_lowercase),
        );
        self
    }

    /// Desktop proxies have always carried both HTTP and HTTPS through the
    /// configured HTTP(S) endpoint; Windows keeps its per-protocol registry forms.
    fn desktop_fallback(mut self) -> Self {
        if self.https.is_none() {
            self.https = self.http.clone();
        }
        if self.http.is_none() {
            self.http = self.https.clone();
        }
        self
    }

    fn proxy_for(&self, scheme: &str, host: &str, port: Option<u16>) -> Option<&str> {
        if is_loopback_host(host) || self.bypasses(host, port) {
            return None;
        }
        match scheme {
            "http" => self.http.as_deref().or(self.socks.as_deref()),
            "https" => self.https.as_deref().or(self.socks.as_deref()),
            _ => None,
        }
    }

    fn bypasses(&self, host: &str, port: Option<u16>) -> bool {
        self.bypass
            .iter()
            .any(|entry| bypass_matches(entry, host, port))
    }

    fn into_reqwest_proxy(self) -> reqwest::Proxy {
        reqwest::Proxy::custom(move |url| {
            if !matches!(url.scheme(), "http" | "https") {
                return None;
            }
            let host = url.host_str()?;
            self.proxy_for(url.scheme(), host, url.port_or_known_default())
                .map(str::to_owned)
        })
    }
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let host = normalize_host(host);
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback(),
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|ip| ip.is_loopback())
        }
        Err(_) => false,
    }
}

fn split_host_port(entry: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = entry.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        if host.is_empty() {
            return None;
        }
        let tail = &rest[end + 1..];
        if tail.is_empty() {
            return Some((host, None));
        }
        let port = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    if entry.matches(':').count() == 1 {
        let (host, port) = entry.split_once(':')?;
        if host.is_empty() {
            return None;
        }
        return Some((host, Some(port.parse::<u16>().ok()?)));
    }
    (!entry.is_empty()).then_some((entry, None))
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(start) = star {
            pi = start + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

fn bypass_matches(entry: &str, host: &str, port: Option<u16>) -> bool {
    let host = normalize_host(host);
    if entry.eq_ignore_ascii_case("<local>") {
        return is_loopback_host(&host)
            || (host.parse::<std::net::IpAddr>().is_err() && !host.contains('.'));
    }
    let Some((pattern_host, pattern_port)) = split_host_port(entry) else {
        return false;
    };
    if let Some(expected) = pattern_port
        && port != Some(expected)
    {
        return false;
    }
    let pattern_host = normalize_host(pattern_host);
    if pattern_host.is_empty() {
        return false;
    }
    if let Some((network, prefix)) = pattern_host.split_once('/') {
        let (Ok(network), Ok(prefix)) = (
            network.parse::<std::net::IpAddr>(),
            prefix.parse::<u8>(),
        ) else {
            return false;
        };
        let Ok(host) = host.parse::<std::net::IpAddr>() else {
            return false;
        };
        return ip_in_cidr(host, network, prefix);
    }
    if let (Ok(host), Ok(pattern)) = (
        host.parse::<std::net::IpAddr>(),
        pattern_host.parse::<std::net::IpAddr>(),
    ) {
        return canonical_ip(host) == canonical_ip(pattern);
    }
    if pattern_host.contains(['*', '?']) {
        return glob_match(&pattern_host, &host);
    }
    if let Some(domain) = pattern_host.strip_prefix('.') {
        return host.ends_with(&format!(".{domain}"));
    }
    host == pattern_host || host.ends_with(&format!(".{pattern_host}"))
}

fn canonical_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => std::net::IpAddr::V4(v4),
            None => std::net::IpAddr::V6(v6),
        },
        ip => ip,
    }
}

fn ip_in_cidr(host: std::net::IpAddr, network: std::net::IpAddr, prefix: u8) -> bool {
    let (host, network, bits) = match (host, network) {
        (std::net::IpAddr::V4(host), std::net::IpAddr::V4(network)) => {
            (host.octets().to_vec(), network.octets().to_vec(), 32)
        }
        (std::net::IpAddr::V6(host), std::net::IpAddr::V6(network)) => {
            (host.octets().to_vec(), network.octets().to_vec(), 128)
        }
        _ => return false,
    };
    if prefix > bits {
        return false;
    }
    let full = usize::from(prefix / 8);
    let rem = prefix % 8;
    if host[..full] != network[..full] {
        return false;
    }
    rem == 0 || ((host[full] ^ network[full]) & (0xff << (8 - rem))) == 0
}

#[cfg_attr(not(test), allow(dead_code))]
fn normalize_proxy_addr(addr: &str, default_scheme: &str) -> Option<String> {
    let addr = addr.trim();
    if addr.is_empty() || addr.chars().any(char::is_control) {
        return None;
    }
    let text = if addr.contains("://") {
        addr.to_owned()
    } else {
        format!("{default_scheme}://{addr}")
    };
    let parsed = reqwest::Url::parse(&text).ok()?;
    if !matches!(
        parsed.scheme(),
        "http" | "https" | "socks" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) || parsed.host_str().is_none_or(str::is_empty)
    {
        return None;
    }
    Some(text)
}

const PROXY_ENV_NAMES: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

fn proxy_env_set(env: impl Fn(&str) -> bool) -> bool {
    PROXY_ENV_NAMES.iter().any(|name| env(name))
}

#[cfg(any(windows, test))]
pub(crate) fn windows_proxy_policy(
    enabled: bool,
    server: Option<&str>,
    override_list: Option<&str>,
) -> Option<ProxyPolicy> {
    if !enabled {
        return None;
    }
    let raw = server?.trim();
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let mut policy = if !raw.contains('=') {
        let url = normalize_proxy_addr(raw, "http")?;
        ProxyPolicy::from_parts(Some(url.clone()), Some(url), None)?
    } else {
        let (mut http, mut https, mut socks) = (None, None, None);
        for part in raw.split(';') {
            let Some((kind, addr)) = part.split_once('=') else {
                continue;
            };
            match kind.trim().to_ascii_lowercase().as_str() {
                "https" => https = normalize_proxy_addr(addr, "http"),
                "http" => http = normalize_proxy_addr(addr, "http"),
                "socks" | "socks5" | "socks5h" => socks = normalize_proxy_addr(addr, "socks5h"),
                "socks4" | "socks4a" => socks = normalize_proxy_addr(addr, "socks4"),
                _ => (),
            }
        }
        ProxyPolicy::from_parts(http, https, socks)?
    };
    if let Some(overrides) = override_list {
        if overrides.chars().any(char::is_control) {
            return None;
        }
        policy = policy.with_bypass(overrides);
    }
    Some(policy)
}

fn platform_proxy_policy() -> Option<ProxyPolicy> {
    #[cfg(test)]
    if let Some(policy) = injected_os_proxy_policy() {
        return Some(policy);
    }
    #[cfg(windows)]
    {
        raw::system_proxy_policy()
    }
    #[cfg(target_os = "linux")]
    {
        linux_system_proxy()
    }
    #[cfg(target_os = "macos")]
    {
        macos_system_proxy()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

pub(crate) fn system_proxy_policy() -> Option<ProxyPolicy> {
    if proxy_env_set(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty())) {
        return None;
    }
    let mut policy = platform_proxy_policy()?;
    if let Some(no_proxy) = std::env::var_os("NO_PROXY").or_else(|| std::env::var_os("no_proxy")) {
        policy = policy.with_bypass(&no_proxy.to_string_lossy());
    }
    Some(policy)
}

/// Applies the shared system proxy policy (including environment precedence and bypass
/// rules) to a `reqwest` client builder. Without an OS proxy the builder keeps `reqwest`'s
/// own environment-proxy handling.
pub(crate) fn with_system_proxy(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    match system_proxy_policy() {
        Some(policy) => builder.proxy(policy.into_reqwest_proxy()),
        None => builder,
    }
}

#[cfg(test)]
static TEST_OS_PROXY_POLICY: std::sync::Mutex<Option<ProxyPolicy>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn injected_os_proxy_policy() -> Option<ProxyPolicy> {
    TEST_OS_PROXY_POLICY.lock().unwrap().clone()
}

#[cfg(test)]
fn set_injected_os_proxy_policy(policy: Option<ProxyPolicy>) {
    *TEST_OS_PROXY_POLICY.lock().unwrap() = policy;
}

/// Returns the OS system proxy URL when enabled and no explicit proxy environment variable
/// (`HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY`) is set:
/// - Windows: WinINET registry (`HKCU\...\Internet Settings`)
/// - Linux: GNOME / desktop `gsettings` (`org.gnome.system.proxy`)
/// - macOS: `scutil --proxy`
#[cfg_attr(not(test), allow(dead_code))]
pub fn system_proxy_url() -> Option<String> {
    system_proxy_policy().and_then(|policy| policy.https.or(policy.http).or(policy.socks))
}

#[cfg(target_os = "linux")]
fn linux_system_proxy() -> Option<ProxyPolicy> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::time::{Duration, Instant};
    if !["DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"].iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty())) { return None; }
    // One budget for all seven lookups. Never wait for EOF from inherited pipes.
    let deadline = Instant::now() + Duration::from_millis(350);
    let read = |schema: &str, key: &str| -> Option<String> {
        if Instant::now() >= deadline { return None; }
        let mut child = std::process::Command::new("gsettings")
            .args(["get", schema, key]).process_group(0)
            .stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped()).spawn().ok()?;
        let mut pipe = child.stdout.take()?;
        let stop = |child: &mut std::process::Child| {
            if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        };
        if rustix::fs::fcntl_setfl(&pipe, rustix::fs::OFlags::NONBLOCK).is_err() { stop(&mut child); return None; }
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return None,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(4)),
                _ => { stop(&mut child); return None; }
            }
        }
        let mut text = String::new();
        std::io::Read::by_ref(&mut pipe).take(4097).read_to_string(&mut text).ok()?;
        (text.len() <= 4096).then(|| text.trim().trim_matches('\'').to_owned())
    };
    let mode = read("org.gnome.system.proxy", "mode");
    let pick = |sub: &str, scheme: &str| -> Option<String> {
        let host = read(sub, "host").unwrap_or_default();
        let port: u16 = read(sub, "port").and_then(|p| p.parse().ok()).unwrap_or(0);
        if host.is_empty() || host.chars().any(char::is_control) || port == 0 {
            return None;
        }
        let host = if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
            format!("[{ip}]")
        } else if host.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c)) {
            host
        } else {
            return None;
        };
        Some(format!("{scheme}://{host}:{port}"))
    };
    gnome_proxy_policy(
        mode.as_deref(),
        pick("org.gnome.system.proxy.http", "http"),
        pick("org.gnome.system.proxy.https", "http"),
        pick("org.gnome.system.proxy.socks", "socks5h"),
    )
}

#[cfg(target_os = "linux")]
fn gnome_proxy_policy(
    mode: Option<&str>,
    http: Option<String>,
    https: Option<String>,
    socks: Option<String>,
) -> Option<ProxyPolicy> {
    if mode != Some("manual") {
        return None;
    }
    ProxyPolicy::from_parts(http, https, socks).map(ProxyPolicy::desktop_fallback)
}

#[cfg(target_os = "macos")]
fn macos_system_proxy() -> Option<ProxyPolicy> {
    let out = std::process::Command::new("scutil")
        .arg("--proxy")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_macos_scutil_proxy_policy(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_macos_scutil_proxy_policy(raw: &str) -> Option<ProxyPolicy> {
    let mut map = std::collections::HashMap::new();
    for line in raw.lines() {
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim(), v.trim());
        }
    }
    let pick = |enable_key: &str, host_key: &str, port_key: &str, scheme: &str| -> Option<String> {
        if map.get(enable_key).copied() != Some("1") {
            return None;
        }
        let host = map.get(host_key).copied().filter(|h| !h.is_empty())?;
        let port: u16 = map.get(port_key)?.parse().ok()?;
        (port > 0 && !host.chars().any(char::is_control)).then(|| format!("{scheme}://{host}:{port}"))
    };
    ProxyPolicy::from_parts(
        pick("HTTPEnable", "HTTPProxy", "HTTPPort", "http"),
        pick("HTTPSEnable", "HTTPSProxy", "HTTPSPort", "http"),
        pick("SOCKSEnable", "SOCKSProxy", "SOCKSPort", "socks5h"),
    )
    .map(ProxyPolicy::desktop_fallback)
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_macos_scutil_proxy(raw: &str) -> Option<String> {
    parse_macos_scutil_proxy_policy(raw)
        .and_then(|policy| policy.https.or(policy.http).or(policy.socks))
}

/// Parses a Windows `ProxyServer` registry value (`host:port`, `http://host:port`, or
/// `http=host:port;https=host:port;socks=host:port`) into a single proxy URL. Protocol
/// routing and bypass matching use [`windows_proxy_policy`].
#[cfg(any(windows, test))]
pub(crate) fn parse_windows_proxy_server(raw: &str) -> Option<String> {
    windows_proxy_policy(true, Some(raw), None)
        .and_then(|policy| policy.https.or(policy.http).or(policy.socks))
}

/// The user's home directory.
#[cfg(unix)]
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// The device that swallows what is written to it: `NUL` on Windows, `/dev/null`
/// elsewhere. A command line that spells `/dev/null` on Windows names a file instead.
pub fn null_device() -> &'static str {
    if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    }
}

/// The user's home directory.
#[cfg(windows)]
pub fn home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|home| !home.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|home| !home.is_empty()))
        .map(PathBuf::from)
        .or_else(|| {
            let drive = std::env::var_os("HOMEDRIVE").filter(|v| !v.is_empty())?;
            let path = std::env::var_os("HOMEPATH").filter(|v| !v.is_empty())?;
            let mut full = OsString::from(drive);
            full.push(path);
            Some(PathBuf::from(full))
        })
}

/// The directory the configuration lives in: `lyon-rust` below `XDG_CONFIG_HOME`, or
/// below `.config` in the home directory; `%APPDATA%` on Windows.
pub fn config_root() -> Result<PathBuf> {
    #[cfg(unix)]
    {
        let root = match std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
        {
            Some(path) if path.is_absolute() => path,
            Some(_) => return Err("XDG_CONFIG_HOME must be absolute".into()),
            None => home()
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".config"))
                .ok_or("HOME or XDG_CONFIG_HOME is required for profiles")?,
        };
        Ok(root.join("lyon-rust"))
    }
    #[cfg(windows)]
    {
        let root = std::env::var_os("APPDATA")
            .filter(|value| !value.is_empty())
            .ok_or("APPDATA is required for profiles")?;
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            return Err("APPDATA must be absolute".into());
        }
        Ok(root.join("lyon-rust"))
    }
}

/// The directory the session store lives in: `lyon-rust` below `XDG_DATA_HOME`, or below
/// `.local/share` in the home directory; `%LOCALAPPDATA%` on Windows.
pub fn data_root() -> Result<PathBuf> {
    #[cfg(unix)]
    {
        let root = std::env::var_os("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .ok_or("请指定 --store")?;
        Ok(root.join("lyon-rust"))
    }
    #[cfg(windows)]
    {
        let root = std::env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .ok_or("请指定 --store")?;
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            return Err("APPDATA must be absolute".into());
        }
        Ok(root.join("lyon-rust"))
    }
}

/// The shell every command runs through: `/bin/bash -c` with `pipefail` set first when
/// bash is there, else `/bin/sh -c`, on Unix, under a `022` umask so new files are `0644`
/// and directories `0755` whatever this program inherited; `cmd.exe /C` on Windows.
pub fn shell_command(command: &str) -> std::process::Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut shell = if shell_is_bash() {
            let mut bash = std::process::Command::new("/bin/bash");
            bash.arg("-c").arg(format!("set -o pipefail; {command}"));
            bash
        } else {
            let mut sh = std::process::Command::new("/bin/sh");
            sh.args(["-c", command]);
            sh
        };
        // SAFETY: `umask` is a system call; nothing between it and the return allocates
        // or takes a lock.
        unsafe {
            shell.pre_exec(|| {
                libc::umask(0o022);
                Ok(())
            });
        }
        shell
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut shell = std::process::Command::new(
            std::env::var_os("COMSPEC")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "cmd.exe".into()),
        );
        shell.raw_arg(cmd_line(command));
        shell
    }
}

/// The argument line `shell_command` hands `cmd.exe` on Windows, passed raw so the quotes
/// inside `command` reach the shell as written. AutoRun is off, the UTF-8 code page is
/// selected first so `dir` and the like report in UTF-8, the lines of `command` run in
/// order joined with `&`, and control characters that would cut the line short are dropped.
///
/// The lines are not wrapped in a `(...)` block: inside one, every `)` outside quotes
/// closes the block, so `echo done)` or `python -c "print(\")\")"` died with
/// `) was unexpected at this time.` under a wrapper. Comment lines are dropped because
/// `rem` and labels swallow the rest of the line they are on, which would hide every
/// line joined after them.
#[cfg(any(windows, test))]
fn cmd_line(command: &str) -> String {
    let joined = command
        .lines()
        .filter(|line| !line.trim().is_empty() && !is_comment_line(line))
        .collect::<Vec<_>>()
        .join(" & ");
    let joined: String = joined
        .chars()
        .filter(|c| *c == '\t' || !c.is_control())
        .collect();
    if joined.is_empty() {
        raw_cmd_line("chcp 65001 >nul")
    } else {
        raw_cmd_line(&format!("chcp 65001 >nul & {joined}"))
    }
}

#[cfg(any(windows, test))]
fn raw_cmd_line(body: &str) -> String {
    format!("/D /S /C \"{body}\"")
}

/// Hook command line handed to `cmd.exe` unchanged as one raw argument. Hooks keep
/// their own shell selection, multiline body and exit status; only the outer quoting
/// and AutoRun suppression are shared with the general shell constructor.
#[cfg(any(windows, test))]
pub(crate) fn hook_cmd_line(command: &str) -> String {
    raw_cmd_line(command)
}

/// Whether a line is nothing but a comment under cmd.exe: `rem`, `@rem`, or a label,
/// which is how `:: note` is read. `rem` counts as a whole word only, so `remote` is a
/// program.
#[cfg(any(windows, test))]
fn is_comment_line(line: &str) -> bool {
    let line = line.trim_start();
    let line = line.strip_prefix('@').map_or(line, str::trim_start);
    if line.starts_with(':') {
        return true;
    }
    match line.get(..3) {
        Some(head) if head.eq_ignore_ascii_case("rem") => {
            let rest = &line[3..];
            rest.is_empty() || rest.starts_with(char::is_whitespace)
        }
        _ => false,
    }
}

/// The program `/terminal` starts: `$SHELL`, else `/bin/sh`, on Unix; `%COMSPEC%`, else
/// `cmd.exe`, on Windows.
pub fn interactive_shell() -> PathBuf {
    #[cfg(unix)]
    {
        std::env::var_os("SHELL")
            .filter(|shell| !shell.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/bin/sh"))
    }
    #[cfg(windows)]
    {
        std::env::var_os("COMSPEC")
            .filter(|shell| !shell.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("cmd.exe"))
    }
}

/// Whether `/bin/bash` is there to run: the shell [`shell_command`] goes through when it is.
#[cfg(unix)]
pub fn shell_is_bash() -> bool {
    std::fs::metadata("/bin/bash").is_ok_and(|meta| {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    })
}

/// The sentence the shell tool's description ends with, naming the shell that runs.
pub fn shell_note() -> &'static str {
    #[cfg(unix)]
    {
        if shell_is_bash() {
            " Runs through /bin/bash with `set -o pipefail`: a pipeline fails when any of its steps fails, so `| tail` or `| head` never hides the exit status, and `$PIPESTATUS` is available."
        } else {
            " Runs through /bin/sh: a pipeline's exit status is that of its last step, so check the exit status before piping the output."
        }
    }
    #[cfg(windows)]
    {
        r#" Runs through cmd.exe. To leave a desktop app running, use shell with start "" "C:\path\app.exe" <NUL >NUL 2>&1. background_run kills descendants when its launcher exits. Windows PowerShell 5.1 reads a UTF-8 script without BOM in the legacy ANSI code page, so a .ps1 containing non-ASCII text fails with errors like `Missing closing '}'`; write_file adds the BOM to such scripts automatically, and `powershell -File script.ps1` then runs them as intended."#
    }
}

/// Starts `command` in a process group of its own on Unix, so the whole tree below it can
/// be ended at once. On Windows, starts the child suspended in a new process group
/// (`CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP`) so [`Group::of`] can assign it to a job
/// object before it can spawn any descendants, then resume it.
pub fn own_group(command: &mut tokio::process::Command) {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command
            .as_std_mut()
            .creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
}

/// System directories appended to a child's `PATH` when they exist.
#[cfg(unix)]
const SYSTEM_PATH_DIRS: [&str; 6] = [
    "/usr/local/bin",
    "/usr/local/go/bin",
    "/opt/homebrew/bin",
    "/home/linuxbrew/.linuxbrew/bin",
    "/usr/bin",
    "/bin",
];

/// `(name, home)` of the `/etc/passwd` line whose user id is `uid`.
#[cfg(unix)]
fn passwd_line(raw: &str, uid: u32) -> Option<(&str, &str)> {
    raw.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let _password = fields.next()?;
        let id = fields.next()?.parse::<u32>().ok()?;
        let _group = fields.next()?;
        let _gecos = fields.next()?;
        let home = fields.next()?;
        (id == uid && !home.is_empty()).then_some((name, home))
    })
}

/// `(name, home)` the password database lists for `uid`: `getpwuid_r`, which also asks
/// NSS, then a parse of `/etc/passwd` when that fails or lists nothing.
#[cfg(unix)]
fn passwd_entry(uid: libc::uid_t) -> Option<(OsString, PathBuf)> {
    use std::ffi::CStr;
    let mut size = 16 * 1024usize;
    loop {
        let mut buffer = vec![0u8; size];
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `entry`, `buffer` and `found` are valid for the call and owned here.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                &mut entry,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE && size < 1024 * 1024 {
            size *= 2;
            continue;
        }
        if status != 0 || found.is_null() || entry.pw_name.is_null() || entry.pw_dir.is_null() {
            return None;
        }
        // SAFETY: both pointers are into `buffer`, alive here, and NUL-terminated by the call.
        let (name, dir) = unsafe {
            (
                CStr::from_ptr(entry.pw_name).to_bytes(),
                CStr::from_ptr(entry.pw_dir).to_bytes(),
            )
        };
        return (!dir.is_empty()).then(|| {
            (
                OsString::from(OsStr::from_bytes(name)),
                PathBuf::from(OsStr::from_bytes(dir)),
            )
        });
    }
}

/// `(name, home)` of the current user from the password database.
#[cfg(unix)]
fn current_passwd_entry() -> Option<(OsString, PathBuf)> {
    // SAFETY: `getuid` only reads.
    let uid = unsafe { libc::getuid() };
    passwd_entry(uid).or_else(|| {
        let raw = std::fs::read_to_string("/etc/passwd").ok()?;
        passwd_line(&raw, uid).map(|(name, home)| (OsString::from(name), PathBuf::from(home)))
    })
}

/// The environment variables read from this process that shape a child's; `tmpdir` is
/// the first directory among `$TMPDIR` and `/tmp` that takes a file, `None` when neither
/// does.
#[cfg(unix)]
struct ParentVars {
    home: Option<OsString>,
    user: Option<OsString>,
    lang: Option<OsString>,
    path: Option<OsString>,
    tmpdir: Option<PathBuf>,
}

#[cfg(unix)]
fn nonempty(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

#[cfg(unix)]
impl ParentVars {
    fn current() -> Self {
        Self {
            home: nonempty("HOME"),
            user: nonempty("USER"),
            lang: nonempty("LANG"),
            path: nonempty("PATH"),
            tmpdir: writable_tmp(nonempty("TMPDIR").as_deref()),
        }
    }
}

/// `v20.11.0` as `[20, 11, 0]`, so versions sort by number and not by spelling.
#[cfg(unix)]
fn version_key(name: &str) -> Option<Vec<u64>> {
    let version = name.strip_prefix('v')?;
    let parts: Vec<u64> = version.split('.').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    (!parts.is_empty()).then_some(parts)
}

/// `bin` below the highest-numbered `~/.nvm/versions/node/<version>`.
#[cfg(unix)]
fn newest_nvm_bin(versions: &Path) -> Option<PathBuf> {
    std::fs::read_dir(versions)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let key = version_key(&entry.file_name().into_string().ok()?)?;
            Some((key, entry.path().join("bin")))
        })
        .max_by_key(|(key, _)| key.clone())
        .map(|(_, bin)| bin)
}

/// The directory of the newest `node` under `~/.vscode-server` (or its Insiders twin):
/// the server's own binary, which is what a remote host without a system `node` has.
#[cfg(unix)]
fn newest_vscode_node_dir(home: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for server in [".vscode-server", ".vscode-server-insiders"] {
        let base = home.join(server);
        for (list, inside) in [("bin", "node"), ("cli/servers", "server/node")] {
            let Ok(entries) = std::fs::read_dir(base.join(list)) else {
                continue;
            };
            for entry in entries.flatten() {
                let node = entry.path().join(inside);
                let Ok(meta) = std::fs::metadata(&node) else {
                    continue;
                };
                if !meta.is_file() || meta.mode() & 0o111 == 0 {
                    continue;
                }
                let Ok(modified) = meta.modified() else {
                    continue;
                };
                if newest.as_ref().is_none_or(|(time, _)| modified > *time) {
                    let dir = Path::new(inside)
                        .parent()
                        .filter(|dir| !dir.as_os_str().is_empty())
                        .map(|dir| entry.path().join(dir))
                        .unwrap_or_else(|| entry.path());
                    newest = Some((modified, dir));
                }
            }
        }
    }
    newest.map(|(_, dir)| dir)
}

/// Whether `dir` holds an executable `node`.
#[cfg(unix)]
fn has_node(dir: &Path) -> bool {
    std::fs::metadata(dir.join("node")).is_ok_and(|meta| {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    })
}

/// `PATH` for a child: the entries it already has, in their order, then the directories
/// below the home directory and the system ones when they exist, each once; and, when
/// no entry has `node`, the directory of the newest one under `~/.vscode-server`.
#[cfg(unix)]
fn extended_path(existing: Option<&OsStr>, home: Option<&Path>) -> OsString {
    fn push_once(parts: &mut Vec<PathBuf>, dir: PathBuf) {
        if !dir.as_os_str().is_empty() && !parts.contains(&dir) {
            parts.push(dir);
        }
    }
    let mut parts: Vec<PathBuf> = Vec::new();
    if let Some(existing) = existing {
        for dir in std::env::split_paths(existing) {
            push_once(&mut parts, dir);
        }
    }
    if let Some(home) = home {
        for name in [".local/bin", ".cargo/bin", ".volta/bin", ".bun/bin"] {
            let dir = home.join(name);
            if dir.is_dir() {
                push_once(&mut parts, dir);
            }
        }
        if let Some(bin) = newest_nvm_bin(&home.join(".nvm/versions/node")).filter(|dir| dir.is_dir()) {
            push_once(&mut parts, bin);
        }
    }
    for dir in SYSTEM_PATH_DIRS.iter().map(PathBuf::from).filter(|dir| dir.is_dir()) {
        push_once(&mut parts, dir);
    }
    if !parts.iter().any(|dir| has_node(dir))
        && let Some(dir) = home.and_then(newest_vscode_node_dir)
    {
        push_once(&mut parts, dir);
    }
    if parts.is_empty() {
        parts.push(PathBuf::from("/usr/bin"));
        parts.push(PathBuf::from("/bin"));
    }
    std::env::join_paths(parts).unwrap_or_else(|_| OsString::from("/usr/bin:/bin"))
}

/// Whether a new file can be created in `dir`, tried by creating and removing one.
pub fn takes_a_file(dir: &Path) -> bool {
    let probe = dir.join(format!(".lyon-probe-{}-{}", std::process::id(), serial()));
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe);
    match created {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// The first directory among `$TMPDIR` (when set and not empty) and `/tmp` that takes a
/// new file; `None` when neither does.
#[cfg(unix)]
pub fn writable_tmp(tmpdir: Option<&OsStr>) -> Option<PathBuf> {
    tmpdir
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from("/tmp")])
        .find(|dir| takes_a_file(dir))
}

/// `session` reduced to the characters a directory name takes, within 32; the process id
/// when nothing is left.
fn session_id(session: &str) -> String {
    let id: String = session
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(32)
        .collect();
    if id.is_empty() {
        format!("p{}", std::process::id())
    } else {
        id
    }
}

/// `<workspace>/.lyon-tmp/<session>`: where a session keeps temporary files when the
/// system takes none.
pub fn session_tmp_dir(workspace: &Path, session: &str) -> PathBuf {
    workspace.join(".lyon-tmp").join(session_id(session))
}

#[cfg(target_os = "linux")]
mod session_tmp {
    use super::*;
    use rustix::fs::{RenameFlags, ResolveFlags, openat2, renameat_with};
    use std::{
        collections::HashMap,
        fs::Metadata,
        io::Read,
        sync::{LazyLock, Mutex},
        time::{Duration, SystemTime},
    };

    const WEEK: Duration = Duration::from_secs(7 * 86_400);
    const LIMIT: usize = 64;

    // A reused inode alone must never let an old receipt authorize a new directory.
    fn identity(meta: &Metadata) -> Result<String> {
        let birth = meta.created()?.duration_since(SystemTime::UNIX_EPOCH)?;
        Ok(format!(
            "{}.{}.{}",
            meta.dev(),
            meta.ino(),
            birth.as_nanos()
        ))
    }

    fn owned(meta: &Metadata) -> bool {
        meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o077 == 0
    }

    struct Store {
        dir: Dir,
        scope: String,
    }

    impl Store {
        fn open(config: &Path, workspace: &Path, root: &Dir, parent: &Dir) -> Result<Self> {
            if config.starts_with(workspace) {
                return Err("session receipts must be outside the workspace".into());
            }
            let root_meta = root.file.metadata()?;
            let key = identity(&root_meta)?;
            let scope = format!(
                "lyon-session-v1 {key} {}",
                identity(&parent.file.metadata()?)?
            );
            // Tests have their own private trust root below the sandbox's TMPDIR.
            #[cfg(test)]
            let (mut dir, parts) = (
                open_absolute_dir(config.parent().ok_or("no fixture")?)?,
                vec!["config".to_owned()],
            );
            #[cfg(not(test))]
            let (mut dir, parts) = (root_dir()?, absolute(config)?);
            // Do not chmod existing configuration or accept a planted receipt directory.
            let first_private = parts.len();
            for (index, part) in parts
                .into_iter()
                .chain(["session-tmp-v1".to_owned(), key])
                .enumerate()
            {
                dir = match dir.child(&part) {
                    Ok(child) => child,
                    Err(e) if missing(e.as_ref()) => {
                        mkdirat(&dir.file, &part, Mode::RWXU)?;
                        dir.child(&part)?
                    }
                    Err(e) => return Err(e),
                };
                let meta = dir.file.metadata()?;
                if (meta.dev(), meta.ino()) == (root_meta.dev(), root_meta.ino())
                    || (index >= first_private && !owned(&meta))
                    || (meta.uid() != 0 && meta.uid() != rustix::process::geteuid().as_raw())
                    || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
                {
                    return Err(format!("untrusted config directory: {part}").into());
                }
            }
            let meta = dir.file.metadata()?;
            if meta.dev() != parent.file.metadata()?.dev() {
                return Err("cannot privately stage session directories".into());
            }
            Ok(Self { dir, scope })
        }

        fn proof(&self, name: &str, child: &Metadata, file: &File) -> Result<String> {
            Ok(format!(
                "{} {name} {} {}\n",
                self.scope,
                identity(child)?,
                identity(&file.metadata()?)?
            ))
        }

        fn register(&self, id: &str, child: &Dir) -> Result<Receipt> {
            let meta = child.file.metadata()?;
            let pid = std::process::id();
            let name = format!("{id}.{pid}.{}", meta.ino());
            let dir = self.dir.reopen()?;
            let file = self.dir.create_exclusive(&name)?;
            let receipt = Receipt { dir, name, file };
            receipt.file.try_lock()?;
            (&receipt.file)
                .write_all(self.proof(&receipt.name, &meta, &receipt.file)?.as_bytes())?;
            Ok(receipt)
        }

        // mkdirat doesn't return an fd. Open the new directory in private before
        // publishing it, so a racing workspace replacement can never get a receipt.
        fn publish(&self, parent: &Dir, id: &str) -> Result<Dir> {
            let tmp = temporary_name();
            mkdirat(&self.dir.file, tmp.as_str(), Mode::RWXU)?;
            let result = self.dir.child(&tmp).and_then(|child| {
                move_new(&self.dir, &tmp, parent, id)?;
                Ok(child)
            });
            if result.is_err() {
                let _ = self.dir.rmdir(&tmp);
            }
            result
        }

        fn sweep(&self, parent: &Dir, now: SystemTime) -> Result<()> {
            for entry in RawDir::read_from(&self.dir.file)?.take(LIMIT) {
                let entry = entry?;
                if entry.file_type() == FileType::RegularFile
                    && let Ok(name) = entry.file_name().to_str()
                {
                    let _ = self.reap(parent, name, now);
                }
            }
            Ok(())
        }

        fn reap(&self, parent: &Dir, name: &str, now: SystemTime) -> Result<()> {
            let mut parts = name.split('.');
            let id = parts.next().ok_or("missing session")?;
            let pid: u32 = parts.next().ok_or("missing pid")?.parse()?;
            if id != session_id(id) || !(1..=4_194_304).contains(&pid) {
                return Ok(());
            }
            let Some((mut file, _)) = self.dir.open_file(name)? else {
                return Ok(());
            };
            file.try_lock()?;
            let meta = file.metadata()?;
            let expired = |m: &Metadata| -> Result<bool> {
                Ok(owned(m) && now.duration_since(m.created()?.max(m.modified()?))? >= WEEK)
            };
            if meta.len() > 512 || !expired(&meta)? {
                return Ok(());
            }
            let child = subdir(parent, OsStr::new(id))?;
            let meta = child.file.metadata()?;
            if !expired(&meta)? || name != format!("{id}.{pid}.{}", meta.ino()) {
                return Ok(());
            }
            let mut text = String::new();
            Read::by_ref(&mut file)
                .take(513)
                .read_to_string(&mut text)?;
            if text != self.proof(name, &meta, &file)?
                || rustix::process::test_kill_process(Pid::from_raw(pid as i32).unwrap())
                    != Err(Errno::SRCH)
            {
                return Ok(());
            }
            // A session owns the directory, not arbitrary children left in it.
            for entry in RawDir::read_from(&child.file)?.take(3) {
                if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
                    return Ok(());
                }
            }
            // Linux has no unlink-if-same-inode. Claim the name without overwriting
            // anything, then compare against the still-open fd in private before rmdir.
            if !same(parent, id, &child.file) || !same(&self.dir, name, &file) {
                return Ok(());
            }
            let tmp = temporary_name();
            move_new(parent, id, &self.dir, &tmp)?;
            if same(&self.dir, &tmp, &child.file) && self.dir.rmdir(&tmp).is_ok() {
                if same(&self.dir, name, &file) {
                    self.dir.remove(name)?;
                }
            } else {
                move_new(&self.dir, &tmp, parent, id)?;
            }
            Ok(())
        }
    }

    fn move_new(from: &Dir, old: &str, to: &Dir, new: &str) -> Result<()> {
        Ok(renameat_with(
            &from.file,
            old,
            &to.file,
            new,
            RenameFlags::NOREPLACE,
        )?)
    }

    fn subdir(parent: &Dir, name: &OsStr) -> Result<Dir> {
        let fd = openat2(
            &parent.file,
            name,
            dir_flags(),
            Mode::empty(),
            ResolveFlags::NO_XDEV,
        )?;
        Ok(Dir { file: fd.into() })
    }

    fn same(parent: &Dir, name: &str, file: &File) -> bool {
        let Ok(stat) = statat(&parent.file, name, AtFlags::SYMLINK_NOFOLLOW) else {
            return false;
        };
        file.metadata()
            .is_ok_and(|m| m.dev() == stat.st_dev && m.ino() == stat.st_ino)
    }

    struct Receipt {
        dir: Dir,
        name: String,
        file: File,
    }

    impl Drop for Receipt {
        fn drop(&mut self) {
            if same(&self.dir, &self.name, &self.file) {
                let _ = self.dir.remove(&self.name);
            }
        }
    }

    struct Active {
        child: Dir,
        receipt: Option<Receipt>,
    }

    // SessionTmp in tools keeps only a path. Pin the original inode until its Drop,
    // even when private storage, birth times or cross-directory renames are unavailable.
    static ACTIVE: LazyLock<Mutex<HashMap<PathBuf, Active>>> = LazyLock::new(Mutex::default);

    #[cfg(test)]
    thread_local! {
        // Never consult the user's config from unit tests, including tools' Drop tests.
        pub(super) static FIXTURE: std::cell::RefCell<Option<(PathBuf, SystemTime)>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn create(root: &Dir, parent: &Dir, id: &str, path: &Path) -> Result<()> {
        #[cfg(not(test))]
        let (config, now) = (config_root().ok(), SystemTime::now());
        #[cfg(test)]
        let (config, now) = FIXTURE.with_borrow(|f| match f {
            Some((config, now)) => (Some(config.clone()), *now),
            None => (None, SystemTime::now()),
        });
        let store = config
            .and_then(|config| Store::open(&config, path.parent()?.parent()?, root, parent).ok());
        if let Some(store) = &store
            && same(root, ".lyon-tmp", &parent.file)
        {
            let _ = store.sweep(parent, now);
        }
        let active = if let Some(store) = store
            && let Ok(child) = store.publish(parent, id)
        {
            let receipt = store.register(id, &child).ok();
            Active { child, receipt }
        } else {
            mkdirat(&parent.file, id, Mode::RWXU)?;
            Active {
                child: parent.child(id)?,
                receipt: None,
            }
        };
        ACTIVE.lock().unwrap().insert(path.to_owned(), active);
        Ok(())
    }

    pub(super) fn finish(path: &Path) {
        let Some(active) = ACTIVE.lock().unwrap().remove(path) else {
            return;
        };
        drop(active.receipt);
        let id = path.file_name().unwrap().to_str().unwrap();
        if let Ok(parent) = open_absolute_dir(path.parent().unwrap())
            && same(&parent, id, &active.child.file)
            && empty_live(&active.child, 0).is_ok()
            && same(&parent, id, &active.child.file)
        {
            let _ = parent.rmdir(id);
        }
    }

    // Only normal Drop clears the contents of its own live session. Never cross a mount.
    fn empty_live(dir: &Dir, depth: usize) -> Result<()> {
        if depth >= 64 {
            return Err("session directory too deep".into());
        }
        for entry in RawDir::read_from(&dir.file)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            match unlinkat(&dir.file, name, AtFlags::empty()) {
                Err(Errno::ISDIR) => {
                    let child = subdir(dir, OsStr::from_bytes(name.to_bytes()))?;
                    empty_live(&child, depth + 1)?;
                    unlinkat(&dir.file, name, AtFlags::REMOVEDIR)?;
                }
                other => other?,
            }
        }
        Ok(())
    }
}

/// Creates the session's directory below the workspace and returns it.
pub fn create_session_tmp(workspace: &Path, session: &str) -> Result<PathBuf> {
    let dir = session_tmp_dir(workspace, session);
    let root = open_absolute_dir(workspace)?;
    let parent = root.child_or_create(".lyon-tmp")?;
    #[cfg(target_os = "linux")]
    session_tmp::create(&root, &parent, &session_id(session), &dir)?;
    #[cfg(all(unix, not(target_os = "linux")))]
    mkdirat(&parent.file, session_id(session).as_str(), Mode::RWXU)?;
    #[cfg(windows)]
    parent.mkdir(&session_id(session))?;
    Ok(dir)
}

/// Removes the session's directory below the workspace, for the end of a run whether it
/// reached its limit or was interrupted. Nothing happens when the directory is gone.
pub fn cleanup_session_tmp(workspace: &Path, session: &str) {
    #[cfg(target_os = "linux")]
    session_tmp::finish(&session_tmp_dir(workspace, session));
    #[cfg(not(target_os = "linux"))]
    if open_absolute_dir(workspace)
        .and_then(|root| root.child(".lyon-tmp"))
        .is_ok()
    {
        let _ = std::fs::remove_dir_all(session_tmp_dir(workspace, session));
    }
}

/// The variables a Unix child gets after `env_clear`: `HOME` and `USER` (from the password
/// database when unset or empty), `LANG` (`C.UTF-8` when empty), a `PATH` built by
/// [`extended_path`], `TMPDIR` pointing at the first directory that takes a file —
/// `tmp_fallback` when neither `$TMPDIR` nor `/tmp` does — and `PLAYWRIGHT_BROWSERS_PATH`
/// when `~/.cache/ms-playwright` exists.
#[cfg(unix)]
fn unix_child_env(
    parent: &ParentVars,
    passwd: Option<(OsString, PathBuf)>,
    tmp_fallback: Option<&Path>,
) -> Vec<(&'static str, OsString)> {
    let mut env = Vec::new();
    let home = parent
        .home
        .clone()
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| passwd.as_ref().map(|(_, home)| home.clone()));
    if let Some(home) = &home {
        env.push(("HOME", home.as_os_str().to_owned()));
    }
    if let Some(user) = parent
        .user
        .clone()
        .filter(|user| !user.is_empty())
        .or_else(|| passwd.as_ref().map(|(name, _)| name.clone()))
    {
        env.push(("USER", user));
    }
    env.push((
        "LANG",
        parent
            .lang
            .clone()
            .filter(|lang| !lang.is_empty())
            .unwrap_or_else(|| "C.UTF-8".into()),
    ));
    env.push(("PATH", extended_path(parent.path.as_deref(), home.as_deref())));
    let tmp = parent
        .tmpdir
        .clone()
        .or_else(|| tmp_fallback.filter(|dir| takes_a_file(dir)).map(PathBuf::from));
    if let Some(tmp) = tmp {
        env.push(("TMPDIR", tmp.into_os_string()));
    }
    if let Some(home) = &home {
        let browsers = home.join(".cache/ms-playwright");
        if browsers.is_dir() {
            env.push(("PLAYWRIGHT_BROWSERS_PATH", browsers.into_os_string()));
        }
    }
    env
}

/// Keeps the variables a Unix child needs after `env_clear`: see [`unix_child_env`]. The
/// tokio twin of [`keep_basics_std`] for a caller that builds its command with tokio.
/// Both then add the active profile's `env` and `tmpdir`, as the Windows pair does.
#[cfg(unix)]
#[allow(dead_code)]
pub fn keep_basics(command: &mut tokio::process::Command, tmp_fallback: Option<&Path>) {
    for (name, value) in unix_child_env(&ParentVars::current(), current_passwd_entry(), tmp_fallback) {
        command.env(name, value);
    }
    apply_extra_env(command.as_std_mut());
}

#[cfg(unix)]
pub fn keep_basics_std(command: &mut std::process::Command, tmp_fallback: Option<&Path>) {
    for (name, value) in unix_child_env(&ParentVars::current(), current_passwd_entry(), tmp_fallback) {
        command.env(name, value);
    }
    apply_extra_env(command);
}

/// Keeps the variables a Windows program needs to start and locate user/system tools
/// after `env_clear`, while still excluding API keys and secrets. Also configures Python
/// UTF-8 stdio so piped Chinese output is not mojibake under CP936/GBK.
#[cfg(windows)]
const WINDOWS_BASIC_ENVS: &[&str] = &[
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "COMSPEC",
    "PATHEXT",
    "PATH",
    "TEMP",
    "TMP",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "COMMONPROGRAMFILES",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
];

#[cfg(windows)]
pub fn keep_basics(command: &mut tokio::process::Command) {
    for name in WINDOWS_BASIC_ENVS {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("PYTHONUTF8", "1");
    command.env("PYTHONIOENCODING", "utf-8");
    apply_extra_env(command.as_std_mut());
}

#[cfg(windows)]
pub fn keep_basics_std(command: &mut std::process::Command) {
    for name in WINDOWS_BASIC_ENVS {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("PYTHONUTF8", "1");
    command.env("PYTHONIOENCODING", "utf-8");
    apply_extra_env(command);
}

/// The configured `env` and `tmpdir` of the active profile (`profiles.rs`), on every
/// platform; after the basics, so a configured temp directory replaces the inherited one.
/// A child that gets no basics, a hook or an MCP server, calls it alone.
pub(crate) fn apply_extra_env(command: &mut std::process::Command) {
    for (name, value) in crate::profiles::extra_env() {
        command.env(name, value);
    }
}

/// Gives the file at `temporary` its final name `path` only when nothing of that name
/// exists, so a file another process published meanwhile is never replaced. The caller
/// removes the temporary name when it is left behind.
pub fn publish_new(temporary: &Path, path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        match rustix::fs::renameat_with(
            rustix::fs::CWD,
            temporary,
            rustix::fs::CWD,
            path,
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) | Err(Errno::EXIST) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(not(unix))]
    {
        // Same non-overwriting move as staged publication: the caller's cleanup removes
        // the temporary name on either outcome, leaving one complete destination.
        match move_no_replace(temporary, path) {
            Ok(()) => Ok(()),
            Err(error) if already_exists(&error) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// A destination collision is a real result, never a transient scanner hold.
#[cfg(any(windows, test))]
fn already_exists(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::AlreadyExists
        || matches!(error.raw_os_error(), Some(80 | 183))
}

#[cfg(windows)]
pub(crate) fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<u16>>()
    };
    let (from, to) = (wide(from), wide(to));
    retry_transient(|| {
        // SAFETY: both paths are nul-terminated and live for the call.
        if unsafe { raw::move_file(from.as_ptr(), to.as_ptr()) } == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    })
}

/// The tree a child started through [`own_group`] leads, ended with everything in it
/// when dropped. On Unix it is the child's process group. On Windows it is the job
/// object the suspended child was assigned to before being resumed, closed here so that
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` ends the tree.
#[derive(Debug)]
pub struct Group {
    #[cfg(unix)]
    pid: Pid,
    #[cfg(windows)]
    job: OwnedHandle,
    armed: bool,
}

impl Group {
    /// The tree `child` leads; `None` when the child has no id or (on Windows) when
    /// creating/assigning the job object or resuming the child fails.
    pub fn of(child: &tokio::process::Child) -> Option<Self> {
        #[cfg(unix)]
        {
            Pid::from_raw(child.id()? as i32).map(|pid| Self { pid, armed: true })
        }
        #[cfg(windows)]
        {
            child.id()?;
            let job = raw::job(child)?;
            Some(Self { job, armed: true })
        }
    }

    /// Releases the guard after a normal exit so detached GUI apps launched by the command
    /// survive instead of being terminated on drop. Timeouts and cancellations leave the guard
    /// armed so runaway trees are still killed.
    pub fn disarm(&mut self) -> std::io::Result<()> {
        #[cfg(windows)]
        if !raw::clear_kill_on_close(&self.job) {
            return Err(std::io::Error::last_os_error());
        }
        self.armed = false;
        Ok(())
    }

    /// Ends every process in the tree now.
    pub fn kill(&self) {
        #[cfg(unix)]
        let _ = kill_process_group(self.pid, Signal::KILL);
        #[cfg(windows)]
        raw::terminate(&self.job);
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if self.armed {
            self.kill();
        }
    }
}

/// How long `taskkill.exe` may take to end a process tree before the helper itself
/// is killed and the operation reported as failed.
#[cfg(windows)]
const TASKKILL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Exact executable and arguments for ending a Windows process tree. Portable so
/// the argument order and fail-closed PID validation are unit-tested on Linux.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct TaskkillInvocation {
    exe: std::path::PathBuf,
    args: Vec<String>,
}

#[cfg(any(windows, test))]
fn taskkill_invocation(
    system_dir: &std::path::Path,
    pid: u32,
) -> std::result::Result<TaskkillInvocation, String> {
    if pid == 0 {
        return Err("refusing to terminate pid 0".into());
    }
    if !system_dir.is_absolute() {
        return Err(format!(
            "system directory is not absolute: {}",
            system_dir.display()
        ));
    }
    Ok(TaskkillInvocation {
        exe: system_dir.join("taskkill.exe"),
        args: vec!["/PID".into(), pid.to_string(), "/T".into(), "/F".into()],
    })
}

#[cfg(any(windows, test))]
fn build_taskkill_invocation(
    resolve_system_dir: impl FnOnce() -> std::result::Result<std::path::PathBuf, String>,
    pid: u32,
) -> std::result::Result<TaskkillInvocation, String> {
    if pid == 0 {
        return Err("refusing to terminate pid 0".into());
    }
    let system_dir = resolve_system_dir()?;
    taskkill_invocation(&system_dir, pid)
}

/// Waits for a bounded helper process, killing it on timeout, and reports a
/// nonzero exit as a helper failure distinct from a successful termination.
#[cfg(any(windows, test))]
fn wait_taskkill_child(
    mut child: std::process::Child,
    timeout: std::time::Duration,
) -> std::result::Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!("taskkill helper failed (exit status {status})"));
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                let cleanup = terminate_taskkill_child(&mut child, deadline, timeout);
                let mut message = format!(
                    "taskkill helper timed out after {} ms",
                    timeout.as_millis()
                );
                if let Err(error) = cleanup {
                    message.push_str(&format!("; {error}"));
                }
                return Err(message);
            }
            Err(error) => {
                let cleanup = terminate_taskkill_child(&mut child, deadline, timeout);
                let mut message = format!("taskkill helper wait failed: {error}");
                if let Err(cleanup_error) = cleanup {
                    message.push_str(&format!("; {cleanup_error}"));
                }
                return Err(message);
            }
        }
    }
}

/// Kills a helper and reaps it before the one absolute `deadline` the caller has
/// already waited to, reporting either a failed kill (when the child is still
/// running) or a reap that could not finish in the time left.
#[cfg(any(windows, test))]
fn terminate_taskkill_child(
    child: &mut std::process::Child,
    deadline: std::time::Instant,
    timeout: std::time::Duration,
) -> std::result::Result<(), String> {
    let kill_error = child.kill().err();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                if let Some(error) = kill_error {
                    return Err(format!("kill reported failure: {error}"));
                }
                return Ok(());
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                return Err(match kill_error {
                    Some(error) => format!(
                        "kill failed ({error}) and helper did not exit before the {} ms deadline",
                        timeout.as_millis()
                    ),
                    None => format!(
                        "helper did not exit before the {} ms deadline after kill",
                        timeout.as_millis()
                    ),
                });
            }
            Err(error) => {
                return Err(match kill_error {
                    Some(kill_error) => {
                        format!("wait failed ({error}) after kill failed ({kill_error})")
                    }
                    None => format!("wait failed after kill: {error}"),
                });
            }
        }
    }
}

#[cfg(windows)]
fn kill_windows_tree(pid: u32) -> std::result::Result<(), String> {
    let invocation = build_taskkill_invocation(
        || {
            raw::system_directory()
                .map_err(|error| format!("GetSystemDirectoryW failed: {error}"))
        },
        pid,
    )?;
    let metadata = std::fs::metadata(&invocation.exe)
        .map_err(|error| format!("cannot resolve {}: {error}", invocation.exe.display()))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(format!(
            "resolved taskkill helper is not an executable file: {}",
            invocation.exe.display()
        ));
    }
    use std::os::windows::process::CommandExt;
    let child = std::process::Command::new(&invocation.exe)
        .args(&invocation.args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", invocation.exe.display()))?;
    wait_taskkill_child(child, TASKKILL_TIMEOUT)
}

/// Ends the process `pid` and its descendants at once, whatever state it is in.
/// On Windows this resolves the absolute system `taskkill.exe` via the wide API
/// and fails closed: it never falls back to PATH, the current directory or the
/// executable's tree flag alone. Managed job objects (`Group::kill`) remain the
/// path for children Lyon launches itself.
pub fn kill(pid: u32) {
    #[cfg(unix)]
    if let Some(pid) = Pid::from_raw(pid as i32) {
        let _ = kill_process(pid, Signal::KILL);
    }
    #[cfg(windows)]
    {
        if let Err(error) = kill_windows_tree(pid) {
            eprintln!("cannot terminate process tree {pid}: {error}");
        }
    }
}

#[cfg(test)]
mod taskkill_tests {
    use super::*;

    #[test]
    fn invocation_uses_absolute_system_taskkill_and_tree_force_flags() {
        #[cfg(windows)]
        let system_dir = std::path::Path::new(r"C:\Windows\System32");
        #[cfg(not(windows))]
        let system_dir = std::path::Path::new("/Windows/System32");
        let invocation = taskkill_invocation(system_dir, 4321).unwrap();
        assert_eq!(invocation.exe, system_dir.join("taskkill.exe"));
        assert_eq!(invocation.args, ["/PID", "4321", "/T", "/F"]);

        let error = taskkill_invocation(system_dir, 0)
            .unwrap_err()
            .to_string();
        assert!(error.contains("pid 0"), "{error}");
        let error = taskkill_invocation(std::path::Path::new("Windows/System32"), 7)
            .unwrap_err()
            .to_string();
        assert!(error.contains("absolute"), "{error}");
        let error = taskkill_invocation(std::path::Path::new(""), 7)
            .unwrap_err()
            .to_string();
        assert!(error.contains("absolute"), "{error}");
    }

    #[test]
    fn invalid_pid_and_resolver_failure_are_fail_closed() {
        let error = build_taskkill_invocation(
            || panic!("resolver must not run for pid 0"),
            0,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("pid 0"), "{error}");

        let error =
            build_taskkill_invocation(|| Err("GetSystemDirectoryW failed: 5".into()), 99)
                .unwrap_err()
                .to_string();
        assert!(error.contains("GetSystemDirectoryW"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn helper_nonzero_exit_and_timeout_are_reported_as_failures() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let child = Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let error = wait_taskkill_child(child, Duration::from_secs(2))
            .unwrap_err()
            .to_string();
        assert!(error.contains("exit status"), "{error}");

        let child = Command::new("/bin/sh")
            .args(["-c", "sleep 5"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let error = wait_taskkill_child(child, Duration::from_millis(200))
            .unwrap_err()
            .to_string();
        assert!(error.contains("timed out"), "{error}");
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "cleanup must share the one deadline, took {:?}",
            started.elapsed()
        );

        let child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_taskkill_child(child, Duration::from_secs(2)).unwrap();
    }

    #[test]
    fn source_never_invokes_bare_taskkill_from_path() {
        let source = include_str!("platform.rs");
        let bare = format!("Command::new({}taskkill{})", '"', '"');
        assert!(!source.contains(&bare), "bare taskkill lookup would inherit CWD/PATH");
        assert!(source.contains("get_system_directory_w"));
        assert!(source.contains("\"/T\".into()"));
    }
}

/// Resolves when the process is asked to terminate: SIGTERM where signals exist; never on
/// Windows, where Ctrl+C (`tokio::signal::ctrl_c`) is the only request.
pub fn terminate()
-> std::io::Result<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> {
    #[cfg(unix)]
    {
        let mut stream = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        Ok(Box::pin(async move {
            let _ = stream.recv().await;
        }))
    }
    #[cfg(windows)]
    {
        Ok(Box::pin(std::future::pending()))
    }
}

/// A file name as a tool may show it: valid UTF-8 as is (with `%` itself spelled
/// `%25`), and every byte of a broken sequence as `%XX`, so a name that is not UTF-8
/// is still listed, and spelled so that a tool path can name it again.
#[cfg(unix)]
pub fn printable_name(name: &OsStr) -> String {
    if let Some(text) = name.to_str() {
        return text.replace('%', "%25");
    }
    use std::os::unix::ffi::OsStrExt;
    let mut shown = String::new();
    let mut rest = name.as_bytes();
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                shown.push_str(&text.replace('%', "%25"));
                break;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                shown.push_str(&std::str::from_utf8(valid).unwrap_or("").replace('%', "%25"));
                let bad = error.error_len().unwrap_or(after.len());
                for byte in &after[..bad] {
                    shown.push_str(&format!("%{byte:02X}"));
                }
                rest = &after[bad..];
            }
        }
    }
    shown
}

/// A file name as a tool may show it: valid UTF-8 as is (with `%` itself spelled
/// `%25`). Windows names are UTF-16 and always render losslessly or near enough;
/// there is no byte-level fallback to spell.
#[cfg(not(unix))]
pub fn printable_name(name: &OsStr) -> String {
    name.to_string_lossy().replace('%', "%25")
}

/// The one name a tool path may resolve to below a directory: never empty, `.`,
/// `..`, a separator or a NUL, so a percent-decoded component can never escape the
/// directory it was meant to stay in. `openat` would refuse a slash itself, but only
/// after the literal lookup failed and with a confusing error; `.` and `..` it
/// happily follows.
#[cfg(any(unix, windows))]
pub(crate) fn checked_name(name: &std::ffi::OsStr) -> Result<&std::ffi::OsStr> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = name.as_bytes();
        if bytes.is_empty()
            || bytes == b"."
            || bytes == b".."
            || bytes.iter().any(|&b| b == b'/' || b == b'\0')
        {
            return Err("path must name an entry directly below the directory".into());
        }
    }
    #[cfg(windows)]
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.encode_wide().any(|unit| {
            unit == 0 || unit == u16::from(b'/') || unit == u16::from(b'\\') || unit < 0x20
        })
    {
        return Err("path must name an entry directly below the directory".into());
    }
    Ok(name)
}

/// Opens the entry `name` below `dir`: as spelled first, then with every `%XX`
/// turned back into its byte, and only when that decoded name is still exactly
/// one ordinary entry below `dir`. `.` is kept for [`Dir::reopen`], which names the
/// directory itself; anything else that is not one ordinary name is refused before
/// the kernel sees it.
#[cfg(unix)]
fn open_entry(
    dir: &File,
    name: &std::ffi::OsStr,
    flags: OFlags,
) -> Result<rustix::fd::OwnedFd> {
    if name != "." {
        checked_name(name)?;
    }
    match openat(dir, name, flags, Mode::empty()) {
        Err(Errno::NOENT) => openat(
            dir,
            checked_name(&resolve_name(name))?,
            flags,
            Mode::empty(),
        ),
        result => result,
    }
    .map_err(Into::into)
}

/// The name a tool path spells: that name with every `%XX` turned back into its
/// byte. Used only as a fallback after the literal name is missing, so a file really
/// named `a%20b` keeps opening as such.
#[cfg(unix)]
pub fn resolve_name(name: &OsStr) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    let Some(name) = name.to_str() else {
        return name.to_owned();
    };
    let mut bytes = Vec::with_capacity(name.len());
    let mut rest = name.as_bytes();
    while let Some(at) = rest.iter().position(|&b| b == b'%') {
        bytes.extend_from_slice(&rest[..at]);
        let hex = rest
            .get(at + 1..at + 3)
            .filter(|h| h.iter().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(byte) => {
                bytes.push(byte);
                rest = &rest[at + 3..];
            }
            None => {
                bytes.push(b'%');
                rest = &rest[at + 1..];
            }
        }
    }
    bytes.extend_from_slice(rest);
    OsString::from_vec(bytes)
}

/// A name a tool path spells with `%XX`: Windows names are UTF-16, so only `%25`
/// ever has to be undone.
#[cfg(windows)]
pub fn resolve_name(name: &OsStr) -> OsString {
    name.to_string_lossy().replace("%25", "%").into()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tokio::io::AsyncBufReadExt;

    /// Whether `pid` is gone, waiting up to two seconds for the system to reap it.
    fn gone(pid: Pid) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while rustix::process::test_kill_process(pid).is_ok() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        rustix::process::test_kill_process(pid).is_err()
    }

    #[test]
    fn shell_command_runs_through_the_shell() {
        let output = shell_command("echo hi").output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "hi\n");
    }

    /// A fresh directory below the system temp, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "lyon-platform-{}-{}",
                std::process::id(),
                serial()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// LNX-P2-4: the `%XX` fallback is only ever a name, never a path. A decoded
    /// separator, `..`, NUL, or an empty decode is refused before `openat` sees it,
    /// so nothing outside the directory is reachable through a spelled component.
    /// One directory lock is exclusive: a second holder waits for the first to release it
    /// and only then takes it. The order is established by a probe and a condvar handshake,
    /// never by sleeping — the contender proves the lock is still held before blocking.
    #[test]
    fn directory_lock_excludes_a_second_holder_until_release() {
        use std::sync::{Arc, Condvar, Mutex};
        #[derive(Default)]
        struct Probe {
            contended: Option<bool>,
            acquired: bool,
        }

        let scratch = Scratch::new();
        let workspace = scratch.0.join("locked");
        std::fs::create_dir(&workspace).unwrap();
        let held = Dir::open_absolute(&workspace).unwrap().lock().unwrap();
        assert!(
            Dir::open_absolute(&workspace).unwrap().try_lock().unwrap().is_none(),
            "a held lock is not handed to a second opener"
        );

        let state = Arc::new((Mutex::new(Probe::default()), Condvar::new()));
        let waiting = std::thread::spawn({
            let state = state.clone();
            let workspace = workspace.clone();
            move || {
                let dir = Dir::open_absolute(&workspace).unwrap();
                let contended = dir.try_lock().unwrap().is_none();
                let (probe, changed) = &*state;
                *probe.lock().unwrap() = Probe {
                    contended: Some(contended),
                    acquired: false,
                };
                changed.notify_all();
                let guard = dir.lock().unwrap();
                *probe.lock().unwrap() = Probe {
                    contended: Some(contended),
                    acquired: true,
                };
                changed.notify_all();
                drop(guard);
            }
        });

        let (probe, changed) = &*state;
        let (reached, reaching) = changed
            .wait_timeout_while(probe.lock().unwrap(), Duration::from_secs(10), |probe| {
                probe.contended.is_none()
            })
            .unwrap();
        assert!(!reaching.timed_out(), "the contender reached the lock");
        assert_eq!(
            reached.contended,
            Some(true),
            "the contender meets the lock while it is held"
        );
        assert!(!reached.acquired, "a held lock cannot be taken");
        drop(reached);

        drop(held);
        let (reacquired, reacquiring) = changed
            .wait_timeout_while(probe.lock().unwrap(), Duration::from_secs(10), |probe| {
                !probe.acquired
            })
            .unwrap();
        assert!(
            !reacquiring.timed_out(),
            "the contender takes the lock once it is released"
        );
        drop(reacquired);
        waiting.join().unwrap();
        assert!(
            Dir::open_absolute(&workspace)
                .unwrap()
                .try_lock()
                .unwrap()
                .is_some(),
            "the guard leaves with the thread"
        );
    }

    #[test]
    fn lnx_p2_4_decoded_component_cannot_escape_the_directory() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let scratch = Scratch::new();
        let outside = scratch.0.join("outside");
        let workspace = scratch.0.join("workspace");
        std::fs::create_dir_all(outside.join("secret")).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
        std::fs::write(outside.join("secret").join("file.txt"), "top secret").unwrap();
        std::fs::write(workspace.join("inside.txt"), "hello").unwrap();
        let dir = Dir::open_absolute(&workspace).unwrap();

        // The codec alone: every one of these decodes to something that is not
        // a single ordinary name.
        for spelled in ["..%2foutside%2fsecret.txt", "..", ".", "a%2fb", "a%00b", "%2e%2e", "%2fetc%2fpasswd"] {
            let decoded = resolve_name(OsStr::new(spelled));
            assert!(
                checked_name(&decoded).is_err(),
                "{spelled:?} decodes to {:?} and must be refused",
                decoded.as_bytes()
            );
        }
        assert!(checked_name(OsStr::new("a%2eb")).is_ok(), "a dot inside a name is still a name");
        assert!(checked_name(&resolve_name(OsStr::new("a%2eb"))).is_ok());
        assert!(checked_name(&resolve_name(OsStr::new("%2e%2efoo"))).is_ok(), "..foo is a name, not a parent");

        // Through the real opens: a slash in the decoded name used to reach the
        // sibling directory, and a literal `..` opened the directory holding the
        // workspace; now both are refused before `openat`, and never as "missing",
        // which would read as a clean empty result to a caller.
        for spelled in ["..%2foutside%2fsecret.txt", "..%2foutside%2fsecret%2ffile.txt", "..", ""] {
            let error = dir
                .open_file(spelled)
                .err()
                .unwrap_or_else(|| panic!("{spelled:?} opened something"));
            assert_eq!(refusal(error.as_ref()), None, "{spelled:?} is refused as a bad name, not a missing file");
            assert!(dir.child(spelled).is_err(), "{spelled:?} must not open as a directory");
            assert!(dir.open_plain(spelled).is_none(), "{spelled:?} must not open plainly");
        }
        // `.` still names the directory itself, which is how `reopen` works.
        assert!(dir.reopen().is_ok());
        assert!(dir.child(".").is_ok());
        // `.` still names the directory itself, which is how `reopen` works.
        assert!(dir.reopen().is_ok());
        // A NUL byte is refused too, where `openat` would have cut the name short.
        assert!(dir.open_file("inside.txt%00.txt").is_err());
        assert!(dir.open_plain("inside.txt%00.txt").is_none());
        let (mut file, _) = dir.open_file("inside.txt").unwrap().unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text).unwrap();
        assert_eq!(text, "hello");
        std::fs::write(workspace.join("a%2eb"), "literal").unwrap();
        assert!(dir.open_file("a%252eb").unwrap().is_some(), "the literal name a%2eb opens as itself");
    }

    fn no_parent_vars() -> ParentVars {
        ParentVars {
            home: None,
            user: None,
            lang: None,
            path: None,
            tmpdir: None,
        }
    }

    fn value<'a>(env: &'a [(&'static str, OsString)], name: &str) -> Option<&'a OsStr> {
        env.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_os_str())
    }

    /// Writes an executable file at `path`.
    fn executable(path: &Path) {
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        let mut mode = std::fs::metadata(path).unwrap().permissions();
        mode.set_mode(0o755);
        std::fs::set_permissions(path, mode).unwrap();
    }

    #[test]
    fn passwd_line_finds_the_user() {
        let raw = "root:x:0:0:root:/root:/bin/bash\n\
                   alice:x:1001:1001:Alice:/home/alice:/bin/sh\n\
                   nobody:x:65534:65534::/nonexistent:/bin/sh\n";
        assert_eq!(passwd_line(raw, 1001), Some(("alice", "/home/alice")));
        assert_eq!(passwd_line(raw, 0), Some(("root", "/root")));
        assert_eq!(passwd_line(raw, 7), None);
        assert_eq!(
            passwd_line("root:x:0:0:root::/bin/bash\n", 0),
            None,
            "a line without a home is no home"
        );
    }

    #[test]
    fn child_env_fills_home_user_and_lang_when_the_process_has_none() {
        let passwd = Some((OsString::from("alice"), PathBuf::from("/home/alice")));
        let env = unix_child_env(&no_parent_vars(), passwd.clone(), None);
        assert_eq!(value(&env, "HOME"), Some(OsStr::new("/home/alice")));
        assert_eq!(value(&env, "USER"), Some(OsStr::new("alice")));
        assert_eq!(value(&env, "LANG"), Some(OsStr::new("C.UTF-8")));
        let set = ParentVars {
            home: Some("/kept".into()),
            user: Some("bob".into()),
            lang: Some("zh_CN.UTF-8".into()),
            path: None,
            tmpdir: None,
        };
        let env = unix_child_env(&set, passwd, None);
        assert_eq!(value(&env, "HOME"), Some(OsStr::new("/kept")));
        assert_eq!(value(&env, "USER"), Some(OsStr::new("bob")));
        assert_eq!(value(&env, "LANG"), Some(OsStr::new("zh_CN.UTF-8")));
        let env = unix_child_env(&no_parent_vars(), None, None);
        assert_eq!(value(&env, "HOME"), None, "nothing to fill it from");
        assert_eq!(value(&env, "USER"), None);
    }

    #[test]
    fn child_path_keeps_its_entries_and_appends_existing_directories_once() {
        let scratch = Scratch::new();
        let home = scratch.0.join("home");
        for dir in [
            ".local/bin",
            ".cargo/bin",
            ".volta/bin",
            ".bun/bin",
            ".nvm/versions/node/v18.20.4/bin",
            ".nvm/versions/node/v20.11.1/bin",
            ".nvm/versions/node/v9.0.0/bin",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        let server = home.join(".vscode-server/cli/servers/Stable-6b955b7/server");
        std::fs::create_dir_all(&server).unwrap();
        executable(&server.join("node"));
        assert_eq!(newest_vscode_node_dir(&home), Some(server.clone()));
        let bin = home.join(".vscode-server-insiders/bin/0f48a73");
        std::fs::create_dir_all(&bin).unwrap();
        executable(&bin.join("node"));
        assert!(
            newest_vscode_node_dir(&home).is_none_or(|dir| dir == server || dir == bin)
        );
        let entries = |existing: Option<&str>, home: Option<&Path>| {
            std::env::split_paths(&extended_path(existing.map(OsStr::new), home))
                .map(|dir| {
                    dir.strip_prefix(&scratch.0)
                        .map(|dir| dir.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| dir.display().to_string())
                })
                .collect::<Vec<_>>()
        };
        let local = home.join(".local/bin");
        let got = entries(Some(&format!("/usr/bin:/bin:{}", local.display())), Some(&home));
        assert_eq!(&got[..3], ["/usr/bin", "/bin", "home/.local/bin"]);
        let position = |dir: &str| {
            got.iter()
                .position(|entry| entry == dir)
                .unwrap_or_else(|| panic!("{dir} missing from {got:?}"))
        };
        assert!(position("/usr/bin") < position("/bin"), "the order it had stays");
        assert!(position("home/.cargo/bin") < position("home/.volta/bin"));
        assert!(position("home/.volta/bin") < position("home/.bun/bin"));
        assert!(position("home/.bun/bin") < position("home/.nvm/versions/node/v20.11.1/bin"));
        assert!(
            !got.iter().any(|entry| entry.contains("v18.20.4") || entry.contains("v9.0.0")),
            "only the newest nvm version, by number: {got:?}"
        );
        // A `node` in any entry (the host may have one in `/usr/bin`) means the VS Code
        // server's is not added; otherwise it comes last.
        let host_node = got
            .iter()
            .filter(|entry| !entry.contains("vscode-server"))
            .any(|entry| has_node(&scratch.0.join(entry)));
        assert_eq!(
            got.iter().any(|entry| entry.contains("vscode-server")),
            !host_node,
            "{got:?}"
        );
        if !host_node {
            assert_eq!(got.last().unwrap(), "home/.vscode-server/cli/servers/Stable-6b955b7/server");
        }
        let mut sorted = got.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), got.len(), "no entry twice: {got:?}");
        executable(&home.join(".local/bin/node"));
        let got = entries(Some("/usr/bin:/bin"), Some(&home));
        assert!(
            !got.iter().any(|entry| entry.contains("vscode-server")),
            "a node already in PATH means the VS Code one is not added: {got:?}"
        );
        let got = entries(Some("/custom/bin"), None);
        assert_eq!(got[0], "/custom/bin");
        assert!(got.iter().all(|entry| !entry.starts_with("home/")));
        assert!(got.iter().any(|entry| entry == "/usr/bin"), "{got:?}");
    }

    #[test]
    fn child_tmp_falls_back_to_the_workspace_when_the_system_takes_no_file() {
        let scratch = Scratch::new();
        let file = scratch.0.join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        assert!(!takes_a_file(&file));
        assert!(takes_a_file(&scratch.0));
        match writable_tmp(Some(file.as_os_str())) {
            Some(tmp) => assert_eq!(tmp, Path::new("/tmp")),
            None => assert!(
                !takes_a_file(Path::new("/tmp")),
                "only when /tmp takes no file either"
            ),
        }
        let workspace = scratch.0.join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let fallback = session_tmp_dir(&workspace, "s1");
        let env = unix_child_env(&no_parent_vars(), None, Some(&fallback));
        assert_eq!(
            value(&env, "TMPDIR"),
            None,
            "a fallback that is not there is not handed out"
        );
        assert_eq!(create_session_tmp(&workspace, "s1").unwrap(), fallback);
        let env = unix_child_env(&no_parent_vars(), None, Some(&fallback));
        assert_eq!(value(&env, "TMPDIR"), Some(fallback.as_os_str()));
        cleanup_session_tmp(&workspace, "s1");
        assert!(!fallback.exists());
        assert!(workspace.exists(), "the workspace itself stays");
        cleanup_session_tmp(&workspace, "s1");
        let with_system_tmp = ParentVars {
            tmpdir: Some(PathBuf::from("/tmp")),
            ..no_parent_vars()
        };
        let env = unix_child_env(&with_system_tmp, None, Some(&fallback));
        assert_eq!(value(&env, "TMPDIR"), Some(OsStr::new("/tmp")));
    }

    #[test]
    fn session_directories_stay_below_the_workspace() {
        assert_eq!(
            session_tmp_dir(Path::new("/w"), "ab-12_x"),
            PathBuf::from("/w/.lyon-tmp/ab-12_x")
        );
        let odd = session_tmp_dir(Path::new("/w"), "../../etc");
        assert_eq!(odd, PathBuf::from("/w/.lyon-tmp/etc"));
        assert!(session_id("").starts_with('p'));
        assert!(session_id(&"x".repeat(100)).len() <= 32);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn session_tmp_reaps_only_proven_expired_empty_orphans() {
        use std::os::unix::fs::DirBuilderExt;
        use std::{
            fs,
            os::unix::{fs::symlink, process::ExitStatusExt},
            time::SystemTime,
        };
        const CHILD: &str = "LYON_TEST_SESSION_TMP_CHILD";
        let setup = |base: &Path, days: u64| {
            let now = SystemTime::now() + Duration::from_secs(days * 86400);
            session_tmp::FIXTURE.set(Some((base.join("config"), now)));
            base.join("ws")
        };
        if let Some(base) = std::env::var_os(CHILD) {
            let ws = setup(Path::new(&base), 0);
            for id in ["expired", "swapped", "link", "busy", "copied", "lost"] {
                create_session_tmp(&ws, id).unwrap();
            }
            kill_process(rustix::process::getpid(), Signal::KILL).unwrap();
            unreachable!();
        }
        // TMPDIR may itself be inside a group-writable workspace.
        let base = std::env::temp_dir().join(temporary_name());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&base)
            .unwrap();
        let scratch = Scratch(base);
        let ws = setup(&scratch.0, 6);
        fs::create_dir(&ws).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "platform::tests::session_tmp_reaps_only_proven_expired_empty_orphans",
            ])
            .env(CHILD, &scratch.0)
            .status()
            .unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        let records = fs::read_dir(scratch.0.join("config/session-tmp-v1"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let record = |id: &str| {
            fs::read_dir(&records)
                .unwrap()
                .flatten()
                .find(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(&format!("{id}."))
                })
                .map(|e| e.path())
        };
        let path = |id: &str| session_tmp_dir(&ws, id);
        create_session_tmp(&ws, "live").unwrap();
        assert!(path("expired").exists(), "less than seven days");
        assert!(record("live").is_some());
        fs::rename(path("swapped"), path("saved")).unwrap();
        fs::create_dir(path("swapped")).unwrap();
        fs::set_permissions(path("swapped"), Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir(path("link")).unwrap();
        symlink(path("saved"), path("link")).unwrap();
        fs::write(path("busy").join("user"), "keep").unwrap();
        let copied = record("copied").unwrap();
        fs::rename(&copied, scratch.0.join("original")).unwrap();
        fs::copy(scratch.0.join("original"), &copied).unwrap();
        fs::remove_file(record("lost").unwrap()).unwrap();
        fs::create_dir(path("user")).unwrap();
        fs::write(path("user").join(".lyon-owner"), "fake").unwrap();
        setup(&scratch.0, 8);
        assert!(create_session_tmp(&ws, "user").is_err());
        assert!(!path("expired").exists() && record("expired").is_none());
        for id in ["saved", "swapped", "live", "copied", "lost"] {
            assert!(path(id).is_dir(), "{id}");
        }
        assert!(path("link").is_symlink());
        assert!(path("busy").join("user").is_file());
        assert!(path("user").join(".lyon-owner").is_file());
        let nested = path("live").join("nested");
        fs::create_dir(&nested).unwrap();
        symlink(path("user"), nested.join("link")).unwrap();
        cleanup_session_tmp(&ws, "live");
        assert!(!path("live").exists() && record("live").is_none());
        assert!(path("user").join(".lyon-owner").is_file());
        session_tmp::FIXTURE.set(None);
    }

    #[test]
    fn a_pipeline_fails_when_a_step_fails_and_new_files_are_0644() {
        let scratch = Scratch::new();
        let run = |command: &str| {
            let mut command = shell_command(command);
            command
                .current_dir(&scratch.0)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            // SAFETY: `umask` only touches this process's file creation mask, restored
            // right after the fork so the child inherits `077` and nothing else does.
            let before = unsafe { libc::umask(0o077) };
            let child = command.spawn().unwrap();
            unsafe { libc::umask(before) };
            child.wait_with_output().unwrap()
        };
        let mode = |name: &str| {
            std::fs::metadata(scratch.0.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        let output = run("false | cat");
        if shell_is_bash() {
            assert_eq!(
                output.status.code(),
                Some(1),
                "pipefail: the failing step fails the pipeline"
            );
            let output = run("false | cat; echo ${PIPESTATUS[0]}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n");
        } else {
            assert_eq!(output.status.code(), Some(0), "/bin/sh keeps the last status");
        }
        let output = run("printf x > plain; mkdir made; umask");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "0022\n");
        assert_eq!(mode("plain"), 0o644, "new files are 0644 under a 077 parent");
        assert_eq!(mode("made"), 0o755, "new directories are 0755");
    }

    #[test]
    fn retry_transient_policy_retries_only_scanner_holds() {
        let mut sleeps = Vec::new();
        let mut attempts = 0;
        retry_transient_with_policy(
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(std::io::Error::from_raw_os_error(32))
                } else {
                    Ok(7)
                }
            },
            |delay| sleeps.push(delay),
            windows_transient_io,
        )
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(sleeps, [Duration::from_millis(100), Duration::from_millis(200)]);

        for code in [5, 32, 33] {
            let mut attempts = 0;
            let error = retry_transient_with_policy::<(), _, _, _>(
                || {
                    attempts += 1;
                    Err(std::io::Error::from_raw_os_error(code))
                },
                |_| {},
                windows_transient_io,
            )
            .unwrap_err();
            assert_eq!(attempts, 6, "initial try plus five bounded retries");
            assert_eq!(error.raw_os_error(), Some(code));
        }
        for code in [80, 183, 2] {
            let mut attempts = 0;
            let error = retry_transient_with_policy::<(), _, _, _>(
                || {
                    attempts += 1;
                    Err(std::io::Error::from_raw_os_error(code))
                },
                |_| panic!("non-transient error must not sleep"),
                windows_transient_io,
            )
            .unwrap_err();
            assert_eq!(attempts, 1);
            assert!(!windows_transient_io(&error));
        }
        #[cfg(unix)]
        for code in [5, 32, 33] {
            assert!(!transient_io(&std::io::Error::from_raw_os_error(code)));
            let mut attempts = 0;
            retry_transient_with::<(), _, _>(
                || {
                    attempts += 1;
                    Err(std::io::Error::from_raw_os_error(code))
                },
                |_| panic!("Unix raw codes are not Windows scanner holds"),
            )
            .unwrap_err();
            assert_eq!(attempts, 1);
        }
        // A genuine permission denial keeps the installer's bounded retry on Unix; only the
        // Windows scanner table stays out of it.
        #[cfg(unix)]
        {
            let error = std::io::Error::from_raw_os_error(13);
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(transient_io(&error), "unix access denied stays transient");
            let mut attempts = 0;
            let error = retry_transient_with_policy::<(), _, _, _>(
                || {
                    attempts += 1;
                    Err(std::io::Error::from_raw_os_error(13))
                },
                |_| {},
                transient_io,
            )
            .unwrap_err();
            assert_eq!(attempts, 6, "initial try plus five bounded retries");
            assert_eq!(error.raw_os_error(), Some(13));
        }
    }

    #[test]
    fn destination_collision_is_not_transient() {
        for code in [80, 183] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(already_exists(&error));
            assert!(!transient_io(&error));
        }
        assert!(already_exists(&std::io::Error::from(
            std::io::ErrorKind::AlreadyExists
        )));
        for code in [5, 32, 33] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(!already_exists(&error));
            assert!(windows_transient_io(&error));
        }
    }

    #[test]
    fn lock_key_prefers_identity_and_falls_back_case_insensitively() {
        assert_eq!(
            lock_hash(Some((9, 42)), std::path::Path::new("C:/A")),
            (9, 42)
        );
        let upper = std::path::PathBuf::from("/nonexistent/Lyon-Case-Test/Sub");
        let lower = std::path::PathBuf::from("/nonexistent/lyon-case-test/sub");
        assert_eq!(lock_hash(None, &upper), lock_hash(None, &lower));
        assert_eq!(lock_hash(None, &upper), lock_hash(None, &upper));
        assert_ne!(
            lock_hash(None, &upper),
            lock_hash(None, std::path::Path::new("/nonexistent/other"))
        );
        let volume_only = (9, 0);
        let second_path = std::path::Path::new("/nonexistent/second");
        assert_ne!(
            lock_hash(Some(volume_only), &upper),
            lock_hash(Some(volume_only), second_path),
            "distinct directories sharing a volume with zero indices must not merge"
        );
        assert_eq!(
            lock_hash(Some((0, 42)), &upper),
            lock_hash(None, &upper),
            "zero volume falls back to the path hash"
        );
        assert_eq!(lock_hash(Some((9, 42)), &upper), (9, 42));
        assert_eq!(
            identity_query(Ok(volume_only)).unwrap(),
            None,
            "zero index is unusable"
        );
        assert_eq!(identity_query(Ok((9, 42))).unwrap(), Some((9, 42)));
        assert!(identity_query(Err(std::io::Error::from_raw_os_error(1))).is_ok());
        assert_eq!(
            identity_query(Err(std::io::Error::from_raw_os_error(5)))
                .unwrap_err()
                .raw_os_error(),
            Some(5),
            "genuine I/O errors are not hidden by the fallback"
        );
    }

    #[test]
    fn hook_cmd_line_preserves_the_whole_command_as_one_raw_argument() {
        let command = "\"C:\\Program Files\\工具\\hook.exe\" --flag \"a b\" | findstr 中文 > out.txt & echo ^& 100% \\path";
        assert_eq!(
            hook_cmd_line(command),
            format!("/D /S /C \"{command}\"")
        );
        let multiline = "echo first\r\necho second\necho \"quoted\"";
        assert_eq!(
            hook_cmd_line(multiline),
            format!("/D /S /C \"{multiline}\"")
        );
        assert_eq!(hook_cmd_line("echo (x) & echo )"), "/D /S /C \"echo (x) & echo )\"");
    }

    #[test]
    fn cmd_line_keeps_quotes_and_selects_the_utf8_code_page() {
        assert_eq!(
            cmd_line("curl -A \"Mozilla/5.0 (Windows NT 10.0)\" https://example.invalid"),
            "/D /S /C \"chcp 65001 >nul & curl -A \"Mozilla/5.0 (Windows NT 10.0)\" https://example.invalid\""
        );
        assert_eq!(
            cmd_line("dir 中文"),
            "/D /S /C \"chcp 65001 >nul & dir 中文\""
        );
    }

    #[test]
    fn cmd_line_preserves_quoted_paths_and_empty_arguments_verbatim() {
        let expected = |command: &str| format!("/D /S /C \"chcp 65001 >nul & {command}\"");
        for command in [
            r#""C:\Program Files\Lyon\lyon.exe" --version"#,
            r#"helper.exe "" "two words" """#,
            r#""C:\Program Files\Lyon\" --out "D:\Output Folder\""#,
            r#"helper.exe --label "two words" --path "C:\Path With Space\file.txt" --empty "" "raw \"quoted\" pair""#,
        ] {
            assert_eq!(cmd_line(command), expected(command), "{command}");
        }
    }

    #[test]
    fn cmd_line_runs_each_line_and_drops_control_characters() {
        assert_eq!(
            cmd_line("cd \\tmp\r\n\r\ndir /b\n"),
            "/D /S /C \"chcp 65001 >nul & cd \\tmp & dir /b\""
        );
        assert_eq!(
            cmd_line("echo a\0b\x07\tc\x7f"),
            "/D /S /C \"chcp 65001 >nul & echo ab\tc\""
        );
        assert_eq!(cmd_line(" \n\t\n"), "/D /S /C \"chcp 65001 >nul\"");
    }

    /// Under the former `(...)` wrapper cmd.exe answered `) was unexpected at this time.`
    /// to both lines, while plain `cmd /c` ran them; the closing parenthesis below must
    /// stay a plain character of the command.
    #[test]
    fn cmd_line_does_not_wrap_the_command_in_a_block() {
        assert_eq!(
            cmd_line("echo done)"),
            "/D /S /C \"chcp 65001 >nul & echo done)\""
        );
        assert_eq!(
            cmd_line("python -c \"print(\\\")\\\")\""),
            "/D /S /C \"chcp 65001 >nul & python -c \"print(\\\")\\\")\"\""
        );
        assert_eq!(
            cmd_line("echo Files copied (3 of 10)\r\necho done)"),
            "/D /S /C \"chcp 65001 >nul & echo Files copied (3 of 10) & echo done)\""
        );
    }

    /// Once the lines are joined, `rem note & echo after` is all one comment, so a
    /// comment line would hide every line after it; labels such as `:: note` swallow the
    /// line the same way.
    #[test]
    fn cmd_line_drops_comment_lines_and_keeps_look_alikes() {
        assert_eq!(
            cmd_line("rem check\r\n:: note\r\n@REM note\r\n:label\r\necho after\r\n"),
            "/D /S /C \"chcp 65001 >nul & echo after\""
        );
        assert_eq!(
            cmd_line("echo before\nrem tail\n"),
            "/D /S /C \"chcp 65001 >nul & echo before\""
        );
        assert_eq!(
            cmd_line("rem only\n:: note"),
            "/D /S /C \"chcp 65001 >nul\""
        );
        assert_eq!(
            cmd_line(
                "@ echo on\nfor %f in (a) do rem %f\necho \"rem not a comment\"\nremarkable\nremote.exe\n"
            ),
            "/D /S /C \"chcp 65001 >nul & @ echo on & for %f in (a) do rem %f & echo \"rem not a comment\" & remarkable & remote.exe\""
        );
    }

    #[test]
    fn interactive_shell_names_a_program() {
        let shell = interactive_shell();
        assert!(
            shell.file_name().is_some_and(|name| !name.is_empty()),
            "{}",
            shell.display()
        );
    }

    #[test]
    fn kill_ends_a_stuck_program() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = Pid::from_raw(child.id() as i32).unwrap();
        kill(child.id());
        let status = child.wait().unwrap();
        assert_eq!(status.code(), None, "killed, not run to its end");
        assert!(gone(pid));
    }

    #[tokio::test]
    async fn a_group_ends_the_whole_tree() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args(["-c", "sleep 30 & echo $!; wait"])
            .stdout(std::process::Stdio::piped());
        own_group(&mut command);
        command.kill_on_drop(true);
        let mut child = command.spawn().unwrap();
        let mut line = String::new();
        tokio::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .await
            .unwrap();
        let started = Pid::from_raw(line.trim().parse().unwrap()).unwrap();
        Group::of(&child).unwrap().kill();
        let status = child.wait().await.unwrap();
        assert_eq!(status.code(), None, "the shell was killed");
        assert!(gone(started), "the program the shell started survived");
    }

    #[test]
    fn cloud_reparse_classifier_accepts_only_documented_cloud_tags() {
        assert!(cloud_reparse_allowed(0x80, None));
        assert!(cloud_reparse_allowed(0, None));
        for variant in 0..16u32 {
            let tag = IO_REPARSE_TAG_CLOUD | (variant << 12);
            assert!(
                cloud_reparse_allowed(FILE_ATTRIBUTE_REPARSE_POINT | 0x80, Some(Ok(tag))),
                "{tag:#x}"
            );
        }
        let reparse = FILE_ATTRIBUTE_REPARSE_POINT | 0x80;
        assert!(!cloud_reparse_allowed(reparse, Some(Ok(0xA000_000C))), "symlink");
        assert!(!cloud_reparse_allowed(reparse, Some(Ok(0xA000_0003))), "junction");
        assert!(!cloud_reparse_allowed(reparse, Some(Ok(0x8000_0000))), "unknown");
        assert!(!cloud_reparse_allowed(reparse, Some(Ok(0x9000_011A))), "extra bits");
        assert!(!cloud_reparse_allowed(reparse, Some(Ok(0x9000_001B))), "other low bits");
        assert!(!cloud_reparse_allowed(reparse, None));
        assert!(!cloud_reparse_allowed(
            reparse,
            Some(Err(std::io::Error::other("tag query failed")))
        ));
        assert!(expected_directory(true, true));
        assert!(!expected_directory(true, false));
        assert!(expected_directory(false, false));
        assert!(expected_directory(false, true));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;

    /// A fresh directory below the system temp, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "lyon-platform-{}-{}",
                std::process::id(),
                serial()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn windows_paths_keep_native_sharing_and_long_unicode_names() {
        let scratch = Scratch::new();
        let shared = scratch.0.join("shared.txt");
        std::fs::write(&shared, "one").unwrap();
        let mut compatible = std::fs::OpenOptions::new()
            .write(true)
            .open(&shared)
            .unwrap();
        compatible.write_all(b"!").unwrap();
        compatible.flush().unwrap();
        let opened = open_checked(&shared, false).unwrap();
        assert!(opened.metadata().unwrap().is_file());
        drop(opened);
        drop(compatible);

        let exclusive = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&shared)
            .unwrap();
        assert!(open_checked(&shared, false).is_err());
        drop(exclusive);

        let mut deep = scratch.0.clone();
        deep.push("语音-测试");
        for i in 0..8 {
            deep.push(format!("segment-{i}-0123456789abcdef"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        let file = deep.join("数据.txt");
        assert!(file.display().to_string().encode_utf16().count() > 260);
        std::fs::write(&file, "ok").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ok");
        let prefixed = PathBuf::from(format!(r"\\?\{}", file.display()));
        assert_eq!(std::fs::read_to_string(&prefixed).unwrap(), "ok");
        let opened = open_checked(&file, false).unwrap();
        assert!(opened.metadata().unwrap().is_file());
        let opened = open_checked(&prefixed, false).unwrap();
        assert!(opened.metadata().unwrap().is_file());
        let opened = open_checked(&deep, true).unwrap();
        assert!(opened.metadata().unwrap().is_dir());
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;

    #[test]
    fn verbatim_prefixes_are_not_shown() {
        assert_eq!(plain(r"\\?\UNC\server\share\dir"), r"\\server\share\dir");
        assert_eq!(plain(r"\\?\C:\Users\x"), r"C:\Users\x");
        assert_eq!(plain("/home/me"), "/home/me");
        assert_eq!(plain(r"\\?\"), r"\\?\", "a prefix alone stays");
        assert_eq!(plain(""), "");
        assert_eq!(plain(r"\\server\share\dir"), r"\\server\share\dir");
    }

    #[test]
    fn paths_display_the_same_way_on_every_platform() {
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\server\share\dir")),
            r"\\server\share\dir"
        );
        assert_eq!(display_path(Path::new(r"\\?\C:\Users\x")), r"C:\Users\x");
        assert_eq!(display_path(Path::new("/home/me")), "/home/me");
        assert_eq!(display_path(Path::new("")), "");
    }

    #[test]
    fn windows_proxy_server_parses_plain_and_protocol_forms() {
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7891").as_deref(),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(
            parse_windows_proxy_server("socks=127.0.0.1:1080").as_deref(),
            Some("socks5h://127.0.0.1:1080")
        );
        assert_eq!(parse_windows_proxy_server(""), None);
        assert_eq!(
            parse_macos_scutil_proxy(
                "<dictionary> {\n  HTTPSEnable : 1\n  HTTPSProxy : 127.0.0.1\n  HTTPSPort : 7890\n}\n"
            )
            .as_deref(),
            Some("http://127.0.0.1:7890")
        );
    }

    #[cfg(unix)]
    #[test]
    fn home_anchor_allows_system_prefix_link_but_no_descendant_links() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let base = std::env::temp_dir().join(format!("lyon-anchor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let data = base.join("data/home");
        let linked = base.join("home-link");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&base).unwrap();
        // Host umask may be 0002 (group-writable); pin fixture dirs to 0700.
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(base.join("data"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        symlink(base.join("data/home"), &linked).unwrap();
        let target = linked.join(".config/lyon-rust/settings.json");
        let (anchor, parts) = trusted_anchor_with_candidates(&target, vec![linked.clone()]).unwrap();
        assert_eq!(parts, vec![".config", "lyon-rust", "settings.json"]);
        // Missing suffix is created below the pinned anchor.
        let dir = descend(anchor, &parts[..2], true).unwrap();
        assert!(dir.file.metadata().unwrap().is_dir());
        // A descendant symlink is still refused.
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let cfg = linked.join(".config/lyon-rust");
        std::fs::remove_dir_all(&cfg).unwrap();
        symlink(&outside, &cfg).unwrap();
        let (anchor2, parts2) = trusted_anchor_with_candidates(&target, vec![linked.clone()]).unwrap();
        assert!(descend(anchor2, &parts2[..2], false).is_err());
        // Writable anchor target is rejected.
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(trusted_anchor_with_candidates(&target, vec![linked.clone()]).is_err());
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Symlink loop and missing anchor are not trusted.
        let loop_root = base.join("loop");
        symlink(&loop_root, &loop_root).unwrap();
        assert!(trusted_anchor_with_candidates(&loop_root.join("x"), vec![loop_root.clone()]).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn windows_proxy_policy_routes_bypasses_and_rejects_malformed() {
        let policy = windows_proxy_policy(
            true,
            Some("http=127.0.0.1:7890;https=127.0.0.1:7891;socks=127.0.0.1:1080"),
            Some(
                "<local>;*.internal;EXAMPLE.com;example.org:8080;[2001:db8::1];10.0.0.5;.corp.example;bad:port",
            ),
        )
        .unwrap();
        assert_eq!(
            policy.proxy_for("http", "example.net", Some(80)),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            policy.proxy_for("https", "example.net", Some(443)),
            Some("http://127.0.0.1:7891")
        );
        assert_eq!(policy.proxy_for("http", "example.net", None), Some("http://127.0.0.1:7890"));
        assert_eq!(policy.proxy_for("http", "api.internal", Some(80)), None);
        assert_eq!(policy.proxy_for("https", "SUB.EXAMPLE.COM", Some(443)), None);
        assert_eq!(policy.proxy_for("http", "example.org", Some(8080)), None);
        assert_eq!(
            policy.proxy_for("http", "example.org", Some(80)),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(policy.proxy_for("https", "[2001:db8::1]", Some(443)), None);
        assert_eq!(policy.proxy_for("https", "10.0.0.5", Some(443)), None);
        assert_eq!(policy.proxy_for("https", "db.corp.example", Some(443)), None);
        assert_eq!(policy.proxy_for("http", "intranet", Some(80)), None);
        assert_eq!(policy.proxy_for("http", "localhost", Some(80)), None);
        assert_eq!(policy.proxy_for("http", "127.0.0.1", Some(80)), None);

        let socks = windows_proxy_policy(true, Some("socks=127.0.0.1:1080"), None).unwrap();
        assert_eq!(
            socks.proxy_for("http", "example.net", Some(80)),
            Some("socks5h://127.0.0.1:1080")
        );
        assert_eq!(
            socks.proxy_for("https", "example.net", Some(443)),
            Some("socks5h://127.0.0.1:1080")
        );
        let plain = windows_proxy_policy(true, Some("127.0.0.1:7890"), None).unwrap();
        assert_eq!(
            plain.proxy_for("https", "example.net", Some(443)),
            Some("http://127.0.0.1:7890")
        );
        let http_only =
            windows_proxy_policy(true, Some("http=127.0.0.1:7890"), None).unwrap();
        assert_eq!(http_only.proxy_for("https", "example.net", Some(443)), None);
        assert_eq!(
            http_only.proxy_for("http", "example.net", Some(80)),
            Some("http://127.0.0.1:7890")
        );

        let bypassed = http_only.with_bypass("internal.example, 10.1.2.3;[2001:db8::2]");
        assert_eq!(bypassed.proxy_for("http", "internal.example", Some(80)), None);
        assert_eq!(bypassed.proxy_for("http", "10.1.2.3", Some(80)), None);
        assert_eq!(bypassed.proxy_for("http", "[2001:db8::2]", Some(80)), None);
        assert_eq!(
            bypassed.proxy_for("http", "public.example", Some(80)),
            Some("http://127.0.0.1:7890")
        );

        for malformed in [
            "",
            " ",
            "http=",
            "http= bad value",
            "socks5h://",
            "http=127.0.0.1:99999",
            "ftp=127.0.0.1:21",
        ] {
            assert!(
                windows_proxy_policy(true, Some(malformed), None).is_none(),
                "{malformed:?}"
            );
        }
        assert!(windows_proxy_policy(false, Some("127.0.0.1:7890"), None).is_none());
        assert!(windows_proxy_policy(true, None, None).is_none());
        assert!(
            windows_proxy_policy(true, Some("127.0.0.1:7890"), Some("bad\0override")).is_none()
        );
        assert!(proxy_env_set(|name| name == "HTTPS_PROXY"));
        assert!(proxy_env_set(|name| name == "all_proxy"));
        assert!(!proxy_env_set(|name| name == "NO_PROXY"));
    }

    async fn read_http_head(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        let mut byte = [0u8; 1];
        while !bytes.ends_with(b"\r\n\r\n") {
            let read = stream.read(&mut byte).await.unwrap();
            if read == 0 {
                break;
            }
            bytes.push(byte[0]);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn test_policy(http: Option<&str>, https: Option<&str>, socks: Option<&str>) -> ProxyPolicy {
        ProxyPolicy {
            http: http.map(str::to_owned),
            https: https.map(str::to_owned),
            socks: socks.map(str::to_owned),
            bypass: Vec::new(),
        }
    }

    #[tokio::test]
    async fn http_proxy_fixture_handles_redirects() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_http_head(&mut stream).await;
                let response = if request.starts_with("GET http://example.invalid/start ") {
                    "HTTP/1.1 302 Found\r\nLocation: http://example.invalid/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone"
                };
                tx.send(request).unwrap();
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let policy = test_policy(Some(&format!("http://{addr}")), None, None);
        let client = reqwest::Client::builder()
            .proxy(policy.into_reqwest_proxy())
            .build()
            .unwrap();
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.get("http://example.invalid/start").send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.text().await.unwrap(), "done");
        let first = rx.recv().await.unwrap();
        let second = rx.recv().await.unwrap();
        assert!(
            first.starts_with("GET http://example.invalid/start HTTP/1.1"),
            "{first}"
        );
        assert!(
            second.starts_with("GET http://example.invalid/final HTTP/1.1"),
            "{second}"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn bypassed_destination_connects_directly_without_proxy_hit() {
        use tokio::io::AsyncWriteExt;
        let direct = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct.local_addr().unwrap();
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = direct.accept().await.unwrap();
            let request = read_http_head(&mut stream).await;
            assert!(request.starts_with("GET / HTTP/1.1"), "{request}");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndirect")
                .await
                .unwrap();
        });
        let policy = test_policy(Some(&format!("http://{proxy_addr}")), None, None)
            .with_bypass("example.invalid");
        let client = reqwest::Client::builder()
            .resolve("example.invalid", direct_addr)
            .proxy(policy.into_reqwest_proxy())
            .build()
            .unwrap();
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.get("http://example.invalid/").send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.text().await.unwrap(), "direct");
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(250),
                proxy.accept()
            )
            .await
            .is_err(),
            "a bypassed destination must not reach the proxy"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn https_proxy_fixture_receives_connect_without_credentials() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_head(&mut stream).await;
            tx.send(request).unwrap();
            stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        let policy = test_policy(None, Some(&format!("http://{addr}")), None);
        let client = reqwest::Client::builder()
            .proxy(policy.into_reqwest_proxy())
            .build()
            .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client
                .get("https://example.invalid/private")
                .bearer_auth("top-secret-token")
                .send(),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        let request = tokio::time::timeout(std::time::Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            request.starts_with("CONNECT example.invalid:443 HTTP/1.1"),
            "{request}"
        );
        assert!(!request.to_ascii_lowercase().contains("authorization"), "{request}");
        assert!(!request.contains("top-secret-token"), "{request}");
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn socks_proxy_fixture_resolves_destination_and_carries_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut greeting = [0u8; 2];
            stream.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting[0], 5);
            let mut methods = vec![0u8; usize::from(greeting[1])];
            stream.read_exact(&mut methods).await.unwrap();
            stream.write_all(&[5, 0]).await.unwrap();
            let mut head = [0u8; 4];
            stream.read_exact(&mut head).await.unwrap();
            assert_eq!(&head[..3], &[5, 1, 0]);
            let host = match head[3] {
                3 => {
                    let mut len = [0u8; 1];
                    stream.read_exact(&mut len).await.unwrap();
                    let mut host = vec![0u8; usize::from(len[0])];
                    stream.read_exact(&mut host).await.unwrap();
                    String::from_utf8(host).unwrap()
                }
                1 => {
                    let mut host = [0u8; 4];
                    stream.read_exact(&mut host).await.unwrap();
                    std::net::Ipv4Addr::from(host).to_string()
                }
                other => panic!("unexpected SOCKS address type {other}"),
            };
            let mut port = [0u8; 2];
            stream.read_exact(&mut port).await.unwrap();
            let port = u16::from_be_bytes(port);
            stream
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80])
                .await
                .unwrap();
            let request = read_http_head(&mut stream).await;
            assert!(request.starts_with("GET /path HTTP/1.1"), "{request}");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
            tx.send((host, port)).unwrap();
        });
        let policy = test_policy(None, None, Some(&format!("socks5h://{addr}")));
        let client = reqwest::Client::builder()
            .proxy(policy.into_reqwest_proxy())
            .build()
            .unwrap();
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.get("http://example.invalid/path").send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        let (host, port) = tokio::time::timeout(std::time::Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(host, "example.invalid");
        assert_eq!(port, 80);
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn desktop_http_only_policy_carries_https_and_windows_stays_protocol_specific() {
        let raw = "HTTPEnable : 1\nHTTPProxy : 127.0.0.1\nHTTPPort : 7890\nHTTPSEnable : 0\n";
        let mac = parse_macos_scutil_proxy_policy(raw).unwrap();
        assert_eq!(mac.http.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(mac.https.as_deref(), Some("http://127.0.0.1:7890"));

        let win = windows_proxy_policy(true, Some("http=127.0.0.1:7890"), None).unwrap();
        assert_eq!(win.http.as_deref(), Some("http://127.0.0.1:7890"));
        assert!(win.https.is_none());
        assert!(win.proxy_for("https", "example.invalid", None).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gnome_http_only_fallback_routes_https() {
        let policy = gnome_proxy_policy(
            Some("manual"),
            Some("http://127.0.0.1:7890".into()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(policy.https.as_deref(), Some("http://127.0.0.1:7890"));
        assert!(gnome_proxy_policy(Some("none"), Some("http://127.0.0.1:7890".into()), None, None).is_none());
    }

    #[test]
    fn bypass_compares_ip_literals_and_cidr_numerically() {
        let literal = windows_proxy_policy(true, Some("127.0.0.1:7890"), Some("2001:db8::1")).unwrap();
        assert!(literal.proxy_for("https", "2001:0db8:0:0:0:0:0:1", None).is_none());
        assert!(literal.proxy_for("https", "2001:db8::2", None).is_some());

        let cidr = windows_proxy_policy(
            true,
            Some("127.0.0.1:7890"),
            Some("10.0.0.0/8,2001:db8::/32"),
        )
        .unwrap();
        assert!(cidr.proxy_for("https", "10.2.3.4", None).is_none());
        assert!(cidr.proxy_for("https", "11.2.3.4", None).is_some());
        assert!(cidr.proxy_for("https", "2001:0db8:ffff::1", None).is_none());
        assert!(cidr.proxy_for("https", "2001:db9::1", None).is_some());
    }

    #[test]
    fn bypass_preserves_address_family_for_ipv4_mapped_cidr() {
        let mapped = windows_proxy_policy(
            true,
            Some("127.0.0.1:7890"),
            Some("::ffff:192.0.2.0/120"),
        )
        .unwrap();
        assert!(mapped.proxy_for("https", "::ffff:192.0.2.1", None).is_none());
        assert!(mapped.proxy_for("https", "::ffff:c000:201", None).is_none());
        assert!(mapped.proxy_for("https", "::ffff:192.0.3.1", None).is_some());
        assert!(mapped.proxy_for("https", "192.0.2.1", None).is_some());

        let v4 = windows_proxy_policy(true, Some("127.0.0.1:7890"), Some("192.0.2.0/24")).unwrap();
        assert!(v4.proxy_for("https", "192.0.2.1", None).is_none());
        assert!(v4.proxy_for("https", "::ffff:192.0.2.1", None).is_some());

        let literal = windows_proxy_policy(true, Some("127.0.0.1:7890"), Some("::ffff:192.0.2.1")).unwrap();
        assert!(literal.proxy_for("https", "192.0.2.1", None).is_none());
    }

    #[tokio::test]
    async fn desktop_http_only_https_request_selects_proxy_connect() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_head(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            tx.send(request).unwrap();
        });
        let raw = format!("HTTPEnable : 1\nHTTPProxy : 127.0.0.1\nHTTPPort : {}\n", addr.port());
        let policy = parse_macos_scutil_proxy_policy(&raw).unwrap();
        let client = reqwest::Client::builder()
            .proxy(policy.into_reqwest_proxy())
            .build()
            .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.get("https://example.invalid/update").send(),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        let request = tokio::time::timeout(std::time::Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
        assert!(request.starts_with("CONNECT example.invalid:443 HTTP/1.1"), "{request}");
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn gnome_http_only_https_request_selects_proxy_connect() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_head(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            tx.send(request).unwrap();
        });
        let policy = gnome_proxy_policy(
            Some("manual"),
            Some(format!("http://127.0.0.1:{}", addr.port())),
            None,
            None,
        )
        .unwrap();
        let client = reqwest::Client::builder()
            .proxy(policy.into_reqwest_proxy())
            .build()
            .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.get("https://example.invalid/update").send(),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        let request = tokio::time::timeout(std::time::Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
        assert!(request.starts_with("CONNECT example.invalid:443 HTTP/1.1"), "{request}");
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    async fn spawn_http_fixture(
        response: &'static str,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let hits_task = hits.clone();
        let logs_task = logs.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                hits_task.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let head = read_http_head(&mut stream).await;
                logs_task.lock().unwrap().push(head);
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), hits, logs, task)
    }

    async fn run_proxy_child(
        mode: &str,
        proxy: Option<&str>,
        origin: Option<&str>,
        extra: &[(&str, &str)],
    ) {
        run_proxy_child_with(mode, proxy, None, origin, extra).await;
    }

    async fn run_os_proxy_child(
        mode: &str,
        os_policy: &str,
        origin: Option<&str>,
        extra: &[(&str, &str)],
    ) {
        run_proxy_child_with(mode, None, Some(os_policy), origin, extra).await;
    }

    async fn run_proxy_child_with(
        mode: &str,
        proxy: Option<&str>,
        os_policy: Option<&str>,
        origin: Option<&str>,
        extra: &[(&str, &str)],
    ) {
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg("platform::display_tests::proxy_production_child")
            .arg("--nocapture");
        for key in [
            "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
            "http_proxy", "https_proxy", "all_proxy", "no_proxy",
            "AWS_BEARER_TOKEN_BEDROCK", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN", "AWS_REGION", "AWS_DEFAULT_REGION", "LYON_AWS_REGION",
            "LYON_MCP_TOKEN", "LYON_TEST_OS_PROXY_POLICY",
        ] {
            command.env_remove(key);
        }
        command.env("LYON_TEST_PROXY_CHILD", mode);
        if let Some(proxy) = proxy {
            for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
                command.env(key, proxy);
            }
        }
        if let Some(os_policy) = os_policy {
            command.env("LYON_TEST_OS_PROXY_POLICY", os_policy);
        }
        if let Some(origin) = origin {
            command.env("LYON_TEST_ORIGIN_URL", origin);
        }
        for (key, value) in extra {
            command.env(key, value);
        }
        let output = command.output().await.unwrap();
        assert!(
            output.status.success(),
            "proxy child {mode} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn proxy_production_child() {
        let Ok(mode) = std::env::var("LYON_TEST_PROXY_CHILD") else { return };
        if let Ok(url) = std::env::var("LYON_TEST_OS_PROXY_POLICY") {
            let policy = ProxyPolicy::from_parts(Some(url), None, None)
                .expect("injected OS proxy URL")
                .desktop_fallback();
            set_injected_os_proxy_policy(Some(policy));
        }
        let origin = std::env::var("LYON_TEST_ORIGIN_URL").ok();
        match mode.as_str() {
            "update_https_proxy" => {
                let client = crate::update::client(true).unwrap();
                assert!(client.get("https://example.invalid/update").send().await.is_err());
            }
            "update_redirect" => {
                let client = crate::update::client(true).unwrap();
                assert!(client.get("http://example.invalid/start").send().await.is_err());
            }
            "model_bearer" | "model_sigv4" => {
                let model = crate::model::Model::configure_with(
                    origin.as_deref().unwrap(),
                    None,
                    "bedrock-test",
                    false,
                    crate::model::Api::Bedrock,
                    crate::model::Options::default(),
                )
                .unwrap();
                let (tx, _rx) = tokio::sync::mpsc::channel(4);
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    model.complete(&[serde_json::json!({"role":"user","content":"hi"})], &[], &tx),
                )
                .await;
            }
            "mcp_proxy" => {
                assert!(crate::mcp::http_test_probe("https://example.invalid/mcp", Some("LYON_MCP_TOKEN")).await.is_err());
            }
            "mcp_direct" => {
                let status = crate::mcp::http_test_probe(origin.as_deref().unwrap(), Some("LYON_MCP_TOKEN")).await.unwrap();
                assert_eq!(status, 302);
            }
            "voice_download_proxy" => {
                let client = crate::voice::download_client().unwrap();
                assert!(client.get("https://example.invalid/model.bin").send().await.is_err());
            }
            "voice_transcription_proxy" => {
                let client = crate::voice::transcription_client(None).unwrap();
                assert!(client.get("https://example.invalid/audio").send().await.is_err());
            }
            "voice_active_model_direct" => {
                let model = crate::model::Model::configure_with(
                    origin.as_deref().unwrap(),
                    None,
                    "bedrock-test",
                    false,
                    crate::model::Api::Bedrock,
                    crate::model::Options::default(),
                )
                .unwrap();
                let client = crate::voice::transcription_client(Some(&model)).unwrap();
                let status = client.get(format!("{}/audio", origin.as_deref().unwrap())).send().await.unwrap().status();
                assert_eq!(status, 400);
            }
            other => panic!("unknown proxy child mode {other}"),
        }
    }

    #[tokio::test]
    async fn production_clients_use_proxy_direct_exclusions_and_reject_redirects() {
        let (proxy_url, proxy_hits, proxy_logs, proxy) = spawn_http_fixture(
            "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        for mode in ["update_https_proxy", "mcp_proxy", "voice_download_proxy", "voice_transcription_proxy"] {
            proxy_hits.store(0, std::sync::atomic::Ordering::SeqCst);
            proxy_logs.lock().unwrap().clear();
            let extra: &[(&str, &str)] = if mode == "mcp_proxy" {
                &[("LYON_MCP_TOKEN", "mcp-secret-value")]
            } else {
                &[]
            };
            run_proxy_child(mode, Some(&proxy_url), None, extra).await;
            assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1, "{mode}");
            let logs = proxy_logs.lock().unwrap();
            let head = logs.first().expect("proxy request");
            assert!(head.starts_with("CONNECT example.invalid:443 HTTP/1.1"), "{mode}: {head}");
            assert!(!head.contains("mcp-secret-value"), "{mode}: {head}");
        }
        proxy.abort();

        let (proxy_url, proxy_hits, proxy_logs, proxy) = spawn_http_fixture(
            "HTTP/1.1 302 Found\r\nLocation: http://example.invalid/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        run_proxy_child("update_redirect", Some(&proxy_url), None, &[]).await;
        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(proxy_logs.lock().unwrap()[0].starts_with("GET http://example.invalid/start HTTP/1.1"));
        proxy.abort();

        let (origin_url, origin_hits, origin_logs, origin) = spawn_http_fixture(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/never\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        let (proxy_url, proxy_hits, _, proxy) = spawn_http_fixture(
            "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        run_proxy_child(
            "mcp_direct",
            Some(&proxy_url),
            Some(&origin_url),
            &[("LYON_MCP_TOKEN", "mcp-secret-value")],
        )
        .await;
        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(origin_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        let head = origin_logs.lock().unwrap()[0].to_ascii_lowercase();
        assert!(head.contains("authorization: bearer mcp-secret-value"), "{head}");
        proxy.abort();
        origin.abort();

        let (origin_url, origin_hits, origin_logs, origin) = spawn_http_fixture(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        let (proxy_url, proxy_hits, _, proxy) = spawn_http_fixture(
            "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        for (mode, extra, needle) in [
            (
                "model_bearer",
                vec![("AWS_BEARER_TOKEN_BEDROCK", "ambient-bearer-secret")],
                "authorization: bearer ambient-bearer-secret".to_owned(),
            ),
            (
                "model_sigv4",
                vec![
                    ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE"),
                    ("AWS_SECRET_ACCESS_KEY", "sigv4-secret"),
                    ("AWS_REGION", "us-east-1"),
                ],
                "authorization: aws4-hmac-sha256 credential=akidexample/".to_owned(),
            ),
        ] {
            origin_hits.store(0, std::sync::atomic::Ordering::SeqCst);
            origin_logs.lock().unwrap().clear();
            proxy_hits.store(0, std::sync::atomic::Ordering::SeqCst);
            run_proxy_child(mode, Some(&proxy_url), Some(&origin_url), &extra).await;
            assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 0, "{mode}");
            assert_eq!(origin_hits.load(std::sync::atomic::Ordering::SeqCst), 1, "{mode}");
            let head = origin_logs.lock().unwrap()[0].to_ascii_lowercase();
            assert!(head.contains(&needle), "{mode}: {head}");
        }
        proxy_hits.store(0, std::sync::atomic::Ordering::SeqCst);
        run_proxy_child(
            "voice_active_model_direct",
            Some(&proxy_url),
            Some(&origin_url),
            &[("AWS_BEARER_TOKEN_BEDROCK", "ambient-bearer-secret")],
        )
        .await;
        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        proxy.abort();
        origin.abort();
    }

    #[tokio::test]
    async fn production_clients_use_injected_os_policy_without_proxy_env() {
        let (proxy_url, proxy_hits, _, proxy) = spawn_http_fixture(
            "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        for (mode, extra) in [
            ("update_https_proxy", vec![]),
            ("mcp_proxy", vec![("LYON_MCP_TOKEN", "mcp-secret")]),
            ("voice_download_proxy", vec![]),
            ("voice_transcription_proxy", vec![]),
        ] {
            proxy_hits.store(0, std::sync::atomic::Ordering::SeqCst);
            run_os_proxy_child(mode, &proxy_url, None, &extra).await;
            assert_eq!(
                proxy_hits.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "{mode} must reach the OS-policy proxy without proxy env"
            );
        }
        proxy.abort();

        let (proxy_url, proxy_hits, proxy_logs, proxy) = spawn_http_fixture(
            "HTTP/1.1 302 Found\r\nLocation: http://example.invalid/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        run_os_proxy_child("update_redirect", &proxy_url, None, &[]).await;
        assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(proxy_logs.lock().unwrap()[0].starts_with("GET http://example.invalid/start HTTP/1.1"));
        proxy.abort();
    }
}
