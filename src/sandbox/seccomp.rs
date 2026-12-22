use std::{io, os::unix::process::CommandExt, process::Command};

pub(crate) fn keep_task_group(command: &mut Command) -> crate::Result<()> {
    install(command, &[libc::SYS_setsid, libc::SYS_setpgid], false)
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
                if libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) < 0
                {
                    return Err(io::Error::last_os_error());
                }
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
