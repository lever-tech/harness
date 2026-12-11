//! How each provider a file names bills: by the token, or not at all.
//!
//! A session log keeps the endpoint and the model it spoke to and no word of
//! how that endpoint charges, so what it spent is read against the file as it
//! is now. An endpoint the file no longer names is in neither map.
use crate::{read, tree::Tree};
use lh_core::{error::Result, usage::Billings};

/// What `tree` says of billing, keyed by the endpoint and by the model id a
/// session log keeps: a model's own word wins over its provider's.
pub fn billings(tree: &Tree) -> Result<Billings> {
    read::billings(tree)
}
