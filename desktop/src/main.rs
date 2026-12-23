//! A window on the sessions the `lh` daemon owns.
//!
//! It is a client like the terminal and the page. What a session is and what
//! an action means come from the shared coordinator (`lh-web`), which runs in
//! this process; the owner is reached through a child, `lh pipe` here or a
//! command that reaches another machine; Rune draws what comes back.
mod app;
mod config;
mod drafts;
mod link;
mod palette;
mod view;

use rune::{AppSpec, Chrome};

use crate::{app::App, config::Config};

/// Under it the conversation has no room beside the sessions.
const LEAST: (f32, f32) = (480.0, 360.0);

/// The brand's faces, and the system's own fixed one where its is not there.
const FAMILIES: (&str, &str) = ("Inter", "JetBrains Mono, ui-monospace");

/// What the system knows the program by.
const IDENTITY: &str = "tech.lever.harness";

fn main() {
    // Refused, what rings goes without a name and an icon, and nothing else.
    let _ = rune_notify::register(&rune_notify::Identity::new(IDENTITY, "lh"));

    let (config, trouble) = Config::load();
    let size = (config.width as f32, config.height as f32);
    let spec = AppSpec {
        min_size: Some(LEAST),
        setup: Some(App::start),
        poll: Some(App::poll),
        on_key: Some(view::key),
        families: FAMILIES,
        ..AppSpec::without_init("lh", size, view::view)
    };
    let chrome = Chrome {
        full_size_content: true,
        traffic_lights: Some((16.0, 25.0)),
        drag_regions: true,
    };

    spec.with_state(App::new(&config, trouble))
        .chrome(chrome)
        .on_quit(|app: &mut App, _| app.leave())
        .run();
}
