//! Source identities and display entries retained by the legacy audit fold.
use crate::wire::Recorded;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Source {
    pub start: u64,
    pub end: u64,
    pub slot: u64,
}
#[derive(Clone, Debug)]
pub enum Display {
    Message {
        index: usize,
        source: Source,
    },
    Metadata {
        record: Box<Recorded>,
        source: Source,
    },
}
impl Display {
    pub fn source(&self) -> Source {
        match self {
            Self::Message { source, .. } | Self::Metadata { source, .. } => *source,
        }
    }
}
