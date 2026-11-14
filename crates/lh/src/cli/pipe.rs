//! The owner's socket on stdin and stdout, for a client elsewhere.
//!
//! `lh --host 'ssh box lh pipe'` is a terminal here in the sessions there:
//! the client runs the command, and greets the owner through it as it would
//! through the socket. Nothing that passes is read here, so whoever may run
//! this is whoever may use the socket, and reaching the machine and being
//! let in are the carrier's: `ssh`, or anything else that joins two ends.
use super::{Invocation, launch, state_dir};
use lh_core::error::Result;
use lh_daemon::client;
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    thread,
};

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let mut down = client::socket(&state_dir(invocation)?, &launch(invocation)?)?;
    let mut up = down.try_clone()?;

    // What the client sends, until it leaves: then the owner is told.
    thread::Builder::new()
        .name("pipe-up".into())
        .spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut up);
            let _ = up.shutdown(Shutdown::Both);
        })?;

    // What the owner says, as it comes, until either end is gone.
    let mut bytes = vec![0; 64 * 1024];

    loop {
        let count = match down.read(&mut bytes) {
            Ok(0) | Err(_) => return Ok(0),
            Ok(count) => count,
        };

        if out.write_all(&bytes[..count]).is_err() || out.flush().is_err() {
            return Ok(0);
        }
    }
}
