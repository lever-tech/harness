//! A pipe owned by one test reader, with event waits and bounded retained output.
use lh_testkit::HANG;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{Child, ExitStatus, Stdio},
};

pub(super) struct Printed {
    child: Child,
    reader: Option<File>,
    pending: Vec<u8>,
    stderr: PathBuf,
}

impl Printed {
    pub(super) fn start(root: &Path, args: &[&str]) -> Self {
        let path = root.join("printed.stdout");
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid path, made once in this test's private directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .unwrap();
        let writer = OpenOptions::new()
            .write(true)
            .open(root.join("printed.stdout"))
            .unwrap();
        let stderr = root.join("printed.stderr");
        let mut command = crate::lh(root);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(File::create(&stderr).unwrap());
        let child = crate::forked(&mut command);
        Self {
            child,
            reader: Some(reader),
            pending: Vec::new(),
            stderr,
        }
    }

    pub(super) fn line(&mut self) -> String {
        loop {
            if let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
                return String::from_utf8(self.pending.drain(..=end).collect()).unwrap();
            }
            let reader = self.reader.as_mut().unwrap();
            let mut bytes = [0u8; 4096];
            match reader.read(&mut bytes) {
                Ok(0) => panic!("stdout ended before a line; {}", self.error()),
                Ok(count) => {
                    self.pending.extend_from_slice(&bytes[..count]);
                    assert!(self.pending.len() < 1024 * 1024, "unbounded output");
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let mut fd = libc::pollfd {
                        fd: reader.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: live reader and writable poll storage; only a hang guard.
                    assert_eq!(unsafe { libc::poll(&mut fd, 1, HANG.as_millis() as _) }, 1);
                }
                Err(error) => panic!("stdout: {error}"),
            }
        }
    }

    pub(super) fn close(&mut self) {
        let _forking = crate::FORKING
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(self.reader.take());
    }

    pub(super) fn signal(&self, signal: i32) {
        // SAFETY: this fixture owns the unreaped process.
        assert_eq!(unsafe { libc::kill(self.child.id() as _, signal) }, 0);
    }

    pub(super) fn wait(&mut self) -> ExitStatus {
        let code = lh_testkit::exited(&mut self.child);
        let status = self.child.wait().unwrap();
        assert_eq!(status.code(), code);
        status
    }

    pub(super) fn error(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap()
    }
}

impl Drop for Printed {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
