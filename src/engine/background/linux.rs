use std::{io, os::fd::AsRawFd};
use tokio::process::Command;

// Only the host owns the writer. Kill, clear, drop and host death all produce EOF.
pub(super) struct Tree {
    _lease: io::PipeWriter,
}

impl Tree {
    /// `sandbox` is the policy the shell was built under. With `Off` the host runs the
    /// shell unconfined, and the task session keeps its own syscall set: a seccomp filter
    /// here would forbid `setsid` to the user's command although no sandbox was asked
    /// for (HM-SBX-P0-1). Under a backend the filter stays, so a task can never escape
    /// the sandbox by starting a new session.
    pub(super) fn prepare(shell: &mut Command, sandbox: crate::sandbox::SandboxPolicy) -> crate::Result<Self> {
        let (reader, writer) = io::pipe()?;
        // SAFETY: all pre-exec paths use only raw syscalls and stack storage.
        unsafe {
            shell.pre_exec(|| {
                // A parent sandbox (seccomp) may forbid setsid with EPERM, e.g. when Lyon
                // itself runs inside another Lyon's shell. Fall back to a new process group,
                // which still lets the tree be signalled as one unit.
                if libc::setsid() < 0 {
                    let err = *libc::__errno_location();
                    if err != libc::EPERM || libc::setpgid(0, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        if sandbox != crate::sandbox::SandboxPolicy::Off {
            crate::sandbox::seccomp::keep_task_session(shell.as_std_mut())?;
        }
        // The final hook runs after sandbox setup. Only the grandchild continues
        // to exec, preserving Command's exec-error pipe and pinned descriptors.
        unsafe {
            shell.pre_exec(move || {
                let children = libc::open(
                    c"/proc/thread-self/children".as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC,
                );
                if children < 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::signal(libc::SIGCHLD, libc::SIG_DFL);
                let pid = libc::syscall(
                    libc::SYS_clone,
                    libc::SIGCHLD,
                    0usize,
                    0usize,
                    0usize,
                    0usize,
                );
                if pid < 0 {
                    let err = io::Error::last_os_error();
                    libc::close(children);
                    return Err(err);
                }
                if pid == 0 {
                    if libc::setpgid(0, 0) < 0
                        || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) < 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    return Ok(());
                }
                // Don't retain any pipes (including another task's lease), cwd
                // grants or the exec handshake in the supervisor. The grandchild
                // keeps its own copies for exec and the error handshake.
                let failed = libc::dup2(reader.as_raw_fd(), 0) < 0
                    || libc::dup2(children, 1) < 0
                    || crate::sandbox::seccomp::close_from_two().is_err();
                if failed {
                    // Supervision cannot be established: never leave the grandchild
                    // unmanaged or unreaped.
                    libc::kill(pid as i32, libc::SIGKILL);
                    let mut status = 0;
                    while libc::waitpid(pid as i32, &mut status, libc::__WALL) < 0
                        && *libc::__errno_location() == libc::EINTR
                    {}
                    libc::_exit(1);
                }
                supervise(pid as i32)
            });
        }
        Ok(Self { _lease: writer })
    }
}

#[cfg(test)]
#[tokio::test]
async fn dropping_lease_kills_background_descendants() {
    let dir = std::env::temp_dir().join(format!(
        "lyon-tree-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let ready = dir.join("ready");
    let late = dir.join("late");
    let mut command = Command::new("/bin/sh");
    command.args([
        "-c",
        &format!(
            "(sleep 1; echo late > {}) & touch {} && wait",
            late.display(),
            ready.display()
        ),
    ]);
    let tree = Tree::prepare(&mut command, crate::sandbox::SandboxPolicy::Off).unwrap();
    let mut child = command.spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !ready.exists() {
        assert!(std::time::Instant::now() < deadline, "background tree never became ready");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    drop(tree);
    let status = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait())
        .await
        .expect("supervisor survived lease cancellation")
        .unwrap();
    assert!(!status.success());
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    assert!(!late.exists(), "a descendant survived supervisor cancellation");
    let _ = std::fs::remove_dir_all(dir);
}

// Single-threaded subreaper: direct child PIDs cannot be recycled until we
// wait for them. Kill one generation, then repeat for newly adopted children.
unsafe fn supervise(root: i32) -> ! {
    unsafe {
        let mut lease = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut status = 0;
        let mut result = None;
        loop {
            let pid = libc::waitpid(-1, &mut status, libc::WNOHANG | libc::__WALL);
            if pid == root {
                result = Some(status);
                break;
            }
            if pid <= 0 && libc::poll(&mut lease, 1, 25) > 0 {
                break;
            }
        }
        let mut buf = [0u8; 4096];
        loop {
            let pid = libc::waitpid(-1, &mut status, libc::WNOHANG | libc::__WALL);
            if pid < 0 && *libc::__errno_location() == libc::ECHILD {
                break;
            }
            if pid != 0 {
                continue;
            }
            libc::lseek(1, 0, libc::SEEK_SET);
            let n = libc::read(1, buf.as_mut_ptr().cast(), buf.len());
            if n <= 0 {
                continue;
            }
            let mut child = 0;
            for &byte in &buf[..n as usize] {
                if byte == b' ' {
                    if child > 0 {
                        libc::kill(child, libc::SIGKILL);
                    }
                    child = 0;
                } else {
                    child = child * 10 + i32::from(byte - b'0');
                }
            }
            libc::waitpid(-1, &mut status, libc::__WALL);
        }
        if let Some(code) = result
            && libc::WIFEXITED(code)
        {
            libc::_exit(libc::WEXITSTATUS(code));
        }
        libc::kill(libc::getpid(), libc::SIGKILL);
        libc::_exit(1);
    }
}
