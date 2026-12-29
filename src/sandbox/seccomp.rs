use std::{
    io,
    os::{fd::RawFd, unix::process::CommandExt},
    process::Command,
};

/// Runs a close_range call, retrying `EINTR` and falling back to `/proc` descriptor
/// enumeration when the kernel or a seccomp policy refuses it (`ENOSYS`, `EINVAL`,
/// `EPERM`). Other errors, and any incomplete enumeration, fail closed.
fn retry_range(
    mut call: impl FnMut() -> io::Result<()>,
    fallback: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    loop {
        match call() {
            Ok(()) => return Ok(()),
            Err(err) if err.raw_os_error() == Some(libc::EINTR) => continue,
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(libc::ENOSYS | libc::EINVAL | libc::EPERM)
                ) =>
            {
                return fallback();
            }
            Err(err) => return Err(err),
        }
    }
}

fn close_range(first: u32, last: u32, flags: u32) -> io::Result<()> {
    // SAFETY: close_range takes three integer arguments and no pointers.
    let rc = unsafe { libc::syscall(libc::SYS_close_range, first, last, flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn range_or_fallback(
    first: u32,
    last: u32,
    flags: u32,
    fallback: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    retry_range(|| close_range(first, last, flags), fallback)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DescriptorOp {
    Cloexec,
    Close,
}

/// Marks every descriptor at or above 3 close-on-exec. Allocation-free: runs in a
/// `pre_exec` hook after fork.
pub(crate) fn mark_descriptors_cloexec() -> io::Result<()> {
    range_or_fallback(3, u32::MAX, libc::CLOSE_RANGE_CLOEXEC, || {
        proc_fds(DescriptorOp::Cloexec, 3)
    })
}

/// Closes every descriptor at or above 2 in the supervisor of a background tree,
/// keeping the duplicated 0 and 1 and the grandchild's own copies.
pub(crate) fn close_from_two() -> io::Result<()> {
    range_or_fallback(2, u32::MAX, 0, || proc_fds(DescriptorOp::Close, 2))
}

const DIRENT_HEADER: usize = 19;

fn proc_fds(op: DescriptorOp, min: RawFd) -> io::Result<()> {
    // SAFETY: the path is a static NUL-terminated string.
    let dir = unsafe {
        libc::open(
            concat!("/proc/self", "/fd\0").as_ptr().cast(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if dir < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut close_error = None;
    let mut buf = [0u8; 4096];
    let result = loop {
        // SAFETY: `buf` is writable for its whole length and `dir` is an open directory.
        let n = unsafe { libc::syscall(libc::SYS_getdents64, dir, buf.as_mut_ptr(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break Err(err);
        }
        if n == 0 {
            break Ok(());
        }
        let mut off = 0usize;
        let n = n as usize;
        let mut failed = None;
        while off < n {
            if off + DIRENT_HEADER > n {
                failed = Some(io::Error::new(io::ErrorKind::InvalidData, "short dirent"));
                break;
            }
            let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
            if reclen < DIRENT_HEADER || off + reclen > n {
                failed = Some(io::Error::new(io::ErrorKind::InvalidData, "bad dirent"));
                break;
            }
            let raw = &buf[off + DIRENT_HEADER..off + reclen];
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let name = &raw[..end];
            if !name.is_empty() && name.iter().all(u8::is_ascii_digit) {
                let mut fd: RawFd = 0;
                let mut overflow = false;
                for &b in name {
                    match fd.checked_mul(10).and_then(|v| v.checked_add(i32::from(b - b'0'))) {
                        Some(v) => fd = v,
                        None => overflow = true,
                    }
                }
                if overflow {
                    failed = Some(io::Error::new(io::ErrorKind::InvalidData, "bad descriptor"));
                    break;
                }
                if fd >= min && fd != dir {
                    match op {
                        DescriptorOp::Cloexec => {
                            // SAFETY: fcntl on one descriptor, no pointers.
                            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                            if flags < 0 {
                                let err = io::Error::last_os_error();
                                if err.raw_os_error() != Some(libc::EBADF) {
                                    failed = Some(err);
                                    break;
                                }
                            } else if flags & libc::FD_CLOEXEC == 0 {
                                // SAFETY: as above.
                                if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
                                    failed = Some(io::Error::last_os_error());
                                    break;
                                }
                            }
                        }
                        DescriptorOp::Close => {
                            // SAFETY: close on a plain descriptor number. Closing each
                            // descriptor as it is listed keeps this allocation-free and
                            // independent of how many descriptors are open.
                            if unsafe { libc::close(fd) } < 0 {
                                let err = io::Error::last_os_error();
                                if err.raw_os_error() != Some(libc::EBADF)
                                    && close_error.is_none()
                                {
                                    close_error = Some(err);
                                }
                            }
                        }
                    }
                }
            }
            off += reclen;
        }
        if let Some(err) = failed {
            break Err(err);
        }
    };
    // SAFETY: closing our own directory descriptor.
    let _ = unsafe { libc::close(dir) };
    result?;
    if let Some(err) = close_error {
        return Err(err);
    }
    Ok(())
}

pub(crate) fn keep_task_session(command: &mut Command) -> crate::Result<()> {
    install(command, &[libc::SYS_setsid], false)
}

pub(super) fn restrict(mut command: Command) -> crate::Result<Command> {
    install(
        &mut command,
        &[
            libc::SYS_socket,
            libc::SYS_connect,
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_pidfd_getfd,
        ],
        true,
    )?;
    Ok(command)
}

fn install(command: &mut Command, blocked: &[libc::c_long], network: bool) -> crate::Result<()> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => 0xc000003e,
        "aarch64" => 0xc00000b7,
        _ => return Err("Linux seccomp: unsupported syscall ABI".into()),
    };
    let stmt = |code: u32, k| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |op, k, jt, jf| libc::sock_filter {
        jt,
        jf,
        ..stmt(libc::BPF_JMP | op | libc::BPF_K, k)
    };
    let load = |offset| stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset);
    let ret = |action| stmt(libc::BPF_RET | libc::BPF_K, action);
    let deny = ret(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32);
    // seccomp_data: arch at 4, syscall at 0 and the low word of args[0] at 16.
    let mut filter = vec![
        load(4),
        jump(libc::BPF_JEQ, arch, 1, 0),
        ret(libc::SECCOMP_RET_KILL_PROCESS),
        load(0),
        jump(libc::BPF_JGE, 0x40000000, 0, 1),
        ret(libc::SECCOMP_RET_KILL_PROCESS),
    ];
    for &nr in blocked {
        filter.extend([jump(libc::BPF_JEQ, nr as u32, 0, 1), deny]);
    }
    if network {
        filter.extend([
            jump(libc::BPF_JEQ, libc::SYS_socketpair as u32, 0, 3),
            load(16),
            jump(libc::BPF_JEQ, libc::AF_UNIX as u32, 1, 0),
            deny,
        ]);
    }
    filter.push(ret(libc::SECCOMP_RET_ALLOW));
    // SAFETY: the child only uses inherited memory and raw syscalls before exec.
    unsafe {
        command.pre_exec(move || {
            // Preserve the spawn error pipe until exec, but never pass extra descriptors to the shell.
            if network {
                mark_descriptors_cloexec()?;
                for fd in 0..=2 {
                    let mut stat = std::mem::zeroed();
                    if libc::fstat(fd, &mut stat) < 0 {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() != Some(libc::EBADF) {
                            return Err(err);
                        }
                    } else if stat.st_mode & libc::S_IFMT == libc::S_IFSOCK {
                        return Err(io::Error::from_raw_os_error(libc::EPERM));
                    }
                }
            }
            let program = libc::sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_ptr().cast_mut(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize) < 0
                || libc::syscall(
                    libc::SYS_seccomp,
                    libc::SECCOMP_SET_MODE_FILTER,
                    0,
                    &program,
                ) < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
#[test]
fn inherited_sockets_do_not_reach_the_shell() {
    use std::os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixStream,
    };
    let (socket, _peer) = UnixStream::pair().unwrap();
    let fd = socket.as_raw_fd();
    let mut child = Command::new("python3");
    child
        .args([
            "-c",
            "import os,stat,sys,errno
try: assert not stat.S_ISSOCK(os.fstat(int(sys.argv[1])).st_mode)
except OSError as e: assert e.errno==errno.EBADF",
        ])
        .arg(fd.to_string());
    // SAFETY: change the descriptor flags in the forked child only.
    unsafe {
        child.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    assert!(restrict(child).unwrap().status().unwrap().success());
    let mut child = Command::new("/bin/true");
    child.stdin(OwnedFd::from(socket));
    assert_eq!(
        restrict(child)
            .unwrap()
            .status()
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPERM)
    );
}

#[cfg(all(test, any(target_arch = "x86_64", target_arch = "aarch64")))]
#[test]
fn descendants_cannot_create_inet_sockets() {
    let mut child = Command::new("/bin/sh");
    child.args([
        "-c",
        "python3 -c 'import socket
socket.socketpair()
for family in (socket.AF_INET, socket.AF_INET6, socket.AF_UNIX):
 for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
  try: socket.socket(family,kind)
  except PermissionError: continue
  raise AssertionError((family, kind))'; exit $?",
    ]);
    assert!(restrict(child).unwrap().status().unwrap().success());
}

#[cfg(test)]
#[test]
fn retry_range_injected_errors() {
    for errno in [libc::ENOSYS, libc::EINVAL, libc::EPERM] {
        let mut calls = 0;
        let mut fell_back = false;
        retry_range(
            || {
                calls += 1;
                Err(io::Error::from_raw_os_error(errno))
            },
            || {
                fell_back = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(calls, 1, "{errno}");
        assert!(fell_back, "{errno}");
    }
    let mut calls = 0;
    retry_range(
        || {
            calls += 1;
            if calls < 3 {
                Err(io::Error::from_raw_os_error(libc::EINTR))
            } else {
                Ok(())
            }
        },
        || panic!("fallback must not run after EINTR"),
    )
    .unwrap();
    assert_eq!(calls, 3);
    let mut fell_back = false;
    let err = retry_range(
        || Err(io::Error::from_raw_os_error(libc::EACCES)),
        || {
            fell_back = true;
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EACCES));
    assert!(!fell_back);
    let err = retry_range(
        || Err(io::Error::from_raw_os_error(libc::ENOSYS)),
        || Err(io::Error::from_raw_os_error(libc::ENOENT)),
    )
    .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
}

#[cfg(test)]
#[test]
fn descriptor_fallback_enumerates_and_marks_high_descriptors() {
    use std::os::fd::AsRawFd;
    let file = std::fs::File::open("/dev/null").unwrap();
    let dup = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 57) };
    assert!(dup >= 57);
    assert_eq!(unsafe { libc::fcntl(dup, libc::F_GETFD) }, 0);
    proc_fds(DescriptorOp::Cloexec, 3).unwrap();
    let flags = unsafe { libc::fcntl(dup, libc::F_GETFD) };
    assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
    unsafe { libc::close(dup) };

    // Closing every descriptor >= 2 must run in a plain forked child: the test
    // harness owns descriptors in that range and would abort if they vanished.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        let mut code = 0;
        let file = match std::fs::File::open("/dev/null") {
            Ok(file) => file,
            Err(_) => unsafe { libc::_exit(1) },
        };
        let high = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 57) };
        if high < 57 {
            code = 1;
        }
        if code == 0 && proc_fds(DescriptorOp::Close, 2).is_err() {
            code = 2;
        }
        if code == 0 && unsafe { libc::fcntl(high, libc::F_GETFD) } != -1 {
            code = 3;
        }
        if code == 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EBADF) {
            code = 4;
        }
        if code == 0 && unsafe { libc::fcntl(2, libc::F_GETFD) } != -1 {
            code = 5;
        }
        if code == 0 && unsafe { libc::fcntl(1, libc::F_GETFD) } < 0 {
            code = 6;
        }
        unsafe { libc::_exit(code) };
    }
    let mut status = 0;
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        "child status {status}"
    );
}
