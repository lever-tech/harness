//! A stream's reads, which a `shutdown` from another thread always ends.
//!
//! A thread that owns a connection ends it by `shutdown`, and waits for
//! the thread that reads it. On macOS that is not safe with a plain
//! `read`: a `shutdown` that comes as a `read` of the same socket begins
//! says it is done and leaves the reader asleep until the other end
//! closes. Measured on macOS 26 (arm64), with a pair of sockets and no
//! other process: 21 of 640,000 such reads never came back, and none of
//! 640,000 that waited in `poll` first. So a read here begins only when
//! there are bytes to take, or none to come.
use std::{
    io::{self, Read},
    os::{fd::AsRawFd, unix::net::UnixStream},
    time::Duration,
};

/// The reading side of a stream.
pub struct Reader(UnixStream);

impl Reader {
    pub fn new(stream: UnixStream) -> Self {
        Self(stream)
    }

    /// The stream itself: to bound its reads in time, or to end them.
    pub fn stream(&self) -> &UnixStream {
        &self.0
    }
}

impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let wait = self.0.read_timeout()?;

        // What a read that ran out of time says.
        if !readable(&self.0, wait)? {
            return Err(io::ErrorKind::WouldBlock.into());
        }

        self.0.read(buffer)
    }
}

/// Waits for `stream` to have bytes, or to have no more to come, for at
/// most `wait`. A signal is no reason to stop: the wait begins again.
fn readable(stream: &UnixStream, wait: Option<Duration>) -> io::Result<bool> {
    let millis = match wait {
        Some(wait) => wait.as_millis().clamp(1, i32::MAX as u128) as libc::c_int,
        None => -1,
    };
    let mut poll = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };

    loop {
        // SAFETY: one initialized pollfd, alive through the call.
        let status = unsafe { libc::poll(&mut poll, 1, millis) };
        if status >= 0 {
            return Ok(status > 0);
        }

        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::Shutdown, sync::mpsc, thread};

    #[test]
    fn it_reads_what_was_written_and_then_the_end() {
        let (near, mut far) = UnixStream::pair().unwrap();
        let mut reader = Reader::new(near);
        let mut bytes = [0; 8];

        far.write_all(b"abc").unwrap();
        assert_eq!(reader.read(&mut bytes).unwrap(), 3);
        assert_eq!(&bytes[..3], b"abc");

        drop(far);
        assert_eq!(reader.read(&mut bytes).unwrap(), 0);
    }

    #[test]
    fn a_shutdown_from_another_thread_ends_a_read_that_waits() {
        let (near, _far) = UnixStream::pair().unwrap();
        let mut reader = Reader::new(near.try_clone().unwrap());
        let (began, begun) = mpsc::channel();

        let reading = thread::spawn(move || {
            began.send(()).unwrap();
            reader.read(&mut [0; 8])
        });
        begun.recv().unwrap();
        near.shutdown(Shutdown::Both).unwrap();

        assert_eq!(reading.join().unwrap().unwrap(), 0);
    }

    #[test]
    fn a_read_out_of_time_says_so_as_a_plain_one_does() {
        let (near, _far) = UnixStream::pair().unwrap();
        let wait = Some(Duration::from_millis(20));
        near.set_read_timeout(wait).unwrap();

        let plain = (&near).read(&mut [0; 8]).unwrap_err();
        let mut reader = Reader::new(near);
        let waited = reader.read(&mut [0; 8]).unwrap_err();

        assert_eq!(waited.kind(), plain.kind());
    }
}
