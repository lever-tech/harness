//! The runtime owns in-process child admission and interval reporting.
use lh_core::{event::Task, trace::Origin};
use lh_host::{cancel::Flag, config::Config};
use std::{path::PathBuf, sync::Arc};
pub(crate) struct ChildStart {
    pub(crate) cfg: Config,
    /// The parent's approver supplies this, never an attached view.
    pub(crate) interactive: bool,
    pub(crate) path: PathBuf,
    pub(crate) task: Task,
    /// The parent's call started the child, so a child's input is never a view's.
    pub(crate) origin: Origin,
    pub(crate) label: String,
    /// Cancellation follows the parent turn's lifetime, not a view's lifetime.
    pub(crate) link: Arc<Flag>,
    pub(crate) on_end: Arc<dyn Fn() + Send + Sync>,
}
