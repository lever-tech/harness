//! Terminal client integration tests share one executable and one common module.
// This client reads some of the records the shared view's tests write.
#[allow(dead_code)]
#[path = "../../../view/tests/integration/common.rs"]
mod records;

mod common;

mod app;
mod composer_keys;
mod composer_layout;
mod composer_limits;
mod composer_model;
mod composer_paint;
mod keys;
mod menu;
