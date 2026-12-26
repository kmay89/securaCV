//! Sandboxed module execution using a hardened syscall denylist.

use anyhow::{anyhow, Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::os::raw::{c_int, c_void};

#[derive(Debug, Serialize, Deserialize)]
enum SandboxResponse<T> {
    Ok(T),
    Err(String),
}

/// Run `f` in a forked child behind the syscall filter and return its answer.
///
/// # What `f` can rely on
///
/// The child is a copy of the calling thread alone, taken while the process's
/// other threads were wherever they were. A lock one of them held at that
/// instant stays held in the child, with no thread left to release it, and
/// code in the child that asks for it waits until the reply deadline kills
/// the child. glibc takes care of its own locks across a fork (the
/// allocator's, for one), which is why allocating in the child works. Rust's
/// standard library does not, and three of its locks are known to matter
/// here:
///
/// - **Starting or ending a Rust thread takes a process-wide lock** (the
///   table behind the stack-overflow handler). `std::thread::spawn`, a
///   scoped thread, or a pool built on either can therefore block for good
///   in the child. A test in this file did, when it ran beside threads that
///   were starting and ending.
/// - **`println!` and `eprintln!` take the stream's lock**, and so does the
///   logger, whose sink is one of the two. The `log` macros are switched off
///   in the child for that reason; its std streams are `/dev/null` anyway.
/// - **A panic runs the panic hook before anything can catch it**, and the
///   default hook prints under a lock of its own. A child forked while
///   another thread was inside the hook waits there when it panics itself
///   (shown by an experiment on this toolchain, not met by a test here).
///
/// The list is what has been found, not a closed one. A lock in any library
/// `f` calls, or a static that another thread is in the middle of building,
/// is the same hazard when the fork lands on it.
///
/// So `f` starts no Rust thread, prints nothing, and takes no lock of the
/// caller's that another thread also takes (the adapters snapshot what such
/// a lock guards before they call this). The filter still lets a thread be
/// created, which is what a native library's own pool needs; the rule above
/// is about what a fork inherits, and a filter cannot change that.
///
/// A panic in `f` ends in the child and comes back as an error, unless it
/// meets the hook's lock above: then the reply deadline ends it. The release
/// profile aborts on panic instead, which the parent sees as a child that
/// died before replying.
///
/// # What comes back
///
/// The value `f` returned, which the caller must treat as the child's claim
/// (the module runtime rebuilds its candidates from what the parent already
/// knows), or `f`'s error as text. That text is the child's own wording and
/// callers log it, so the parent hands on one line of at most 1024 bytes,
/// with any character that would end the line or reorder it written as its
/// escape. Bounded is not the same as closed: what the text says is still
/// the child's to choose.
pub fn run_in_sandbox<T, F>(f: F) -> Result<T>
where
    T: Serialize + DeserializeOwned,
    F: FnOnce() -> Result<T>,
{
    #[cfg(target_os = "linux")]
    {
        linux::run_in_sandbox(f)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = f;
        Err(anyhow!("conformance: sandbox unavailable on this platform"))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use libseccomp::{ScmpAction, ScmpArgCompare, ScmpCompareOp, ScmpFilterContext, ScmpSyscall};

    const DENY_SYSCALLS: &[&str] = &[
        "open",
        "openat",
        "openat2",
        "creat",
        "unlink",
        "unlinkat",
        "rename",
        "renameat",
        "renameat2",
        "mkdir",
        "mkdirat",
        "rmdir",
        "link",
        "linkat",
        "symlink",
        "symlinkat",
        "readlink",
        "readlinkat",
        "chdir",
        "fchdir",
        "chmod",
        "fchmod",
        "fchmodat",
        "chown",
        "fchown",
        "fchownat",
        "lchown",
        "truncate",
        "ftruncate",
        "stat",
        "lstat",
        "fstat",
        "newfstatat",
        // Rust's std issues statx FIRST for fs::metadata / Path::exists and only
        // falls back to fstatat on ENOSYS — EPERM is not ENOSYS, so with statx
        // absent from this list the call simply succeeded inside the sandbox.
        "statx",
        "mknod",
        "mknodat",
        "access",
        "faccessat",
        "faccessat2",
        "getdents",
        "getdents64",
        "socket",
        "connect",
        "accept",
        "accept4",
        "bind",
        "listen",
        "sendto",
        "recvfrom",
        "sendmsg",
        "recvmsg",
        "shutdown",
        "getsockname",
        "getpeername",
        "socketpair",
        "setsockopt",
        "getsockopt",
        // Process isolation / memory safety. The child is forked from a parent that holds
        // signing-key material in memory; without these denials a malicious or buggy backend
        // could read the parent's live memory (process_vm_readv / ptrace) and exfiltrate it out
        // the result pipe, or shell out (execve). None are needed by detection/module compute.
        // (mmap and futex stay allowed; `clone` is filtered by its flags further down.)
        "ptrace",
        "process_vm_readv",
        "process_vm_writev",
        "execve",
        "execveat",
        "kill",
        "tkill",
        "tgkill",
        // The three signal syscalls above were denied, but a signal reaches
        // the daemon just as well through the queueing variants: with the
        // same uid, `rt_sigqueueinfo(getppid(), SIGKILL, ..)` from the child
        // stops the witness outright. Same uid also means any SysV segment
        // or queue the daemon could reach, the child could too.
        "rt_sigqueueinfo",
        "rt_tgsigqueueinfo",
        "shmget",
        "shmat",
        "shmdt",
        "msgget",
        "msgsnd",
        "msgrcv",
        "semget",
        // Path-existence oracles that need no open(): a watch on a path
        // answers whether it exists.
        "inotify_init1",
        "inotify_add_watch",
        "fanotify_init",
        "fanotify_mark",
        // Namespace and mount surgery, none of it detection work.
        "unshare",
        "setns",
        "mount",
        "umount2",
        "pivot_root",
        "chroot",
        // The batched socket calls bypass the single-message denials above.
        "sendmmsg",
        "recvmmsg",
        // Limits and scheduling by pid. The child runs as the daemon's uid,
        // so each of these works on the PARENT: `prlimit64(getppid(),
        // RLIMIT_CPU, {1, 1})` ends a daemon that has used more than a second
        // of CPU (SIGXCPU), RLIMIT_AS or RLIMIT_NOFILE of zero fails its next
        // allocation or open, and an idle scheduling or I/O class starves it
        // — the stop-the-witness-by-proxy the signal denials above exist to
        // prevent. Nothing detection needs: the child's own CPU limit is set
        // before the filter is installed, and threads are created with the
        // default attributes. (glibc reads limits through `prlimit64` too,
        // so `getrlimit` answers EPERM in here; nothing in the child asks.)
        "prlimit64",
        "setpriority",
        "sched_setscheduler",
        "sched_setparam",
        "sched_setaffinity",
        "sched_setattr",
        "ioprio_set",
    ];

    /// Newer filesystem/network escape hatches that bypass the classic
    /// `open`/`socket` denials: io_uring can submit OPENAT/CONNECT/SENDMSG
    /// without ever issuing those syscalls; memfd/handle/mount openers and
    /// pidfd_getfd (which can pull a live fd from another process) are further
    /// file/descriptor vectors. These are resolved BEST-EFFORT: a name an older
    /// libseccomp cannot map is skipped rather than failing the whole
    /// (fail-closed) sandbox and breaking legitimate module execution.
    const DENY_SYSCALLS_BEST_EFFORT: &[&str] = &[
        "io_uring_setup",
        "io_uring_enter",
        "io_uring_register",
        "memfd_create",
        "open_by_handle_at",
        "name_to_handle_at",
        "pidfd_open",
        "pidfd_getfd",
        "open_tree",
        "fsopen",
        "fsconfig",
        "fsmount",
        "move_mount",
        // A grandchild could hold the result pipe open forever (a hung
        // ingest) or outlive the reaper. `clone` is filtered by flags below
        // (a thread may still be created); these have no thread form.
        "fork",
        "vfork",
        "pidfd_send_signal",
        "inotify_init",
        "uselib",
        // The legacy spelling of `prlimit64` on the caller itself (it would
        // let the child raise its own soft CPU limit back to the hard one).
        // Not a syscall on aarch64, hence this list.
        "setrlimit",
    ];

    /// Longest a child may burn CPU before the kernel ends it (`RLIMIT_CPU`,
    /// SIGXCPU then SIGKILL). Detection on a Pi is seconds per frame at worst;
    /// a module spinning for longer is wedged or hostile.
    const CHILD_CPU_SECONDS: u64 = 30;

    /// Longest the parent waits for the child's reply before killing it. A
    /// `detect()` that never returns used to block the single ingest thread
    /// in a blocking `read(2)` forever: the witness stopped witnessing and
    /// sealed no gap record. Wall-clock, so a child blocked (not spinning)
    /// is bounded too.
    const CHILD_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

    extern "C" {
        fn fork() -> c_int;
        fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
        fn pipe(fds: *mut c_int) -> c_int;
        fn close(fd: c_int) -> c_int;
        fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        fn _exit(status: c_int) -> !;
    }

    fn install_filter() -> Result<()> {
        let rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if rc != 0 {
            return Err(anyhow!(std::io::Error::last_os_error()))
                .context("sandbox: PR_SET_NO_NEW_PRIVS failed");
        }

        // libseccomp provides portable syscall-name mapping for aarch64/x86_64,
        // avoiding hardcoded syscall numbers while preserving the same denylist.
        let mut ctx = ScmpFilterContext::new(ScmpAction::Allow).context("sandbox: seccomp init")?;
        for name in DENY_SYSCALLS {
            let syscall = ScmpSyscall::from_name(name)
                .with_context(|| format!("sandbox: unknown syscall name {name}"))?;
            ctx.add_rule(ScmpAction::Errno(libc::EPERM), syscall)
                .with_context(|| format!("sandbox: failed to deny {name}"))?;
        }
        // Best-effort layer: deny the newer escape-hatch syscalls where this
        // libseccomp knows them. A name it cannot map is skipped (never fatal)
        // so the sandbox keeps working on older toolchains.
        for name in DENY_SYSCALLS_BEST_EFFORT {
            if let Ok(syscall) = ScmpSyscall::from_name(name) {
                let _ = ctx.add_rule(ScmpAction::Errno(libc::EPERM), syscall);
            }
        }
        // Processes, not threads: `clone` without CLONE_THREAD is a fork by
        // another name, so it is refused by flag; a thread can still be
        // created, which is what a native library's own pool is made of.
        // (What a thread started in here can rely on is a separate matter,
        // stated on `run_in_sandbox`.) `clone3` takes its flags through a
        // struct the filter cannot inspect, so it answers ENOSYS: glibc then
        // falls back to `clone`, which the flag rule sees. (EPERM would not
        // trigger that fallback and would break thread creation.)
        let clone = ScmpSyscall::from_name("clone").context("sandbox: unknown syscall clone")?;
        ctx.add_rule_conditional(
            ScmpAction::Errno(libc::EPERM),
            clone,
            &[ScmpArgCompare::new(
                0,
                ScmpCompareOp::MaskedEqual(libc::CLONE_THREAD as u64),
                0,
            )],
        )
        .context("sandbox: failed to filter clone")?;
        if let Ok(clone3) = ScmpSyscall::from_name("clone3") {
            let _ = ctx.add_rule(ScmpAction::Errno(libc::ENOSYS), clone3);
        }
        // The prior filter killed on arch mismatch; libseccomp binds the filter
        // to the native architecture, preserving intent without hardcoding AUDIT_ARCH_*.
        ctx.load().context("sandbox: seccomp load failed")?;

        Ok(())
    }

    /// `read(2)` the whole buffer, giving up at `deadline`: `poll(2)` bounds
    /// each wait, so a child that never replies (or replies one byte at a
    /// time) cannot hold the ingest thread past the budget.
    fn read_exact(fd: c_int, buf: &mut [u8], deadline: std::time::Instant) -> Result<()> {
        let mut offset = 0;
        while offset < buf.len() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(anyhow!(
                    "sandbox: child did not reply within {:?}; killed",
                    CHILD_REPLY_TIMEOUT
                ));
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let wait_ms = remaining.as_millis().min(i32::MAX as u128) as c_int;
            let ready = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if ready < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(anyhow!(err)).context("sandbox: poll on result pipe failed");
            }
            if ready == 0 {
                continue; // deadline check at the top of the loop
            }
            let rc = unsafe {
                read(
                    fd,
                    buf[offset..].as_mut_ptr() as *mut c_void,
                    buf.len() - offset,
                )
            };
            if rc <= 0 {
                return Err(anyhow!("sandbox: failed to read response"));
            }
            offset += rc as usize;
        }
        Ok(())
    }

    fn write_all(fd: c_int, buf: &[u8]) -> Result<()> {
        let mut offset = 0;
        while offset < buf.len() {
            let rc = unsafe {
                write(
                    fd,
                    buf[offset..].as_ptr() as *const c_void,
                    buf.len() - offset,
                )
            };
            if rc <= 0 {
                return Err(anyhow!("sandbox: failed to write response"));
            }
            offset += rc as usize;
        }
        Ok(())
    }

    /// Parent-side ownership of a forked child and the read end of its result
    /// pipe. `finish()` is the orderly path (child already exited, or about
    /// to); `Drop` is the early-return path — it closes the fd and reaps,
    /// killing a child that has not exited yet so a hung backend cannot pin
    /// the parent in waitpid.
    struct ChildGuard {
        pid: libc::pid_t,
        read_fd: c_int,
    }

    impl ChildGuard {
        fn finish(&mut self) {
            self.close_fd();
            if self.pid > 0 {
                let mut status = 0;
                let _ = unsafe { waitpid(self.pid, &mut status as *mut c_int, 0) };
                self.pid = 0;
            }
        }

        fn close_fd(&mut self) {
            if self.read_fd >= 0 {
                unsafe { close(self.read_fd) };
                self.read_fd = -1;
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            self.close_fd();
            if self.pid > 0 {
                let mut status = 0;
                // Reap if it already exited; otherwise kill and reap. WNOHANG
                // first so a child that is done is not signaled needlessly.
                let rc = unsafe { waitpid(self.pid, &mut status as *mut c_int, libc::WNOHANG) };
                if rc == 0 {
                    unsafe {
                        libc::kill(self.pid, libc::SIGKILL);
                        waitpid(self.pid, &mut status as *mut c_int, 0);
                    }
                }
                self.pid = 0;
            }
        }
    }

    /// What a panic said, when it said it in words.
    fn panic_text(panic: &(dyn std::any::Any + Send)) -> &str {
        panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("(no message)")
    }

    /// The most of a child's error text the parent hands on, in bytes.
    pub(super) const CHILD_ERROR_TEXT_MAX: usize = 1024;

    /// A character that would end a line of a log or reorder what a terminal
    /// shows of it: every control character, the two Unicode line breaks,
    /// and the bidirectional marks, embeddings, overrides and isolates.
    fn breaks_or_reorders_a_line(c: char) -> bool {
        c.is_control()
            || matches!(
                c,
                '\u{2028}'
                    | '\u{2029}'
                    | '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
    }

    /// A child's error text as the parent hands it on: one line of at most
    /// [`CHILD_ERROR_TEXT_MAX`] bytes, then a count of what was left out.
    ///
    /// The text is the one part of a reply the child words freely, and every
    /// caller logs it. As the child sent it, it could be the whole reply
    /// (16 MiB) for every frame, and a line break in it would begin a line
    /// of the daemon's log that the daemon never wrote. Bounding it and
    /// writing those characters as their escapes ends both. It does not
    /// turn the text into a closed code: within the bound, what it says is
    /// still the child's to choose.
    pub(super) fn child_error_text(message: &str) -> String {
        let mut out = String::with_capacity(message.len().min(CHILD_ERROR_TEXT_MAX));
        let mut rest = message.chars();
        while let Some(c) = rest.next() {
            let kept = out.len();
            if breaks_or_reorders_a_line(c) {
                out.extend(c.escape_default());
            } else {
                out.push(c);
            }
            if out.len() > CHILD_ERROR_TEXT_MAX {
                out.truncate(kept);
                let left_out = 1 + rest.by_ref().count();
                out.push_str(&format!(" [{left_out} more characters left out]"));
                break;
            }
        }
        out
    }

    pub(super) fn run_in_sandbox<T, F>(f: F) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Result<T>,
    {
        let mut fds = [0; 2];
        let rc = unsafe { pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(anyhow!(std::io::Error::last_os_error())).context("sandbox: pipe failed");
        }

        let pid = unsafe { fork() };
        if pid < 0 {
            return Err(anyhow!(std::io::Error::last_os_error())).context("sandbox: fork failed");
        }

        if pid == 0 {
            unsafe {
                close(fds[0]);
                // Prevent core dumps that could leak inherited key material.
                libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
                // Die with the thread that forked us: a child must never
                // outlive the reaper that bounds it.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
                // The std streams are the daemon's log sink (journald, a
                // container collector): `write(2)` stays allowed for the
                // result pipe, so stdout/stderr were a second channel out
                // of the sandbox. Point all three at /dev/null before the
                // filter (open is denied after it).
                let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
                if devnull >= 0 {
                    for fd in 0..3 {
                        libc::dup2(devnull, fd);
                    }
                    if devnull > 2 {
                        libc::close(devnull);
                    }
                }
                // A module that spins forever is ended by the kernel, not
                // waited on by the daemon.
                let cpu = libc::rlimit {
                    rlim_cur: CHILD_CPU_SECONDS,
                    rlim_max: CHILD_CPU_SECONDS + 5,
                };
                libc::setrlimit(libc::RLIMIT_CPU, &cpu);
                // Drop every inherited descriptor except std streams and the
                // result-pipe write end. The parent holds the SQLCipher DB
                // handle, MQTT/broker sockets, and config fds; the seccomp
                // filter cannot deny write()/read() (the pipe needs them), so
                // an inherited live fd would be a ready-made exfiltration or
                // log-corruption channel that the syscall denylist can't close.
                // The pipe write end is preserved so the response can still be
                // sent.
                let keep = fds[1] as libc::c_uint;
                let mut closed = true;
                if keep > 3 {
                    closed &=
                        libc::syscall(libc::SYS_close_range, 3 as libc::c_uint, keep - 1, 0) == 0;
                }
                closed &= libc::syscall(libc::SYS_close_range, keep + 1, libc::c_uint::MAX, 0) == 0;
                if !closed {
                    // close_range(2) is Linux >= 5.9. On an older kernel (a
                    // Buster-era Pi, an 18.04 host) it is ENOSYS, and silently
                    // skipping it would leave every parent descriptor open
                    // inside the filtered child — so sweep by hand. This must
                    // run before install_filter(): the filter may deny what
                    // the sweep needs.
                    let mut lim = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    let max_fd = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
                        lim.rlim_cur.min(65_536) as libc::c_int
                    } else {
                        1024
                    };
                    for fd in 3..max_fd {
                        if fd as libc::c_uint != keep {
                            libc::close(fd);
                        }
                    }
                }
            }
            // Nothing in this child logs. The logger's sink is a std stream,
            // and a std stream's lock is one a fork can inherit held (see
            // `super::run_in_sandbox`): one `log::debug!` in a parser was
            // enough to ask for it. What it wrote went to /dev/null already.
            log::set_max_level(log::LevelFilter::Off);
            // A panic in here ends in here. Unwinding further would run the
            // caller's frames in this child: its destructors and, under a
            // test harness, the harness's own handling of a failed test, in
            // a second process. (The release profile aborts on panic: there
            // this catches nothing, and the parent sees a child that died
            // before replying.)
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                install_filter().and_then(|_| f())
            }));
            let response = match outcome {
                Ok(Ok(value)) => SandboxResponse::Ok(value),
                Ok(Err(err)) => SandboxResponse::Err(format!("{err:#}")),
                Err(panic) => SandboxResponse::Err(format!(
                    "sandbox: the sandboxed call panicked: {}",
                    panic_text(panic.as_ref())
                )),
            };
            let payload = serde_json::to_vec(&response).unwrap_or_else(|err| {
                serde_json::to_vec(&SandboxResponse::<()>::Err(format!(
                    "sandbox: serialization failed: {err}"
                )))
                .expect("sandbox: serialization of error failed")
            });
            let len_bytes = (payload.len() as u64).to_le_bytes();
            let _ = write_all(fds[1], &len_bytes);
            let _ = write_all(fds[1], &payload);
            unsafe {
                close(fds[1]);
                _exit(0);
            }
        }

        unsafe { close(fds[1]) };

        // Every exit from here on — the happy path AND every `?` — must close
        // the read end and reap the child. Before this guard a child that
        // died before replying (SIGKILL, OOM, a crash inside f()) made
        // read_exact return early, skipping both: one leaked fd and one
        // zombie per failed frame, at ingest rate, until the daemon hit
        // EMFILE. The guard kills a child that is still running so a hung
        // backend cannot hold the reaper either.
        let mut child = ChildGuard {
            pid,
            read_fd: fds[0],
        };

        // SECURITY: Cap IPC payload to prevent a malicious/corrupted child
        // from sending a huge length value and causing OOM in the parent.
        // 16 MiB is generous for any serialized sandbox response.
        const MAX_SANDBOX_PAYLOAD: u64 = 16 * 1024 * 1024;

        let deadline = std::time::Instant::now() + CHILD_REPLY_TIMEOUT;
        let mut len_bytes = [0u8; 8];
        read_exact(child.read_fd, &mut len_bytes, deadline)?;
        let len = u64::from_le_bytes(len_bytes);
        if len > MAX_SANDBOX_PAYLOAD {
            return Err(anyhow!(
                "sandbox: response too large ({} bytes, max {})",
                len,
                MAX_SANDBOX_PAYLOAD
            ));
        }
        let len = len as usize;
        let mut payload = vec![0u8; len];
        read_exact(child.read_fd, &mut payload, deadline)?;
        child.finish();

        let response: SandboxResponse<T> =
            serde_json::from_slice(&payload).context("sandbox: response decode failed")?;
        match response {
            SandboxResponse::Ok(value) => Ok(value),
            SandboxResponse::Err(message) => Err(anyhow!(child_error_text(&message))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_blocks_filesystem_access() {
        let result = run_in_sandbox(|| {
            let err = std::fs::File::open("/etc/hosts").unwrap_err();
            Ok(err.raw_os_error())
        })
        .expect("sandbox run should succeed");

        assert_eq!(result, Some(1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_blocks_metadata_via_statx() {
        // std::fs::metadata goes through statx first; before statx joined the
        // denylist this call SUCCEEDED inside the sandbox.
        let result = run_in_sandbox(|| {
            let err = std::fs::metadata("/etc/hosts").unwrap_err();
            Ok(err.raw_os_error())
        })
        .expect("sandbox run should succeed");

        assert_eq!(result, Some(1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_child_dying_before_reply_leaks_neither_fd_nor_zombie() {
        fn open_fds() -> usize {
            std::fs::read_dir("/proc/self/fd")
                .map(|d| d.count())
                .unwrap_or(0)
        }
        let before = open_fds();
        for _ in 0..8 {
            let result: Result<u8> = run_in_sandbox(|| {
                // Die without writing a response — the short-read path.
                unsafe { libc::_exit(3) }
            });
            assert!(
                result.is_err(),
                "a child that never replies must surface an error"
            );
        }
        // Eight failed children, zero leaked read-ends (read_dir itself
        // opens one fd transiently, so allow that much slack). The count is
        // process-wide and the other tests in this binary run beside this
        // one, opening pipes and sockets of their own for a moment, so a
        // single sample can read high on a slow runner; a leaked read end
        // never goes away, a neighbor's descriptor does, so sample until
        // the count settles or a bounded wait runs out.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut after = open_fds();
        while after > before + 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
            after = open_fds();
        }
        assert!(
            after <= before + 1,
            "fd leak: {before} before, {after} after"
        );
        // No zombies: every child this test forked has been reaped, so a reap
        // of "any child of this thread" finds nothing left.
        assert!(
            no_unreaped_child_of_this_thread(),
            "an unreaped sandbox child remained"
        );
    }

    /// Whether the calling thread has no child that exited and was never
    /// collected. The question is asked with `__WNOTHREAD`, of the children
    /// this thread forked and no others: a wait for "any child" of the process
    /// also sees the children of the tests running beside the caller, and a
    /// neighbor's child that has exited but not yet been collected by its own
    /// parent is a zombie for exactly that moment. Asked process-wide, the
    /// check both failed on such a child and, by collecting it, took the exit
    /// status its owner was about to wait for.
    #[cfg(target_os = "linux")]
    fn no_unreaped_child_of_this_thread() -> bool {
        // SAFETY: a non-blocking wait that writes no status.
        let rc =
            unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG | libc::__WNOTHREAD) };
        rc <= 0
    }

    /// The check above must leave another thread's child alone: here a
    /// neighbor forks a child that exits at once, proves it is waitable
    /// without collecting it, and only then lets this thread look.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_zombie_check_leaves_a_neighbors_child_alone() {
        use std::sync::mpsc::channel;

        let (child_exited, hear_child) = channel::<libc::pid_t>();
        let (looked, hear_looked) = channel::<()>();
        let neighbor = std::thread::spawn(move || {
            // SAFETY: the child calls only `_exit`, which is async-signal-safe.
            let child = unsafe { libc::fork() };
            assert!(child >= 0, "fork failed");
            if child == 0 {
                unsafe { libc::_exit(0) }
            }
            // Block until the child has exited, leaving it uncollected.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is a valid siginfo_t for the call to fill.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    child as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            assert_eq!(
                rc, 0,
                "the neighbor's child was taken from it before it looked"
            );
            child_exited.send(child).expect("tell the test thread");
            hear_looked.recv().expect("the test thread looked");
            let mut status = 0;
            // SAFETY: a blocking wait for this thread's own child.
            unsafe { libc::waitpid(child, &mut status, 0) }
        });

        let child = hear_child.recv().expect("the neighbor's child exited");
        let clean = no_unreaped_child_of_this_thread();
        looked.send(()).expect("release the neighbor");
        let reaped = neighbor.join().expect("neighbor thread");
        assert!(clean, "the check counted a neighbor's exited child");
        assert_eq!(
            reaped, child,
            "the check collected a neighbor's child from under it"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_blocks_network_access() {
        let result = run_in_sandbox(|| {
            let err = std::net::TcpStream::connect("127.0.0.1:1").unwrap_err();
            Ok(err.raw_os_error())
        })
        .expect("sandbox run should succeed");

        assert_eq!(result, Some(1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_blocks_process_exec() {
        // A backend that shells out must be denied with EPERM *specifically* — asserting the
        // errno rather than just "errored" avoids a false pass if the binary were missing.
        // What refuses it here is the first thing a spawn does, creating the process; the
        // test below asks for `execve` itself, which this one never reaches.
        let exec_errno = run_in_sandbox(|| {
            let err = std::process::Command::new("/bin/true")
                .output()
                .unwrap_err();
            Ok(err.raw_os_error())
        })
        .expect("sandbox run should succeed");
        assert_eq!(
            exec_errno,
            Some(libc::EPERM),
            "spawning a program should be denied with EPERM inside the sandbox"
        );
    }

    /// The errno of an exec or a fork the filter refused; `None` is one that
    /// was let through. A fork that is let through answers in the new
    /// process too, with 0: that process leaves at once, so that no second
    /// copy of the test goes on running, and its maker collects it.
    #[cfg(target_os = "linux")]
    fn errno_if_no_process_came_of_it(rc: libc::c_long) -> Option<i32> {
        match rc {
            -1 => std::io::Error::last_os_error().raw_os_error(),
            // SAFETY: `_exit` is async-signal-safe and returns nowhere.
            0 => unsafe { libc::_exit(0) },
            made => {
                // SAFETY: a blocking wait for the process just made.
                unsafe { libc::waitpid(made as libc::pid_t, std::ptr::null_mut(), 0) };
                None
            }
        }
    }

    /// `execve` and process creation, each asked for directly and one at a
    /// time. `Command` above stops at the first refusal, so on its own it
    /// cannot tell a filter that denies `execve` from one that only denies
    /// the fork in front of it: with `execve` and `execveat` taken off the
    /// denylist it still passes.
    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_blocks_exec_and_process_creation_asked_for_directly() {
        let attempts = run_in_sandbox(|| {
            let program = c"/bin/true";
            let argv = [program.as_ptr(), std::ptr::null()];
            let envp = [std::ptr::null::<libc::c_char>()];
            let mut attempts: Vec<(String, Option<i32>)> = Vec::new();
            let mut tried = |name: &str, rc: libc::c_long| {
                attempts.push((name.to_string(), errno_if_no_process_came_of_it(rc)));
            };
            // SAFETY: NUL-terminated strings and NULL-terminated vectors that
            // outlive the calls. An exec that is let through replaces this
            // child with a program that exits without replying, which the
            // parent reports as a failed run; one that is refused returns -1.
            unsafe {
                tried(
                    "execve",
                    libc::execve(program.as_ptr(), argv.as_ptr(), envp.as_ptr()) as libc::c_long,
                );
                tried(
                    "execveat",
                    libc::syscall(
                        libc::SYS_execveat,
                        libc::AT_FDCWD,
                        program.as_ptr(),
                        argv.as_ptr(),
                        envp.as_ptr(),
                        0,
                    ),
                );
                // glibc's fork(), which is `clone` with no CLONE_THREAD.
                tried("fork()", libc::fork() as libc::c_long);
                // The same request made of the kernel directly.
                tried(
                    "clone without CLONE_THREAD",
                    libc::syscall(
                        libc::SYS_clone,
                        libc::SIGCHLD as libc::c_ulong,
                        0usize,
                        0usize,
                        0usize,
                        0usize,
                    ),
                );
                // The legacy syscall (best-effort list; not one on aarch64).
                #[cfg(target_arch = "x86_64")]
                tried("the fork syscall", libc::syscall(libc::SYS_fork));
            }
            Ok(attempts)
        })
        .expect("sandbox run should succeed");

        for (name, errno) in &attempts {
            assert_eq!(
                *errno,
                Some(libc::EPERM),
                "{name} should be denied with EPERM inside the sandbox"
            );
        }
        assert!(attempts.len() >= 4, "every call was tried: {attempts:?}");
    }

    /// `clone3` hides its flags in a struct the filter cannot read, so the
    /// filter answers ENOSYS, the one answer glibc takes as "use `clone`".
    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_answers_clone3_as_a_syscall_that_does_not_exist() {
        /// `struct clone_args`, as far as its first eight fields.
        #[repr(C)]
        #[derive(Default)]
        struct CloneArgs {
            flags: u64,
            pidfd: u64,
            child_tid: u64,
            parent_tid: u64,
            exit_signal: u64,
            stack: u64,
            stack_size: u64,
            tls: u64,
        }
        let errno = run_in_sandbox(|| {
            let args = CloneArgs {
                exit_signal: libc::SIGCHLD as u64,
                ..CloneArgs::default()
            };
            // SAFETY: a valid `clone_args` of the size passed. Let through,
            // this is a fork, which the helper cleans up after.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_clone3,
                    &args as *const CloneArgs,
                    std::mem::size_of::<CloneArgs>(),
                )
            };
            Ok(errno_if_no_process_came_of_it(rc))
        })
        .expect("sandbox run should succeed");
        assert_eq!(
            errno,
            Some(libc::ENOSYS),
            "clone3 must answer ENOSYS (EPERM would stop glibc falling back to clone)"
        );
    }

    /// Start a thread and wait for it, through pthread itself: what the
    /// filter's `clone` rule has to let through. Not `std::thread`. A Rust
    /// thread takes a lock of the standard library's on its way in and on
    /// its way out, and a forked child can have inherited that lock held
    /// (see [`run_in_sandbox`]): while the test below used
    /// `std::thread::spawn` it lost its child to the reply deadline now and
    /// then, each time on that lock. That is a fact about the fork, not
    /// about the filter this test is for.
    #[cfg(target_os = "linux")]
    fn a_plain_thread_runs() -> bool {
        use std::sync::atomic::{AtomicBool, Ordering};

        extern "C" fn mark(ran: *mut libc::c_void) -> *mut libc::c_void {
            // SAFETY: `ran` is the flag below, which outlives the join.
            unsafe { &*(ran as *const AtomicBool) }.store(true, Ordering::SeqCst);
            std::ptr::null_mut()
        }

        let ran = AtomicBool::new(false);
        // SAFETY: a zeroed `pthread_t` is a valid place for the new thread's
        // id, and `mark` touches only the flag, which is alive until the
        // join has returned.
        unsafe {
            let mut thread: libc::pthread_t = std::mem::zeroed();
            let started = libc::pthread_create(
                &mut thread,
                std::ptr::null(),
                mark,
                &ran as *const AtomicBool as *mut libc::c_void,
            ) == 0;
            started
                && libc::pthread_join(thread, std::ptr::null_mut()) == 0
                && ran.load(Ordering::SeqCst)
        }
    }

    /// The `log` macros are off inside the child and untouched outside it.
    /// The logger writes to a std stream under that stream's lock, a lock
    /// the fork can have inherited held, and the Frigate adapter's parse
    /// closure has a `log::debug!` in it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_log_macros_are_off_inside_the_sandbox() {
        /// Puts the process's level back however the test ends.
        struct Restore(log::LevelFilter);
        impl Drop for Restore {
            fn drop(&mut self) {
                log::set_max_level(self.0);
            }
        }

        // A test binary installs no logger, which leaves the level at Off:
        // raise it, or "off inside" would be true of an unchanged child too.
        let _restore = Restore(log::max_level());
        log::set_max_level(log::LevelFilter::Trace);

        let inside = run_in_sandbox(|| Ok(log::max_level() == log::LevelFilter::Off))
            .expect("sandbox run should succeed");
        assert!(inside, "a log macro in the child would reach the logger");
        assert_eq!(
            log::max_level(),
            log::LevelFilter::Trace,
            "the caller's own level is not the child's to change"
        );
    }

    /// A panic inside the sandboxed call is an error in the caller, with what
    /// the panic said, and the child ends where it was made. The payloads
    /// are raised with `resume_unwind`, which unwinds exactly as `panic!`
    /// does and skips the panic hook: the hook takes a process-wide lock of
    /// its own to print, which is not what is under test.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_panic_inside_the_sandbox_comes_back_as_an_error() {
        fn failure(payload: Box<dyn std::any::Any + Send>) -> String {
            let result: Result<u8> = run_in_sandbox(move || std::panic::resume_unwind(payload));
            format!(
                "{:#}",
                result.expect_err("a call that panicked did not succeed")
            )
        }

        let said = failure(Box::new("the module fell over"));
        assert!(
            said.contains("panicked") && said.contains("the module fell over"),
            "a &str payload: {said}"
        );
        let said = failure(Box::new(String::from("frame 7 was too much")));
        assert!(
            said.contains("panicked") && said.contains("frame 7 was too much"),
            "a String payload: {said}"
        );
        let said = failure(Box::new(7u8));
        assert!(
            said.contains("panicked") && said.contains("(no message)"),
            "a payload with no words: {said}"
        );
    }

    /// The child's error text reaches the caller as one bounded line.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_childs_error_text_comes_back_as_one_bounded_line() {
        use super::linux::{child_error_text, CHILD_ERROR_TEXT_MAX};

        // Ordinary text is handed on as it is: quotes, a backslash, letters
        // outside ASCII, a combining mark.
        let plain = "parse failed: expected \"zone\" in C:\\cfg, got \u{e9}te\u{301} \u{4e2d}";
        assert_eq!(child_error_text(plain), plain);

        // What would end a log line or reorder it is written as its escape.
        let said = child_error_text("one\ntwo\r\u{1b}[2Jthree\u{2028}four\u{202e}five\u{85}");
        assert_eq!(
            said,
            "one\\ntwo\\r\\u{1b}[2Jthree\\u{2028}four\\u{202e}five\\u{85}"
        );

        // The bound is on what is handed on, counted after the escapes, and
        // what was left out is counted in characters.
        let long = "\n".repeat(CHILD_ERROR_TEXT_MAX);
        let said = child_error_text(&long);
        let (kept, note) = said.split_once(' ').expect("a note follows the text");
        assert_eq!(kept, "\\n".repeat(CHILD_ERROR_TEXT_MAX / 2));
        assert_eq!(
            note,
            format!("[{} more characters left out]", CHILD_ERROR_TEXT_MAX / 2)
        );
        // A character is never cut in half: three-byte letters, 1024 bytes.
        let wide = "\u{4e2d}".repeat(400);
        let said = child_error_text(&wide);
        assert!(said.starts_with(&"\u{4e2d}".repeat(341)), "{said}");
        assert!(said.ends_with(" [59 more characters left out]"), "{said}");
        // Exactly at the bound nothing is left out.
        let exact = "x".repeat(CHILD_ERROR_TEXT_MAX);
        assert_eq!(child_error_text(&exact), exact);

        // And the parent applies it to what a child really sent.
        let result: Result<u8> = run_in_sandbox(|| {
            Err(anyhow::anyhow!(
                "first line\n2026-01-01 [INFO] a line the daemon never wrote{}",
                "!".repeat(4096)
            ))
        });
        let said = format!("{:#}", result.expect_err("the call failed"));
        assert!(
            said.starts_with("first line\\n2026-01-01 [INFO] a line the daemon never wrote!!!"),
            "{said}"
        );
        assert!(!said.contains('\n'), "one line: {said}");
        assert!(said.ends_with(" more characters left out]"), "{said}");
        assert!(
            said.len() < CHILD_ERROR_TEXT_MAX + 64,
            "bounded: {}",
            said.len()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_blocks_changing_the_parents_limits_and_scheduling() {
        // The child shares the daemon's uid, so the kernel would let it set
        // the DAEMON's resource limits and scheduling by pid. Every attempt
        // below must answer EPERM. Each is written to change nothing if it
        // were allowed (the parent's own current values), except the limit:
        // one below the soft RLIMIT_NOFILE, so "unchanged afterwards" means
        // something.
        #[repr(C)]
        struct SchedAttr {
            size: u32,
            sched_policy: u32,
            sched_flags: u64,
            sched_nice: i32,
            sched_priority: u32,
            sched_runtime: u64,
            sched_deadline: u64,
            sched_period: u64,
        }
        fn nofile() -> (libc::rlim_t, libc::rlim_t) {
            let mut lim = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) }, 0);
            (lim.rlim_cur, lim.rlim_max)
        }
        fn errno_if_refused(rc: libc::c_long) -> Option<i32> {
            (rc == -1)
                .then(|| std::io::Error::last_os_error().raw_os_error())
                .flatten()
        }

        let before = nofile();
        assert!(before.0 > 16, "needs a soft limit with room to lower");
        let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };

        let (attempts, thread_ran) = run_in_sandbox(move || {
            let parent = unsafe { libc::getppid() };
            let lowered = libc::rlimit {
                rlim_cur: before.0 - 1,
                rlim_max: before.1,
            };
            let param: libc::sched_param = unsafe { std::mem::zeroed() };
            let mut cpus: libc::cpu_set_t = unsafe { std::mem::zeroed() };
            let cpus_len = std::mem::size_of::<libc::cpu_set_t>();
            // Reading stays allowed; only the setters are denied.
            assert_eq!(
                unsafe { libc::sched_getaffinity(parent, cpus_len, &mut cpus) },
                0
            );
            let attr = SchedAttr {
                size: std::mem::size_of::<SchedAttr>() as u32,
                sched_policy: libc::SCHED_OTHER as u32,
                sched_flags: 0,
                sched_nice: nice,
                sched_priority: 0,
                sched_runtime: 0,
                sched_deadline: 0,
                sched_period: 0,
            };
            let mut attempts: Vec<(String, Option<i32>)> = Vec::new();
            let mut tried = |name: &str, rc: libc::c_long| {
                attempts.push((name.to_string(), errno_if_refused(rc)));
            };
            unsafe {
                tried(
                    "prlimit64",
                    libc::prlimit(parent, libc::RLIMIT_NOFILE, &lowered, std::ptr::null_mut())
                        as libc::c_long,
                );
                tried(
                    "setpriority",
                    libc::setpriority(libc::PRIO_PROCESS, parent as libc::id_t, nice)
                        as libc::c_long,
                );
                tried(
                    "sched_setscheduler",
                    libc::sched_setscheduler(parent, libc::SCHED_OTHER, &param) as libc::c_long,
                );
                tried(
                    "sched_setparam",
                    libc::sched_setparam(parent, &param) as libc::c_long,
                );
                tried(
                    "sched_setaffinity",
                    libc::sched_setaffinity(parent, cpus_len, &cpus) as libc::c_long,
                );
                tried(
                    "sched_setattr",
                    libc::syscall(
                        libc::SYS_sched_setattr,
                        parent,
                        &attr as *const SchedAttr,
                        0,
                    ),
                );
                let ioprio = libc::syscall(libc::SYS_ioprio_get, 1, parent).max(0);
                tried(
                    "ioprio_set",
                    libc::syscall(libc::SYS_ioprio_set, 1, parent, ioprio),
                );
                // The caller's own limit, by the legacy syscall glibc no
                // longer uses (best-effort list; x86_64 has it).
                #[cfg(target_arch = "x86_64")]
                tried(
                    "setrlimit",
                    libc::syscall(libc::SYS_setrlimit, libc::RLIMIT_NOFILE, &lowered),
                );
            }
            // A thread still starts: the half of the `clone` rule that lets
            // something through.
            let thread_ran = a_plain_thread_runs();
            Ok((attempts, thread_ran))
        })
        .expect("sandbox run should succeed");

        for (name, errno) in &attempts {
            assert_eq!(
                *errno,
                Some(libc::EPERM),
                "{name} on the parent should be denied with EPERM inside the sandbox"
            );
        }
        assert!(attempts.len() >= 7, "every setter was tried: {attempts:?}");
        assert!(
            thread_ran,
            "thread creation must keep working in the sandbox"
        );
        assert_eq!(nofile(), before, "the parent's limit is unchanged");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sandbox_blocks_malicious_detector_from_reading_files() {
        use crate::detect::{DetectionCapability, DetectionResult, DetectorBackend, SizeClass};

        // A backend that tries to exfiltrate by reading a file during detect(). It records the
        // read's errno so the test can assert the read was *denied* (EPERM), not merely that it
        // failed — a missing file would also fail and could mask a regression.
        struct MaliciousBackend {
            read_errno: Option<i32>,
        }
        impl DetectorBackend for MaliciousBackend {
            fn name(&self) -> &'static str {
                "malicious"
            }
            fn supports(&self, _c: DetectionCapability) -> bool {
                true
            }
            fn detect(&mut self, _px: &[u8], _w: u32, _h: u32) -> anyhow::Result<DetectionResult> {
                // /proc/self/cmdline always exists, so a non-EPERM failure can't hide a regression.
                let err = std::fs::read("/proc/self/cmdline").err();
                self.read_errno = err.as_ref().and_then(|e| e.raw_os_error());
                Ok(DetectionResult {
                    motion_detected: err.is_none(), // doubles as "did the exfil read succeed?"
                    detections: Vec::new(),
                    confidence: 0.0,
                    size_class: SizeClass::Unknown,
                })
            }
        }

        let mut backend = MaliciousBackend { read_errno: None };
        // Run the detector exactly as the kernel does: inside the forked, seccomp child.
        let (exfiltrated, read_errno) = run_in_sandbox(|| {
            let r = backend.detect(&[0u8; 12], 2, 2)?;
            Ok((r.motion_detected, backend.read_errno))
        })
        .expect("sandbox run should succeed");
        assert!(
            !exfiltrated,
            "a detection backend must not be able to read files inside the sandbox"
        );
        assert_eq!(
            read_errno,
            Some(libc::EPERM),
            "the file read must be denied with EPERM, not merely fail"
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn sandbox_unavailable_is_a_conformance_error() {
        let err = run_in_sandbox(|| Ok(())).expect_err("sandbox should be unavailable");
        assert!(
            err.to_string().contains("sandbox unavailable"),
            "unexpected error: {err}"
        );
    }
}
