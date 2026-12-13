//! The page and its local assets, at exact paths inside the admitted prefix.
use super::http;
use std::io::{self, Write};

type Asset = (&'static str, &'static str, &'static [u8]);

#[cfg(not(feature = "web"))]
pub(super) const BUNDLED: &[Asset] = &[];

#[cfg(feature = "web")]
pub(super) const BUNDLED: &[Asset] = &[
    (
        "/",
        "text/html; charset=utf-8",
        include_bytes!("../../../../web/site/index.html"),
    ),
    (
        "/tokens.css",
        "text/css; charset=utf-8",
        include_bytes!("../../../../web/site/tokens.css"),
    ),
    (
        // The shell's frame, and the one app drawn on it: two sheets over the
        // tokens, in the order index.html links them.
        "/shell.css",
        "text/css; charset=utf-8",
        include_bytes!("../../../../web/site/shell.css"),
    ),
    (
        "/app.css",
        "text/css; charset=utf-8",
        include_bytes!("../../../../web/site/app.css"),
    ),
    (
        // The saved theme, applied before the first paint by a blocking script.
        "/theme.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/theme.js"),
    ),
    (
        "/web.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/web.mjs"),
    ),
    (
        // Which server the page talks to, and with what: its own, by cookie,
        // or an app's, by the bearer it paired for.
        "/link.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/link.mjs"),
    ),
    (
        // A session's stored files as addresses the page's elements use.
        "/objects.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/objects.mjs"),
    ),
    (
        "/transport.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/transport.mjs"),
    ),
    (
        "/bridge.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/bridge.mjs"),
    ),
    (
        "/icons.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/icons.mjs"),
    ),
    (
        "/drafts.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/drafts.mjs"),
    ),
    (
        "/markdown.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/markdown.mjs"),
    ),
    (
        "/reveal.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/reveal.mjs"),
    ),
    (
        // What the status slot says for a moment, and what stands once it is
        // up.
        "/notice.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/notice.mjs"),
    ),
    (
        "/views/sidebar.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/views/sidebar.mjs"),
    ),
    (
        "/views/transcript.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/views/transcript.mjs"),
    ),
    (
        "/views/composer.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/views/composer.mjs"),
    ),
    (
        // What a query marks in the words of a row: the palette's and the
        // mentions' one matcher.
        "/views/marks.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/views/marks.mjs"),
    ),
    (
        "/views/palette.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/views/palette.mjs"),
    ),
    (
        "/views/stats.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/views/stats.mjs"),
    ),
    (
        // The preferences panel at the sidebar's foot.
        "/views/prefs.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/views/prefs.mjs"),
    ),
    (
        // The question an app asks before it has a server.
        "/views/reach.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/views/reach.mjs"),
    ),
    (
        // What this device keeps of the page, apart from the server.
        "/device.mjs",
        "text/javascript; charset=utf-8",
        include_bytes!("../../../../web/site/device.mjs"),
    ),
    (
        "/fonts/Inter.woff2",
        "font/woff2",
        include_bytes!("../../../../web/site/fonts/Inter.woff2"),
    ),
    (
        "/fonts/Inter-Italic.woff2",
        "font/woff2",
        include_bytes!("../../../../web/site/fonts/Inter-Italic.woff2"),
    ),
    (
        "/fonts/JetBrainsMono.woff2",
        "font/woff2",
        include_bytes!("../../../../web/site/fonts/JetBrainsMono.woff2"),
    ),
    (
        "/fonts/Abstruct.woff2",
        "font/woff2",
        include_bytes!("../../../../web/site/fonts/Abstruct.woff2"),
    ),
    (
        // What a home screen installs: the name, the icons, and the page it
        // opens (a new session).
        "/manifest.webmanifest",
        "application/manifest+json",
        include_bytes!("../../../../web/site/manifest.webmanifest"),
    ),
    (
        "/icons/icon-192.png",
        "image/png",
        include_bytes!("../../../../web/site/icons/icon-192.png"),
    ),
    (
        "/icons/icon-512.png",
        "image/png",
        include_bytes!("../../../../web/site/icons/icon-512.png"),
    ),
    (
        "/icons/maskable-512.png",
        "image/png",
        include_bytes!("../../../../web/site/icons/maskable-512.png"),
    ),
    (
        "/icons/apple-touch-icon.png",
        "image/png",
        include_bytes!("../../../../web/site/icons/apple-touch-icon.png"),
    ),
    (
        "/web.wasm",
        "application/wasm",
        include_bytes!(env!(
            "LH_WEB_WASM",
            "use mk build-web to compile and embed the browser module"
        )),
    ),
];

/// What a home screen is installed from, and so what a public mount answers
/// without a credential: the manifest, without which there is nothing to
/// install, the icons it names, and the touch icon a page saved to a home
/// screen is drawn with. Each is an exact path inside the mount, and none of
/// them says anything about a person.
pub(super) const HOME_SCREEN: &[&str] = &[
    "/manifest.webmanifest",
    "/icons/icon-192.png",
    "/icons/icon-512.png",
    "/icons/maskable-512.png",
    "/icons/apple-touch-icon.png",
];

/// What `path` is among `assets`, with what this request's answer says besides
/// the asset's own type and policy.
pub(super) fn answer(
    out: &mut impl Write,
    path: &str,
    assets: &[Asset],
    if_none_match: Option<&str>,
    extra: &str,
) -> io::Result<()> {
    if let Some((_, kind, body)) = assets.iter().find(|&&(name, _, _)| name == path) {
        if path == "/" {
            return http::asset(out, kind, extra, body);
        }

        let tag = http::etag(body);

        if if_none_match.is_some_and(|header| http::matches_etag(header, &tag)) {
            return http::not_modified(out, &tag, extra);
        }

        return http::cached_asset(out, kind, &tag, extra, body);
    }

    let text = "text/plain; charset=utf-8";
    let body = match path {
        "/" => b"no web client is served".as_slice(),
        _ => b"nothing here".as_slice(),
    };

    http::answer(out, "404 Not Found", text, extra, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[Asset] = &[
        ("/", "text/html; charset=utf-8", b"<!doctype html>"),
        ("/web.wasm", "application/wasm", b"module"),
        ("/fonts/Inter.woff2", "font/woff2", b"wOF2"),
    ];

    fn response(path: &str, assets: &[Asset]) -> String {
        response_with(path, assets, None)
    }

    fn response_with(path: &str, assets: &[Asset], if_none_match: Option<&str>) -> String {
        let mut bytes = Vec::new();
        answer(&mut bytes, path, assets, if_none_match, "").unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn a_page_and_its_module_are_allowlisted_with_their_own_types() {
        let page = response("/", FIXTURE);
        assert!(page.starts_with("HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\n"));
        assert!(page.contains("script-src 'self' 'wasm-unsafe-eval';"));
        assert!(page.contains("frame-ancestors 'none'\r\n"));
        assert!(page.contains("referrer-policy: no-referrer\r\n"));
        assert!(page.contains("cache-control: no-store\r\n"));
        assert!(page.ends_with("\r\n\r\n<!doctype html>"));

        let wasm = response("/web.wasm", FIXTURE);
        let tag = http::etag(b"module");
        assert!(wasm.starts_with("HTTP/1.1 200 OK\r\ncontent-type: application/wasm\r\n"));
        assert!(wasm.contains("cache-control: private, no-cache\r\n"));
        assert!(wasm.contains(&format!("etag: {tag}\r\n")));
        assert!(wasm.ends_with("\r\n\r\nmodule"));

        let cached = response_with("/web.wasm", FIXTURE, Some(&tag));
        assert!(cached.starts_with("HTTP/1.1 304 Not Modified\r\n"));
        assert!(cached.contains(&format!("etag: {tag}\r\n")));
        assert!(cached.ends_with("\r\n\r\n"));

        // A font is served as a font, and the policy lets the page load it
        // from no other origin.
        let font = response("/fonts/Inter.woff2", FIXTURE);
        assert!(font.starts_with("HTTP/1.1 200 OK\r\ncontent-type: font/woff2\r\n"));
        assert!(font.contains("font-src 'self';"));
        assert!(font.ends_with("\r\n\r\nwOF2"));

        // The manifest and its icons come from this origin and no other.
        assert!(page.contains("manifest-src 'self';"));
        assert!(page.contains("img-src 'self' data: blob:;"));
    }

    /// The saved theme is set by a plain script ahead of the stylesheets, and
    /// that script is served with the page it belongs to.
    #[cfg(feature = "web")]
    #[test]
    fn the_saved_theme_script_is_bundled_and_read_before_the_stylesheets() {
        let (_, kind, _) = BUNDLED
            .iter()
            .find(|(name, _, _)| *name == "/theme.js")
            .expect("the theme script");

        assert_eq!(*kind, "text/javascript; charset=utf-8");

        let (_, _, page) = BUNDLED
            .iter()
            .find(|(name, _, _)| *name == "/")
            .expect("the page");
        let page = String::from_utf8(page.to_vec()).expect("the page is UTF-8");
        let script = page
            .find("<script src=\"theme.js\"></script>")
            .expect("the blocking theme script");
        let sheet = page.find("<link rel=\"stylesheet\"").expect("a stylesheet");

        assert!(
            script < sheet,
            "the saved theme is set before the first stylesheet"
        );
    }

    /// Everything the manifest and the page name for a home screen is served,
    /// under a path relative to the page, so a server mounted under a prefix
    /// installs too — and that whole list, and no other file, is what a public
    /// mount answers to a request that carries no credential.
    #[cfg(feature = "web")]
    #[test]
    fn what_a_home_screen_installs_is_bundled() {
        let served = |path: &str| BUNDLED.iter().any(|(name, _, _)| *name == path);
        let (_, _, manifest) = BUNDLED
            .iter()
            .find(|(name, _, _)| *name == "/manifest.webmanifest")
            .expect("the manifest");
        let manifest: serde_json::Value = serde_json::from_slice(manifest).expect("JSON");

        assert_eq!(manifest["start_url"], "./?new");
        assert_eq!(manifest["display"], "standalone");

        // An installed app is its start URL, which is inside the mount it was
        // served from. An `id` is resolved against the origin instead, which
        // puts the app at the host's root and outside that mount.
        let id = manifest.get("id");

        assert!(
            id.is_none(),
            "no id, so the app is where its start URL is: {id:?}"
        );

        // What an install sheet says under the name.
        let description = manifest["description"].as_str().expect("a description");

        assert!(!description.is_empty(), "an install says what it is for");

        let icons = manifest["icons"].as_array().expect("icons");
        let sizes: Vec<&str> = icons
            .iter()
            .filter_map(|icon| icon["sizes"].as_str())
            .collect();

        assert!(
            sizes.contains(&"192x192") && sizes.contains(&"512x512"),
            "{sizes:?}"
        );

        for icon in icons {
            let src = icon["src"].as_str().expect("a src");

            assert!(!src.starts_with('/'), "{src} is relative to the page");
            assert!(served(&format!("/{src}")), "{src} is served");
        }

        let (_, _, page) = BUNDLED
            .iter()
            .find(|(name, _, _)| *name == "/")
            .expect("the page");
        let page = String::from_utf8(page.to_vec()).expect("the page is UTF-8");

        for href in ["manifest.webmanifest", "icons/apple-touch-icon.png"] {
            assert!(
                page.contains(&format!("href=\"{href}\"")),
                "the page links {href}"
            );
            assert!(served(&format!("/{href}")), "{href} is served");
        }

        // What an install asks for, as the page and the manifest name it: the
        // manifest first, without which there is nothing to install, then the
        // touch icon the page links, then every icon the manifest carries.
        let mut named: Vec<String> = vec![
            "/manifest.webmanifest".to_owned(),
            "/icons/apple-touch-icon.png".to_owned(),
        ];

        named.extend(
            icons
                .iter()
                .map(|icon| format!("/{}", icon["src"].as_str().expect("a src"))),
        );

        // One list, both ways: a file an install asks for that is not among
        // what a public mount answers is a home screen that draws nothing, and
        // a file it answers that no install asks for is served to whoever asks
        // for it.
        for path in &named {
            assert!(served(path), "{path} is served");
            assert!(
                HOME_SCREEN.contains(&path.as_str()),
                "{path} is answered without a credential"
            );
        }

        for path in HOME_SCREEN {
            assert!(
                named.iter().any(|entry| entry.as_str() == *path),
                "{path} is asked for by an install"
            );
        }
    }

    /// The page's styling is three layers over one another, and it loads them in
    /// that order: the tokens every app reads, the reusable shell, and the one
    /// app's own sheet. The sheet those last two replaced is served no more.
    #[cfg(feature = "web")]
    #[test]
    fn the_page_links_its_three_sheets_in_order() {
        let sheets: Vec<&str> = BUNDLED
            .iter()
            .filter(|(name, kind, _)| name.ends_with(".css") && *kind == "text/css; charset=utf-8")
            .map(|(name, _, _)| *name)
            .collect();

        assert_eq!(sheets, ["/tokens.css", "/shell.css", "/app.css"]);
        assert!(
            BUNDLED.iter().all(|(name, _, _)| *name != "/web.css"),
            "the frame and the app's contents are two sheets now"
        );

        let (_, _, page) = BUNDLED
            .iter()
            .find(|(name, _, _)| *name == "/")
            .expect("the page");
        let page = String::from_utf8(page.to_vec()).expect("the page is UTF-8");
        let links: Vec<usize> = sheets
            .iter()
            .map(|name| {
                let href = format!("<link rel=\"stylesheet\" href=\"{}\">", &name[1..]);

                page.find(&href)
                    .unwrap_or_else(|| panic!("the page links {name}"))
            })
            .collect();

        assert!(
            links.windows(2).all(|pair| pair[0] < pair[1]),
            "the sheets load tokens, shell, app, each over the last"
        );
    }

    /// A phone's notch, status bar and home indicator are the screen's, and the
    /// page asks to be drawn under them: the frame then keeps the room each edge
    /// asks for. One without the other is a head under a notch, so the two are
    /// asked together.
    #[cfg(feature = "web")]
    #[test]
    fn the_page_under_the_screens_cut_outs_keeps_the_room_they_ask_for() {
        let bundle = |wanted: &str| {
            let (_, _, body) = BUNDLED
                .iter()
                .find(|(name, _, _)| *name == wanted)
                .unwrap_or_else(|| panic!("{wanted} is bundled"));
            String::from_utf8(body.to_vec()).unwrap_or_else(|_| panic!("{wanted} is text"))
        };
        let page = bundle("/");
        let frame = bundle("/shell.css");

        assert!(
            page.contains("viewport-fit=cover"),
            "the page asks to be drawn under what the screen cut out"
        );

        // Both frames answer it: the compact one a phone uses, where the panes
        // are one ground edge to edge, and the bento frame, which stands its
        // panes in a margin that is that much more of an edge.
        for edge in ["top", "right", "bottom", "left"] {
            let inset = format!("env(safe-area-inset-{edge})");

            assert_eq!(
                frame.matches(&inset).count(),
                2,
                "both frames keep the {edge} of what the screen cut out"
            );
        }

        // The frame is the one sheet that answers it: a pane, the dock or the
        // phone's nav row padding itself would be a second answer to a question
        // already answered around it.
        let readers: Vec<&str> = BUNDLED
            .iter()
            .filter(|(name, _, _)| name.ends_with(".css"))
            .filter(|(_, _, body)| String::from_utf8_lossy(body).contains("safe-area-inset"))
            .map(|(name, _, _)| *name)
            .collect();

        assert_eq!(
            readers,
            ["/shell.css"],
            "one sheet answers what the screen cut out, and it is the frame"
        );
    }

    #[test]
    fn unlisted_and_unadmitted_paths_do_not_resolve_to_assets() {
        for path in [
            "",
            "/../web.wasm",
            "/%2e%2e/web.wasm",
            "/web.wasm/",
            "/lh.js",
        ] {
            let refused = response(path, FIXTURE);
            assert!(refused.starts_with("HTTP/1.1 404 Not Found\r\n"), "{path}");
            assert!(refused.ends_with("\r\n\r\nnothing here"), "{path}");
        }
        assert!(response("/", &[]).ends_with("\r\n\r\nno web client is served"));
    }
}
