//! The one window: the page `lh serve` hands out, carried in the app, talking
//! to a server of the person's. A window, a page, a deep link — nothing else,
//! and no capability: the page fetches its own server with the platform's
//! `fetch`, and no command of the shell's reaches it.
//!
//! One crate for every platform. A desk adds the person's ricing
//! (`desktop.json`) and a `lh serve` of this machine's when the ricing names no
//! server; a phone has neither — no file a person edits and no `lh` to start —
//! so its page opens on the server it paired with last, or asks for one.
#[cfg(desktop)]
mod config;
#[cfg(desktop)]
mod server;

use std::collections::HashMap;

use tauri::{Manager, Url, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_deep_link::DeepLinkExt;

/// The app, on whatever it was built for: `main.rs` on a desk, and the
/// platform's own entry on a phone.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(desktop)]
    desk();

    #[cfg(mobile)]
    phone();
}

/// A phone's app: one window over the whole screen, the page the app carries,
/// and the pairing links it is handed.
#[cfg(mobile)]
fn phone() {
    tauri::Builder::default()
        .plugin(tauri_plugin_deep_link::init())
        .setup(|app| {
            let window = WebviewWindowBuilder::new(app, "main", page(None)).build()?;

            links(app, &window);

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("the window");
}

/// Hands the pairing links the app is opened with to the page: the one that
/// started it, and every one after while it runs.
fn links(app: &tauri::App, window: &tauri::WebviewWindow) {
    // A link that started the app came before anything listened for it.
    if let Ok(Some(started)) = app.deep_link().get_current() {
        follow(window, &started);
    }

    let handle = app.handle().clone();

    app.deep_link().on_open_url(move |event| {
        if let Some(window) = handle.get_webview_window("main") {
            follow(&window, &event.urls());
        }
    });
}

/// Opens the page a pairing link asks for. The last link wins: two in a row
/// are one person changing their mind about which server.
///
/// The page is the app's own bundle, whose address the platform fixes, so it
/// is named here rather than asked of the webview: on Android that question
/// waits on the thread a link is delivered on, and the wait ends in a panic.
fn follow(window: &tauri::WebviewWindow, urls: &[Url]) {
    let Ok(here) = Url::parse(BUNDLE) else {
        return;
    };

    if let Some(page) = urls.iter().rev().find_map(|link| page_url(&here, link)) {
        let _ = window.navigate(page);
    }
}

/// The page the app carries, at the origin each platform loads a bundle from
/// (`http::APP` on the server's side).
#[cfg(any(windows, target_os = "android"))]
const BUNDLE: &str = "http://tauri.localhost/index.html";
#[cfg(not(any(windows, target_os = "android")))]
const BUNDLE: &str = "tauri://localhost/index.html";

/// A desk's app: the person's ricing, the window it describes, and the server
/// it names or the one this app starts.
#[cfg(desktop)]
fn desk() {
    use std::sync::{Arc, Mutex, PoisonError};

    use tauri::RunEvent;

    let ricing = config::Config::load();

    // The server this window opens on: the person's, when their ricing names
    // one, and otherwise a `lh serve` of this machine's that this app starts
    // and ends. That one is a pipe to the `lh daemon` every client of this
    // machine shares, so the sessions in it are the terminal's and the browser
    // tab's — and it is the one process this app owns.
    let mut local = None;

    if ricing.server.is_none() {
        match server::Managed::start() {
            Ok(started) => {
                eprintln!("local: {} at {}", started.bin().display(), started.url());
                local = Some(started);
            }
            Err(why) => eprintln!("local: {why}; opening without a server"),
        }
    }

    // The window is built with it, and it is ended with the app: a server this
    // app did not start is nobody's to end, and the daemon is never one of them.
    let served = local.as_ref().map(|started| started.url().to_owned());
    let opened = ricing.server.clone().or(served);
    let managed = Arc::new(Mutex::new(local));

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_deep_link::init())
        .setup(move |app| {
            resolution();

            let mut window = WebviewWindowBuilder::new(app, "main", page(opened.as_deref()))
                .title("lever harness")
                .inner_size(f64::from(ricing.width), f64::from(ricing.height))
                // The page's narrowest frame is the phone's, and the frame
                // is never the window manager's decision alone.
                .min_inner_size(360.0, 360.0)
                .decorations(ricing.decorations)
                .transparent(ricing.is_clear());

            // The one word the host writes into the page, and only for the
            // clear ground: before any of the page's own scripts run, so the
            // first frame is already the person's. It is an attribute, not a
            // capability.
            if let Some(script) = ricing.init_script() {
                window = window.initialization_script(script);
            }

            let window = window.build()?;

            // What the app's own origin is, once, on a build run from a
            // terminal: a page loaded from `tauri://localhost` and a server at
            // another origin is the shape `http::APP` names, and this says
            // which one this build has.
            eprintln!("app url: {}", window.url()?);

            links(app, &window);

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("the window");

    // A window closed is this app's end, and the one server it started goes
    // with it: the daemon every client of this machine shares does not.
    app.run(move |_, event| {
        if !matches!(event, RunEvent::Exit) {
            return;
        }

        let ended = managed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();

        if let Some(mut ended) = ended {
            ended.stop();
        }
    });
}

/// The resolution the webview scales its page by, said once and only when GDK
/// knows of none itself. WebKitGTK multiplies a page's zoom by `fontDPI / 96`,
/// and reads that dpi from `gdk_screen_get_resolution()`: a Wayland session that
/// hands GDK no `Xft.dpi` — every one without a settings daemon, which the
/// tilings are — leaves it at the sentinel `-1`, and a zoom of `-1 / 96` is a
/// *negative* one. The page is then asked for a negative viewport, every length
/// in it collapses, and the window paints its ground and nothing else: a black
/// window with no error in it. One dpi says "the default", a CSS pixel per
/// device pixel; a session that does set an `Xft.dpi` keeps it, and its font
/// scaling with it.
#[cfg(all(desktop, target_os = "linux"))]
fn resolution() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };

    let screen = display.default_screen();

    if screen.resolution() <= 0.0 {
        screen.set_resolution(96.0);
    }
}

#[cfg(all(desktop, not(target_os = "linux")))]
fn resolution() {}

/// The page the window opens: the app's own bundle, and the server this app
/// opens on, when there is one — the person's `desktop.json`, or the one it
/// started. `?server=` is the parameter the page already reads once and erases,
/// so a server named here reaches `link.mjs` the way a chat link's does, and
/// nothing else is added.
fn page(server: Option<&str>) -> WebviewUrl {
    let Some(asked) = server else {
        return WebviewUrl::App("index.html".into());
    };

    match Url::parse(asked) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => {
            WebviewUrl::App(format!("index.html?server={}", encode(url.as_str())).into())
        }
        _ => {
            eprintln!("server {asked:?} is not an http address; opening without it");
            WebviewUrl::App("index.html".into())
        }
    }
}

/// What `URLSearchParams` reads back as the same string: everything but the
/// unreserved characters escaped, so an `&`, a `#` or a `+` in a server address
/// stays in its value instead of ending it.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());

    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }

    out
}

/// The page address a deep link asks for: `lh://pair?url=<server>&code=<code>`
/// becomes the two parameters the page already boots on, `?server=` and
/// `?pair=`. A link that names no http address, or carries no code, is not one.
fn page_url(page: &Url, link: &Url) -> Option<Url> {
    if link.scheme() != "lh" || link.host_str() != Some("pair") {
        return None;
    }

    let query: HashMap<_, _> = link.query_pairs().collect();
    let code = query.get("code")?;
    let server = Url::parse(query.get("url")?).ok()?;

    if !matches!(server.scheme(), "http" | "https") {
        return None;
    }

    let mut page = page.clone();

    page.query_pairs_mut()
        .append_pair("server", server.as_str())
        .append_pair("pair", code);

    Some(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The path a `WebviewUrl::App` hands the webview, or the address a
    /// `WebviewUrl::External` does.
    fn asked(url: WebviewUrl) -> String {
        match url {
            WebviewUrl::App(path) => path.to_string_lossy().into_owned(),
            WebviewUrl::External(url) => url.to_string(),
            other => panic!("not a page this app opens: {other:?}"),
        }
    }

    #[test]
    fn without_a_server_the_page_is_the_bundle_alone() {
        assert_eq!(asked(page(None)), "index.html");
    }

    #[test]
    fn a_server_is_handed_over_as_the_parameter_the_page_reads() {
        let address = "https://lh.example.com/k/";
        let app = asked(page(Some(address)));

        // The page builds a URL out of what follows `index.html`, so what
        // `URLSearchParams` reads back has to be the address itself.
        let url = Url::parse("tauri://localhost")
            .expect("the app's own origin")
            .join(&app)
            .expect("a page the app carries");
        let read: HashMap<_, _> = url.query_pairs().collect();

        assert_eq!(read.get("server").map(|said| said.as_ref()), Some(address));
        assert_eq!(read.get("pair"), None, "the host pairs no one");
    }

    #[test]
    fn a_server_that_is_not_an_http_address_is_not_handed_over() {
        assert_eq!(asked(page(Some("lh://pair"))), "index.html");
        assert_eq!(asked(page(Some(""))), "index.html");
    }

    #[test]
    fn the_escape_is_the_one_a_query_reads_back() {
        assert_eq!(encode("http://h/k/"), "http%3A%2F%2Fh%2Fk%2F");
        assert_eq!(encode("a&b#c+d=e"), "a%26b%23c%2Bd%3De");
        assert_eq!(encode("AZaz09-._~"), "AZaz09-._~");
    }

    #[test]
    fn a_deep_link_is_the_page_with_the_server_and_the_code() {
        let page = Url::parse("tauri://localhost/index.html").expect("the page");
        let link = Url::parse("lh://pair?url=https%3A%2F%2Flh.example.com%2Fk%2F&code=ABCD")
            .expect("a link");

        let asked = page_url(&page, &link).expect("a page the link asks for");
        let query: HashMap<_, _> = asked.query_pairs().collect();

        assert_eq!(asked.scheme(), "tauri");
        assert_eq!(asked.path(), "/index.html");
        assert_eq!(
            query.get("server").map(|said| said.as_ref()),
            Some("https://lh.example.com/k/")
        );
        assert_eq!(query.get("pair").map(|said| said.as_ref()), Some("ABCD"));
    }

    #[test]
    fn a_link_that_is_not_a_pairing_is_not_a_page() {
        let page = Url::parse("tauri://localhost/index.html").expect("the page");

        for link in [
            // Another scheme, another host, no code, no server, and a server
            // that is not one.
            "lh://other?url=https%3A%2F%2Fh%2F&code=A",
            "https://pair?url=https%3A%2F%2Fh%2F&code=A",
            "lh://pair?url=https%3A%2F%2Fh%2F",
            "lh://pair?code=A",
            "lh://pair?url=file%3A%2F%2F%2Fetc%2Fpasswd&code=A",
        ] {
            let link = Url::parse(link).expect("a link");

            assert_eq!(page_url(&page, &link), None, "{link} is no pairing");
        }
    }
}
