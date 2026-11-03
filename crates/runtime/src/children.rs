//! In-process child admission and interval reporting owned by the runtime.
use lh_core::{event::Task, trace::Origin};
use lh_host::{cancel::Flag, config::Config};
use std::{path::PathBuf, sync::Arc};
pub(crate) struct ChildStart {
    pub(crate) cfg: Config,
    /// Inherited from the parent's approver, never from an attached view.
    pub(crate) interactive: bool,
    pub(crate) path: PathBuf,
    pub(crate) task: Task,
    /// The parent's call that started it: a child's input is never a view's.
    pub(crate) origin: Origin,
    pub(crate) label: String,
    /// The parent turn's lifetime, not a view's lifetime.
    pub(crate) link: Arc<Flag>,
    pub(crate) on_end: Arc<dyn Fn() + Send + Sync>,
}
