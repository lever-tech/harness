use crate::{
    cancel,
    error::{Error, Result},
};
use serde::Serialize;
use std::{
    fs::File,
    io::{self, Write},
    os::fd::{AsRawFd, FromRawFd},
};

/// Poll a slow pipe before small writes, without changing the inherited open-file
/// description's flags. One writer owns CLI output. Hard filesystem/TTY stalls
/// remain OS boundaries; ordinary pipe backpressure must not swallow cancellation.
pub struct Stdout(File);
impl Stdout {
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
                if fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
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
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            } else if ready < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(io::Error::last_os_error());
            }
            // Do not use Interrupted here: Write::write_all would retry forever.
            cancel::check(&cancel::CANCELLED).map_err(|_| io::Error::other("Canceled"))?;
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn json(out: &mut dyn Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, value).map_err(|_| Error::new("OutputFailed"))?;
    out.write_all(b"\n")
        .map_err(|_| Error::new("OutputFailed"))?;
    out.flush().map_err(|_| Error::new("OutputFailed"))?;
    Ok(())
}
pub fn text(out: &mut dyn Write, text: &str) -> Result<()> {
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        if ch.is_control() && ch != '\n' && ch != '\t' {
            out.write_all(&text.as_bytes()[start..index])?;
            write!(out, "\\u{{{:x}}}", ch as u32)?;
            start = index + ch.len_utf8();
        }
    }
    out.write_all(&text.as_bytes()[start..])?;
    out.flush()?;
    Ok(())
}
