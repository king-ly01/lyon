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
include!("platform/roots.rs");
include!("platform/process.rs");
include!("platform/shell_type.rs");
#[cfg(any(windows, test))]
include!("platform/win_shell.rs");

#[cfg(test)]
#[path = "platform/tests/taskkill.rs"]
mod taskkill_tests;
#[cfg(all(test, unix))]
#[path = "platform/tests/mod.rs"]
mod tests;
#[cfg(all(test, windows))]
#[path = "platform/tests/windows.rs"]
mod windows_tests;
#[cfg(test)]
#[path = "platform/tests/display.rs"]
mod display_tests;
