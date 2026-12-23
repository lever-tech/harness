//! Program output: a stdout that stays cancelable on a slow pipe, and JSON
//! lines or escaped text written to it.
use crate::cancel;
use lh_core::error::Result;
use serde::Serialize;
use std::{
    fs::File,
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd},
    sync::atomic::{AtomicBool, Ordering},
};

/// Polls a slow pipe before small writes without changing the inherited open-file
/// description's flags; one writer owns CLI output. Ordinary pipe backpressure must
/// not swallow cancellation; hard filesystem and TTY stalls remain OS boundaries.
pub struct Stdout(File);
static CLOSED: AtomicBool = AtomicBool::new(false);
impl Stdout {
    /// Only a closed stdout reader, not a broken daemon or provider socket.
    pub fn closed() -> bool {
        CLOSED.load(Ordering::Relaxed)
    }

    pub fn new() -> Result<Self> {
        // SAFETY: duplicate stdout into a separately owned close-on-exec descriptor.
        let fd = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: successful fcntl returned a new descriptor owned by this object.
        Ok(Self(unsafe { File::from_raw_fd(fd) }))
    }
}
impl Write for Stdout {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        loop {
            let mut fd = libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: writable pollfd storage, borrowed valid descriptor, finite wait.
            let ready = unsafe { libc::poll(&mut fd, 1, 5) };
            if ready > 0 {
                // Not POLLNVAL: macOS gives it for devices such as
                // `/dev/null`, which take the write; a bad descriptor fails
                // the write itself.
                if fd.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                    CLOSED.store(true, Ordering::Relaxed);
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                // 512 is POSIX's minimum PIPE_BUF. A single pipe writer cannot
                // consume more than the writable atomic capacity after poll.
                // SAFETY: valid descriptor and readable bounded input slice.
                let written =
                    unsafe { libc::write(fd.fd, bytes.as_ptr().cast(), bytes.len().min(512)) };
                if written >= 0 {
                    return Ok(written as usize);
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EPIPE) {
                    CLOSED.store(true, Ordering::Relaxed);
                }
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            } else if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
                // The signal says nothing of the reader: look again, and give
                // up only on one that is not taking the write.
                continue;
            }
            // Do not use Interrupted here: Write::write_all would retry forever.
            cancel::check(&cancel::CANCELLED)?;
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes one whole JSON line; `Stdout` polls before every write.
pub fn json(out: &mut dyn Write, value: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    out.write_all(&line)?;
    out.flush()?;
    Ok(())
}
pub fn text(out: &mut dyn Write, text: &str) -> Result<()> {
    out.write_all(lh_core::text::escape(text, &['\n', '\t']).as_bytes())?;
    out.flush()?;
    Ok(())
}

/// How many columns standard output has, where it is a terminal that will
/// say. A pipe or a file has none: what is read there is written for the
/// width a page has, not for a window.
pub fn columns() -> Option<usize> {
    // SAFETY: a winsize is integers all through, and the ioctl below writes
    // every one of them before any is read.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };

    // SAFETY: TIOCGWINSZ fills the winsize it is handed or fails, and reads
    // nothing else.
    let asked = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };

    (asked == 0 && size.ws_col > 0).then(|| usize::from(size.ws_col))
}
