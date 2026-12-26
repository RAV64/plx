//! A pane's program on a pseudoterminal.
//!
//! The master is non-blocking and read in budgets by the reactor. The child
//! runs in its own session with the slave as its controlling terminal, and
//! is reaped by the daemon after an exit notification (pidfd on Linux,
//! SIGCHLD on macOS).

use std::ffi::OsString;
use std::io;
use std::num::NonZeroU8;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use plx_bug::OrBug as _;
use plx_core::event::ExitStatus;
use plx_emulator::GridSize;
use rustix::io::Errno;
#[cfg(target_os = "linux")]
use rustix::process::PidfdFlags;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};
use rustix::pty::OpenptFlags;
use rustix::termios::Winsize;

/// What a pane runs.
#[derive(Debug, PartialEq, Eq)]
pub struct Program {
    pub path: OsString,
    pub args: Vec<OsString>,
}

/// Why a program could not be started.
#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    #[error("opening a pseudoterminal: {0}")]
    Pty(Errno),
    #[error("starting the program: {0}")]
    Start(io::Error),
    #[cfg(target_os = "linux")]
    #[error("watching the program: {0}")]
    Pidfd(Errno),
}

/// What a read of the master found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Read {
    Data(usize),
    /// Nothing now; readiness comes later.
    Empty,
    /// The slave side closed: every process holding it is gone.
    Closed,
}

/// A running program and its terminal.
#[derive(Debug)]
pub struct Pty {
    master: OwnedFd,
    pid: Pid,
    #[cfg(target_os = "linux")]
    pidfd: OwnedFd,
}

const fn winsize(size: GridSize) -> Winsize {
    Winsize {
        ws_row: size.rows().get(),
        ws_col: size.cols().get(),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn open_pair(size: GridSize) -> Result<(OwnedFd, OwnedFd), Errno> {
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;
    #[cfg(target_os = "linux")]
    let flags = flags | OpenptFlags::CLOEXEC;
    let master = rustix::pty::openpt(flags)?;
    #[cfg(target_os = "macos")]
    rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;
    rustix::pty::grantpt(&master)?;
    rustix::pty::unlockpt(&master)?;
    #[cfg(target_os = "linux")]
    let slave = {
        rustix::termios::tcsetwinsize(&master, winsize(size))?;
        rustix::pty::ioctl_tiocgptpeer(&master, flags)?
    };
    #[cfg(target_os = "macos")]
    let slave = {
        use rustix::fs::{Mode, OFlags};

        let name = rustix::pty::ptsname(&master, Vec::new())?;
        rustix::fs::open(
            name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?
    };
    #[cfg(target_os = "macos")]
    rustix::termios::tcsetwinsize(&slave, winsize(size))?;
    Ok((master, slave))
}

#[cfg(target_os = "linux")]
fn working_directory(pid: Pid) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/{}/cwd", pid.as_raw_nonzero()))
}

#[cfg(target_os = "macos")]
fn working_directory(pid: Pid) -> Option<PathBuf> {
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStringExt as _;

    let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
    let Ok(size) = i32::try_from(size_of::<libc::proc_vnodepathinfo>()) else {
        return None;
    };
    // SAFETY: proc_pidinfo writes at most size bytes into info, whose
    // storage is aligned and big enough for PROC_PIDVNODEPATHINFO.
    #[expect(unsafe_code, reason = "querying a Darwin process's working directory")]
    let written = unsafe {
        libc::proc_pidinfo(
            pid.as_raw_nonzero().get(),
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: Darwin reported writing the entire C structure, which holds
    // only integers and arrays.
    #[expect(unsafe_code, reason = "reading the completed proc_pidinfo result")]
    let info = unsafe { info.assume_init() };
    let path: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .into_iter()
        .flatten()
        .take_while(|&byte| byte != 0)
        .map(i8::cast_unsigned)
        .collect();
    (!path.is_empty()).then(|| PathBuf::from(OsString::from_vec(path)))
}

impl Pty {
    /// Starts `program` on a new pseudoterminal of `size`.
    ///
    /// # Errors
    ///
    /// When the terminal cannot be made or the program cannot start.
    pub fn spawn(
        program: &Program,
        size: GridSize,
        env: &[(&str, &str)],
        cwd: Option<&Path>,
    ) -> Result<Self, SpawnError> {
        let (master, slave) = open_pair(size).map_err(SpawnError::Pty)?;
        rustix::io::ioctl_fionbio(&master, true).map_err(SpawnError::Pty)?;
        let stdio = |fd: &OwnedFd| fd.try_clone().map(Stdio::from).map_err(SpawnError::Start);
        let mut command = Command::new(&program.path);
        command
            .args(&program.args)
            .envs(env.iter().copied())
            .stdin(stdio(&slave)?)
            .stdout(stdio(&slave)?)
            .stderr(stdio(&slave)?);
        if let Some(dir) = cwd {
            command.current_dir(dir);
        }
        // SAFETY: the closure runs in the child between fork and exec and
        // only makes system calls (setsid, ioctl, sched_getattr and
        // sched_setattr), which are async-signal-safe; it allocates nothing
        // (an `io::Error` from an errno is a plain value) and touches no
        // locks.
        #[expect(
            unsafe_code,
            reason = "pre_exec: the child's session and controlling terminal"
        )]
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;
                // The daemon's short slice is for its own latency, not the
                // program's (crate::sched).
                #[cfg(target_os = "linux")]
                match crate::sched::reset() {
                    // Not worth failing the program over: it runs with the
                    // daemon's slice then.
                    Ok(()) | Err(_) => {}
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(SpawnError::Start)?;
        drop(slave);
        let pid = Pid::from_child(&child);
        #[cfg(target_os = "linux")]
        let pidfd = match rustix::process::pidfd_open(pid, PidfdFlags::NONBLOCK) {
            Ok(fd) => fd,
            Err(error) => {
                terminate_unregistered(pid);
                return Err(SpawnError::Pidfd(error));
            }
        };
        Ok(Self {
            master,
            pid,
            #[cfg(target_os = "linux")]
            pidfd,
        })
    }

    #[must_use]
    pub const fn pid(&self) -> Pid {
        self.pid
    }

    /// The master's fd, to register with the reactor.
    #[must_use]
    pub fn master_fd(&self) -> RawFd {
        self.master.as_raw_fd()
    }

    /// The directory the program in the foreground of the terminal works in
    /// (a command the shell runs, or the shell itself), else the program
    /// this terminal started with; `None` when neither can be read (gone,
    /// or not ours to read), which a program that just exited can be.
    #[must_use]
    pub fn working_directory_or_none(&self) -> Option<PathBuf> {
        // The foreground group's leader first, then the program; either may
        // be gone (or have no group, when the terminal is hung up), which is
        // what the `None` is for.
        [rustix::termios::tcgetpgrp(&self.master), Ok(self.pid)]
            .into_iter()
            .flatten()
            .find_map(|pid| working_directory(pid).into_iter().next())
    }

    /// The master, to wait on outside a reactor (benchmarks).
    #[must_use]
    pub fn master(&self) -> BorrowedFd<'_> {
        self.master.as_fd()
    }

    /// The pidfd, readable once the program exits.
    #[must_use]
    #[cfg(target_os = "linux")]
    pub fn pidfd(&self) -> RawFd {
        self.pidfd.as_raw_fd()
    }

    /// Reads what the program wrote, up to `buf.len()` bytes.
    ///
    /// # Errors
    ///
    /// When the read fails other than by having nothing or by hang-up.
    pub fn read(&self, buf: &mut [u8]) -> Result<Read, Errno> {
        match rustix::io::read(&self.master, buf) {
            // Linux reports the slave's last close as EIO.
            Ok(0) | Err(Errno::IO) => Ok(Read::Closed),
            Ok(n) => Ok(Read::Data(n)),
            Err(Errno::AGAIN | Errno::INTR) => Ok(Read::Empty),
            Err(errno) => Err(errno),
        }
    }

    /// Writes as much of `bytes` as the terminal takes now.
    ///
    /// # Errors
    ///
    /// When the write fails other than by the terminal being full.
    pub fn write(&self, bytes: &[u8]) -> Result<usize, Errno> {
        match rustix::io::write(&self.master, bytes) {
            Ok(n) => Ok(n),
            Err(Errno::AGAIN | Errno::INTR) => Ok(0),
            Err(errno) => Err(errno),
        }
    }

    /// Resizes the terminal; the kernel signals the program (SIGWINCH).
    ///
    /// # Errors
    ///
    /// When the ioctl fails.
    pub fn resize(&self, size: GridSize) -> Result<(), Errno> {
        rustix::termios::tcsetwinsize(&self.master, winsize(size))
    }

    /// Hangs up the program's process group (it leads its own session).
    ///
    /// # Errors
    ///
    /// When the signal cannot be sent (it may be gone already: ESRCH).
    pub fn hang_up(&self) -> Result<(), Errno> {
        rustix::process::kill_process_group(self.pid, Signal::HUP)
    }

    /// Kills the program's process group, after a hang-up was ignored.
    ///
    /// # Errors
    ///
    /// As [`Pty::hang_up`].
    pub fn kill(&self) -> Result<(), Errno> {
        rustix::process::kill_process_group(self.pid, Signal::KILL)
    }

    /// Kills and reaps a program that could not be registered with the reactor.
    pub(crate) fn abort_spawn(&self) {
        terminate_unregistered(self.pid);
    }

    /// The program's exit, or `None` while it runs.
    ///
    /// # Errors
    ///
    /// When `waitid` fails.
    pub fn exit_status_or_none(&self) -> Result<Option<ExitStatus>, Errno> {
        let status = loop {
            #[cfg(target_os = "linux")]
            let id = WaitId::PidFd(self.pidfd.as_fd());
            #[cfg(target_os = "macos")]
            let id = WaitId::Pid(self.pid);
            match rustix::process::waitid(id, WaitIdOptions::EXITED | WaitIdOptions::NOHANG) {
                Err(Errno::INTR) => {}
                result => break result?,
            }
        };
        Ok(status.map(
            |status| match (status.exit_status(), status.terminating_signal()) {
                (Some(code), _) => ExitStatus::Code(
                    u8::try_from(code & 0xFF).or_bug("an exit code is masked to a byte"),
                ),
                (None, Some(signal)) => ExitStatus::Signal(
                    u8::try_from(signal)
                        .map_or(None, NonZeroU8::new)
                        .or_bug("the kernel reports signals 1 to 64"),
                ),
                (None, None) => plx_bug::bug!("waiting for an exit reports an exit or a signal"),
            },
        ))
    }
}

fn terminate_unregistered(pid: Pid) {
    if let Err(error) = rustix::process::kill_process_group(pid, Signal::KILL)
        && error != Errno::SRCH
    {
        tracing::warn!(?pid, %error, "killing an unregistered pane");
        return;
    }
    loop {
        match rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty()) {
            Ok(_) => return,
            Err(Errno::INTR) => {}
            Err(error) => {
                tracing::warn!(?pid, %error, "collecting an unregistered pane's exit");
                return;
            }
        }
    }
}
