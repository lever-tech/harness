//! `lh serve`: how the server is asked for, and how it finds the owner.
use super::{Invocation, grammar, launch, state_dir};
use lh_core::error::Result;
use std::io::Write;

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let (state, launch) = (state_dir(invocation)?, launch(invocation)?);
    let at = state.clone();

    lh_serve::run(
        lh_serve::Options {
            state,
            listen: invocation.get("listen"),
            public_url: invocation.get("public-url"),
            connect: Box::new(move || super::setup::socket(&at, &launch)),
            billings: super::setup::billings(invocation),
            invalid: &|why| grammar::invalid(why, Some(invocation.spec)),
        },
        out,
    )?;

    Ok(0)
}
