//! Working with pseudo-terminals

use crate::{Child, CommandBuilder, MasterPty, PtyPair, PtySize, PtySystem, SlavePty};
use anyhow::{bail, Error};
use filedescriptor::FileDescriptor;
use libc::{self, winsize};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::{io, mem, ptr};

pub use std::os::unix::io::RawFd;

#[derive(Default)]
pub struct UnixPtySystem {}

fn openpty(size: PtySize) -> anyhow::Result<(UnixMasterPty, UnixSlavePty)> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;

    let mut size = winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.pixel_width,
        ws_ypixel: size.pixel_height,
    };

    let result = unsafe {
        // BSDish systems may require mut pointers to some args
        #[allow(clippy::unnecessary_mut_passed)]
        libc::openpty(
            &mut master,
            &mut slave,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut size,
        )
    };

    if result != 0 {
        bail!("failed to openpty: {:?}", io::Error::last_os_error());
    }

    let tty_name = tty_name(slave);

    let master = UnixMasterPty {
        fd: PtyFd(unsafe { FileDescriptor::from_raw_fd(master) }),
        took_writer: RefCell::new(false),
        tty_name,
    };
    let slave = UnixSlavePty {
        fd: PtyFd(unsafe { FileDescriptor::from_raw_fd(slave) }),
    };

    // Ensure that these descriptors will get closed when we execute
    // the child process.  This is done after constructing the Pty
    // instances so that we ensure that the Ptys get drop()'d if
    // the cloexec() functions fail (unlikely!).
    cloexec(master.fd.as_raw_fd())?;
    cloexec(slave.fd.as_raw_fd())?;

    Ok((master, slave))
}

impl PtySystem for UnixPtySystem {
    fn openpty(&self, size: PtySize) -> anyhow::Result<PtyPair> {
        let (master, slave) = openpty(size)?;
        Ok(PtyPair {
            master: Box::new(master),
            slave: Box::new(slave),
        })
    }
}

struct PtyFd(pub FileDescriptor);
impl std::ops::Deref for PtyFd {
    type Target = FileDescriptor;
    fn deref(&self) -> &FileDescriptor {
        &self.0
    }
}
impl std::ops::DerefMut for PtyFd {
    fn deref_mut(&mut self) -> &mut FileDescriptor {
        &mut self.0
    }
}

impl Read for PtyFd {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, io::Error> {
        match self.0.read(buf) {
            Err(ref e) if e.raw_os_error() == Some(libc::EIO) => {
                // EIO indicates that the slave pty has been closed.
                // Treat this as EOF so that std::io::Read::read_to_string
                // and similar functions gracefully terminate when they
                // encounter this condition
                Ok(0)
            }
            x => x,
        }
    }
}

fn tty_name(fd: RawFd) -> Option<PathBuf> {
    let mut buf = vec![0 as std::ffi::c_char; 128];

    loop {
        let res = unsafe { libc::ttyname_r(fd, buf.as_mut_ptr(), buf.len()) };

        if res == libc::ERANGE {
            if buf.len() > 64 * 1024 {
                // on macOS, if the buf is "too big", ttyname_r can
                // return ERANGE, even though that is supposed to
                // indicate buf is "too small".
                return None;
            }
            buf.resize(buf.len() * 2, 0 as std::ffi::c_char);
            continue;
        }

        return if res == 0 {
            let cstr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
            let osstr = OsStr::from_bytes(cstr.to_bytes());
            Some(PathBuf::from(osstr))
        } else {
            None
        };
    }
}

/// On Big Sur, Cocoa leaks various file descriptors to child processes,
/// so we need to make a pass through the open descriptors beyond just the
/// stdio descriptors and close them all out.
/// This is approximately equivalent to the darwin `posix_spawnattr_setflags`
/// option POSIX_SPAWN_CLOEXEC_DEFAULT which is used as a bit of a cheat
/// on macOS.
/// On Linux, gnome/mutter leak shell extension fds to wezterm too, so we
/// also need to make an effort to clean up the mess.
///
/// This function enumerates the open filedescriptors in the current process
/// and then will forcibly call close(2) on each open fd that is numbered
/// 3 or higher, effectively closing all descriptors except for the stdio
/// streams.
///
/// The implementation of this function relies on `/dev/fd` being available
/// to provide the list of open fds.  Any errors in enumerating or closing
/// the fds are silently ignored.
pub fn close_random_fds() {
    // FreeBSD, macOS and presumably other BSDish systems have /dev/fd as
    // a directory listing the current fd numbers for the process.
    //
    // On Linux, /dev/fd is a symlink to /proc/self/fd
    if let Ok(dir) = std::fs::read_dir("/dev/fd") {
        let mut fds = vec![];
        for entry in dir {
            if let Some(num) = entry
                .ok()
                .map(|e| e.file_name())
                .and_then(|s| s.into_string().ok())
                .and_then(|n| n.parse::<libc::c_int>().ok())
            {
                if num > 2 {
                    fds.push(num);
                }
            }
        }
        for fd in fds {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

impl PtyFd {
    fn resize(&self, size: PtySize) -> Result<(), Error> {
        let ws_size = winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: size.pixel_width,
            ws_ypixel: size.pixel_height,
        };

        if unsafe {
            libc::ioctl(
                self.0.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                &ws_size as *const _,
            )
        } != 0
        {
            bail!(
                "failed to ioctl(TIOCSWINSZ): {:?}",
                io::Error::last_os_error()
            );
        }

        Ok(())
    }

    fn get_size(&self) -> Result<PtySize, Error> {
        let mut size: winsize = unsafe { mem::zeroed() };
        if unsafe {
            libc::ioctl(
                self.0.as_raw_fd(),
                libc::TIOCGWINSZ as _,
                &mut size as *mut _,
            )
        } != 0
        {
            bail!(
                "failed to ioctl(TIOCGWINSZ): {:?}",
                io::Error::last_os_error()
            );
        }
        Ok(PtySize {
            rows: size.ws_row,
            cols: size.ws_col,
            pixel_width: size.ws_xpixel,
            pixel_height: size.ws_ypixel,
        })
    }

    fn spawn_command(
        &self,
        builder: CommandBuilder,
    ) -> anyhow::Result<Box<dyn Child + Send + Sync>> {
        // posix_spawn has no way to set a umask in the child, so only callers
        // that ask for one take the fork path below on glibc Linux.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if builder.umask.is_none() {
            return Ok(Box::new(self.posix_spawn(&builder)?));
        }

        let configured_umask = builder.umask;

        let mut cmd = builder.as_command()?;
        let controlling_tty = builder.get_controlling_tty();

        unsafe {
            cmd.stdin(self.as_stdio()?)
                .stdout(self.as_stdio()?)
                .stderr(self.as_stdio()?)
                .pre_exec(move || {
                    // Clean up a few things before we exec the program
                    // Clear out any potentially problematic signal
                    // dispositions that we might have inherited
                    for signo in &[
                        libc::SIGCHLD,
                        libc::SIGHUP,
                        libc::SIGINT,
                        libc::SIGQUIT,
                        libc::SIGTERM,
                        libc::SIGALRM,
                    ] {
                        libc::signal(*signo, libc::SIG_DFL);
                    }

                    let empty_set: libc::sigset_t = std::mem::zeroed();
                    libc::sigprocmask(libc::SIG_SETMASK, &empty_set, std::ptr::null_mut());

                    // Establish ourselves as a session leader.
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }

                    // Clippy wants us to explicitly cast TIOCSCTTY using
                    // type::from(), but the size and potentially signedness
                    // are system dependent, which is why we're using `as _`.
                    // Suppress this lint for this section of code.
                    #[allow(clippy::cast_lossless)]
                    if controlling_tty {
                        // Set the pty as the controlling terminal.
                        // Failure to do this means that delivery of
                        // SIGWINCH won't happen when we resize the
                        // terminal, among other undesirable effects.
                        if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                    }

                    close_random_fds();

                    if let Some(mask) = configured_umask {
                        libc::umask(mask);
                    }

                    Ok(())
                })
        };

        let mut child = cmd.spawn()?;

        // Ensure that we close out the slave fds that Child retains;
        // they are not what we need (we need the master side to reference
        // them) and won't work in the usual way anyway.
        // In practice these are None, but it seems best to be move them
        // out in case the behavior of Command changes in the future.
        child.stdin.take();
        child.stdout.take();
        child.stderr.take();

        Ok(Box::new(child))
    }

    /// Start `builder`'s program on this pty with `posix_spawn` instead of
    /// `fork`, doing the same setup as the `pre_exec` hook above.
    ///
    /// Why: `fork` copies the parent's page tables and takes a reference on
    /// every swapped-out page, and the child undoes all of it at exec. A
    /// `pre_exec` hook forces std onto that path. In a long-running server
    /// holding ~7 GiB (resident plus swapped) each fork measured ~165 ms of
    /// kernel CPU, with the parent's memory map locked for 30-60 ms of it;
    /// glibc's posix_spawn uses CLONE_VM|CLONE_VFORK, copies nothing, and
    /// takes ~0.4 ms at any size.
    ///
    /// How each step of the hook maps onto posix_spawn:
    /// - signal reset: POSIX_SPAWN_SETSIGDEF for the hook's six signals plus
    ///   SIGPIPE (std's fork path resets SIGPIPE too); an empty signal mask.
    /// - `setsid`: POSIX_SPAWN_SETSID. glibc applies it before file actions.
    /// - TIOCSCTTY: a session leader with no controlling terminal that opens
    ///   a tty without O_NOCTTY acquires it as its controlling terminal, so
    ///   we open the slave by name onto fd 0 *after* setsid has run.
    /// - `close_random_fds`: addclosefrom_np(3), after stdio is in place.
    ///
    /// Needs glibc 2.34 for addclosefrom_np; release builds target 2.35+.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn posix_spawn(&self, builder: &CommandBuilder) -> anyhow::Result<SpawnedChild> {
        use anyhow::Context;
        use std::ffi::{CString, OsString};

        let cmd = builder.as_command()?;
        let cstr = |s: &OsStr| CString::new(s.as_bytes()).context("argument contains a NUL byte");
        let program = cstr(cmd.get_program())?;
        let mut argv = vec![cstr(&builder.argv0())?];
        for arg in cmd.get_args() {
            argv.push(cstr(arg)?);
        }
        // as_command clears the environment and then sets every variable the
        // child gets, so get_envs is the child's whole environment.
        let mut envp = vec![];
        for (key, value) in cmd.get_envs() {
            if let Some(value) = value {
                let mut pair = OsString::from(key);
                pair.push("=");
                pair.push(value);
                envp.push(cstr(&pair)?);
            }
        }
        let cwd = cstr(cmd.get_current_dir().unwrap_or("/".as_ref()).as_os_str())?;
        let mut tty = [0 as libc::c_char; 256];
        check(unsafe { libc::ttyname_r(self.0.as_raw_fd(), tty.as_mut_ptr(), tty.len()) })
            .context("ttyname_r on the pty slave")?;

        let argv_ptrs = null_terminated(&argv);
        let envp_ptrs = null_terminated(&envp);
        let mut actions: libc::posix_spawn_file_actions_t = unsafe { mem::zeroed() };
        let mut attr: libc::posix_spawnattr_t = unsafe { mem::zeroed() };
        let mut pid: libc::pid_t = 0;
        unsafe {
            check(libc::posix_spawn_file_actions_init(&mut actions))?;
            check(libc::posix_spawnattr_init(&mut attr))?;
            let result = (|| -> io::Result<()> {
                check(libc::posix_spawn_file_actions_addchdir_np(
                    &mut actions,
                    cwd.as_ptr(),
                ))?;
                if builder.get_controlling_tty() {
                    check(libc::posix_spawn_file_actions_addopen(
                        &mut actions,
                        0,
                        tty.as_ptr(),
                        libc::O_RDWR,
                        0,
                    ))?;
                } else {
                    check(libc::posix_spawn_file_actions_adddup2(
                        &mut actions,
                        self.0.as_raw_fd(),
                        0,
                    ))?;
                }
                check(libc::posix_spawn_file_actions_adddup2(&mut actions, 0, 1))?;
                check(libc::posix_spawn_file_actions_adddup2(&mut actions, 0, 2))?;
                check(libc::posix_spawn_file_actions_addclosefrom_np(
                    &mut actions,
                    3,
                ))?;

                let mut empty: libc::sigset_t = mem::zeroed();
                libc::sigemptyset(&mut empty);
                check(libc::posix_spawnattr_setsigmask(&mut attr, &empty))?;
                let mut reset: libc::sigset_t = mem::zeroed();
                libc::sigemptyset(&mut reset);
                for signo in [
                    libc::SIGCHLD,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGALRM,
                    libc::SIGPIPE,
                ] {
                    libc::sigaddset(&mut reset, signo);
                }
                check(libc::posix_spawnattr_setsigdefault(&mut attr, &reset))?;
                let flags = libc::POSIX_SPAWN_SETSID
                    | libc::POSIX_SPAWN_SETSIGMASK as libc::c_short
                    | libc::POSIX_SPAWN_SETSIGDEF as libc::c_short;
                check(libc::posix_spawnattr_setflags(&mut attr, flags))?;

                // glibc reports exec failures (ENOENT, EACCES, ...) as the
                // return value here, not through a child that exits 127.
                check(libc::posix_spawn(
                    &mut pid,
                    program.as_ptr(),
                    &actions,
                    &attr,
                    argv_ptrs.as_ptr(),
                    envp_ptrs.as_ptr(),
                ))
            })();
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attr);
            result.with_context(|| format!("posix_spawn {:?}", cmd.get_program()))?;
        }
        Ok(SpawnedChild { pid, status: None })
    }
}

/// posix_spawn functions return the error number instead of setting errno.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn check(rc: libc::c_int) -> io::Result<()> {
    match rc {
        0 => Ok(()),
        errno => Err(io::Error::from_raw_os_error(errno)),
    }
}

/// The `char *const[]` posix_spawn wants. `strings` must outlive the result.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn null_terminated(strings: &[std::ffi::CString]) -> Vec<*mut libc::c_char> {
    let mut ptrs: Vec<_> = strings.iter().map(|s| s.as_ptr() as *mut _).collect();
    ptrs.push(ptr::null_mut());
    ptrs
}

/// A child started by `PtyFd::posix_spawn`. `std::process::Child` can't wrap
/// a PID we spawned ourselves, so this reaps with `waitpid` and keeps the
/// status, as std does: after the first reap the PID may belong to someone
/// else, so it's never waited on or signalled again.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[derive(Debug)]
struct SpawnedChild {
    pid: libc::pid_t,
    status: Option<crate::ExitStatus>,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl SpawnedChild {
    fn reap(&mut self, flags: libc::c_int) -> io::Result<Option<crate::ExitStatus>> {
        use std::os::unix::process::ExitStatusExt;
        if self.status.is_none() {
            let mut raw = 0;
            let reaped = loop {
                match unsafe { libc::waitpid(self.pid, &mut raw, flags) } {
                    -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
                    -1 => return Err(io::Error::last_os_error()),
                    reaped => break reaped,
                }
            };
            // 0 only comes back with WNOHANG: still running.
            if reaped != 0 {
                self.status = Some(std::process::ExitStatus::from_raw(raw).into());
            }
        }
        Ok(self.status.clone())
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl Child for SpawnedChild {
    fn try_wait(&mut self) -> io::Result<Option<crate::ExitStatus>> {
        self.reap(libc::WNOHANG)
    }

    fn wait(&mut self) -> io::Result<crate::ExitStatus> {
        Ok(self.reap(0)?.expect("a blocking waitpid always reaps"))
    }

    fn process_id(&self) -> Option<u32> {
        Some(self.pid as u32)
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl crate::ChildKiller for SpawnedChild {
    fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() || crate::hang_up(self)? {
            return Ok(());
        }
        if unsafe { libc::kill(self.pid, libc::SIGKILL) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn crate::ChildKiller + Send + Sync> {
        Box::new(crate::ProcessSignaller {
            pid: Some(self.pid as u32),
        })
    }
}

/// Represents the master end of a pty.
/// The file descriptor will be closed when the Pty is dropped.
struct UnixMasterPty {
    fd: PtyFd,
    took_writer: RefCell<bool>,
    tty_name: Option<PathBuf>,
}

/// Represents the slave end of a pty.
/// The file descriptor will be closed when the Pty is dropped.
struct UnixSlavePty {
    fd: PtyFd,
}

/// Helper function to set the close-on-exec flag for a raw descriptor
fn cloexec(fd: RawFd) -> Result<(), Error> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        bail!(
            "fcntl to read flags failed: {:?}",
            io::Error::last_os_error()
        );
    }
    let result = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if result == -1 {
        bail!(
            "fcntl to set CLOEXEC failed: {:?}",
            io::Error::last_os_error()
        );
    }
    Ok(())
}

impl SlavePty for UnixSlavePty {
    fn spawn_command(
        &self,
        builder: CommandBuilder,
    ) -> Result<Box<dyn Child + Send + Sync>, Error> {
        self.fd.spawn_command(builder)
    }
}

impl MasterPty for UnixMasterPty {
    fn resize(&self, size: PtySize) -> Result<(), Error> {
        self.fd.resize(size)
    }

    fn get_size(&self) -> Result<PtySize, Error> {
        self.fd.get_size()
    }

    fn try_clone_reader(&self) -> Result<Box<dyn Read + Send>, Error> {
        let fd = PtyFd(self.fd.try_clone()?);
        Ok(Box::new(fd))
    }

    fn take_writer(&self) -> Result<Box<dyn Write + Send>, Error> {
        if *self.took_writer.borrow() {
            anyhow::bail!("cannot take writer more than once");
        }
        *self.took_writer.borrow_mut() = true;
        let fd = PtyFd(self.fd.try_clone()?);
        Ok(Box::new(UnixMasterWriter { fd }))
    }

    fn as_raw_fd(&self) -> Option<RawFd> {
        Some(self.fd.0.as_raw_fd())
    }

    fn tty_name(&self) -> Option<PathBuf> {
        self.tty_name.clone()
    }

    fn process_group_leader(&self) -> Option<libc::pid_t> {
        match unsafe { libc::tcgetpgrp(self.fd.0.as_raw_fd()) } {
            pid if pid > 0 => Some(pid),
            _ => None,
        }
    }

    fn get_termios(&self) -> Option<nix::sys::termios::Termios> {
        nix::sys::termios::tcgetattr(self.fd.0.as_fd()).ok()
    }
}

/// Represents the master end of a pty.
/// EOT will be sent, and then the file descriptor will be closed when
/// the Pty is dropped.
struct UnixMasterWriter {
    fd: PtyFd,
}

impl Drop for UnixMasterWriter {
    fn drop(&mut self) {
        let mut t: libc::termios = unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
        if unsafe { libc::tcgetattr(self.fd.0.as_raw_fd(), &mut t) } == 0 {
            // EOF is only interpreted after a newline, so if it is set,
            // we send a newline followed by EOF.
            let eot = t.c_cc[libc::VEOF];
            if eot != 0 {
                let _ = self.fd.0.write_all(&[b'\n', eot]);
            }
        }
    }
}

impl Write for UnixMasterWriter {
    fn write(&mut self, buf: &[u8]) -> Result<usize, io::Error> {
        self.fd.write(buf)
    }
    fn flush(&mut self) -> Result<(), io::Error> {
        self.fd.flush()
    }
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use crate::{native_pty_system, CommandBuilder, PtySize};
    use std::io::Read;

    /// The posix_spawn path must give the child what the fork path's
    /// `pre_exec` hook did: its own session, the pty as its controlling
    /// terminal, the requested cwd and env, no stray inherited fds, and a
    /// real exit status.
    #[test]
    fn posix_spawn_child_matches_fork_path_setup() {
        // A non-CLOEXEC fd at a number sh won't use for itself; the
        // closefrom action has to keep it out of the child.
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        assert_eq!(unsafe { libc::dup2(pipe[0], 200) }, 200);

        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut cmd = CommandBuilder::new("sh");
        // /proc/PID/stat fields 6 and 7 are the session id and tty_nr.
        cmd.arg("-c");
        cmd.arg(
            r#"set -- $(cat /proc/$$/stat); fds=$(ls /proc/$$/fd | tr '\n' ,)
               echo "sid=$6 tty=$7 cwd=$(pwd) foo=$FOO fds=$fds"; exit 7"#,
        );
        cmd.cwd("/tmp");
        cmd.env("FOO", "bar");
        let mut child = pair.slave.spawn_command(cmd).unwrap();
        // Drop our slave fd so reading the master ends when the child exits.
        drop(pair.slave);
        let mut out = vec![];
        let _ = pair
            .master
            .try_clone_reader()
            .unwrap()
            .read_to_end(&mut out);
        let out = String::from_utf8_lossy(&out);
        unsafe { libc::close(200) };

        let pid = child.process_id().unwrap();
        assert!(
            out.contains(&format!("sid={} ", pid)),
            "not a session leader: {}",
            out
        );
        assert!(!out.contains("tty=0 "), "no controlling terminal: {}", out);
        assert!(out.contains("cwd=/tmp foo=bar "), "{}", out);
        assert!(!out.contains(",200,"), "inherited fd 200: {}", out);
        assert_eq!(child.wait().unwrap().exit_code(), 7);
    }
}
