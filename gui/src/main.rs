//! The graphical client: a window on a desktop, a page in a browser.
//!
//! It is a client like the terminal. What a session is and what an action
//! means come from the shared coordinator (`lh-web`), which runs in this
//! process; [`link`] is the way to the owner; Rune draws what comes back.
mod app;
mod config;
mod drafts;
mod link;
mod palette;
mod platform;
mod usage;
mod view;

use rune::{App as Window, AppSpec};

use crate::{app::App, config::Config};

/// The brand's faces, and the system's own fixed one where its is not there.
const FAMILIES: (&str, &str) = ("Inter", "JetBrains Mono, ui-monospace");

fn window(config: &Config, trouble: Option<String>) -> Window<App> {
    AppSpec {
        setup: Some(App::start),
        poll: Some(App::poll),
        on_key: Some(view::key),
        families: FAMILIES,
        #[cfg(not(target_arch = "wasm32"))]
        min_size: Some(LEAST),
        ..AppSpec::without_init(
            "lh",
            (config.width as f32, config.height as f32),
            view::view,
        )
    }
    .with_state(App::new(config, trouble))
    .on_visibility(App::shown)
    .on_quit(|app: &mut App, _| app.leave())
}

/// Under it a word a line is all there is room for.
#[cfg(not(target_arch = "wasm32"))]
const LEAST: (f32, f32) = (360.0, 360.0);

/// What the system knows the program by.
#[cfg(not(target_arch = "wasm32"))]
const IDENTITY: &str = "tech.lever.harness";

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    // Refused, what rings goes without a name and an icon, and nothing else.
    let _ = rune_notify::register(&rune_notify::Identity::new(IDENTITY, "lh"));

    let (config, trouble) = Config::load();
    window(&config, trouble)
        .chrome(rune::Chrome {
            full_size_content: true,
            traffic_lights: Some((16.0, 25.0)),
            drag_regions: true,
        })
        .run();
}

#[cfg(target_arch = "wasm32")]
fn main() {
    js_sys::futures::spawn_local(async {
        let (config, trouble) = Config::load().await;
        let app = window(&config, trouble);
        let handle = app.handle();
        let url = rune::web::current_url().unwrap_or_default();

        handle.update(move |app: &mut App, tx| app.go(&url, tx));
        app.on_url_change(App::go)
            .font_url("fonts/Inter.woff2")
            .font_url("fonts/JetBrainsMono.woff2")
            .font_url_later("fonts/Inter-Italic.woff2")
            .run();
    });
}
