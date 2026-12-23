//! The page and its files, at exact paths inside the admitted prefix.
use super::http;
use std::io::{self, Write};

/// One file of the page.
pub(super) struct Asset {
    pub(super) path: &'static str,
    pub(super) kind: &'static str,
    /// The body is packed by gzip, which every browser that runs the page
    /// unpacks.
    pub(super) packed: bool,
    pub(super) body: &'static [u8],
}

/// Every file `LH_WEB_DIR` held when this was built, as `build.rs` found them:
/// none without the `web` feature.
pub(super) const BUNDLED: &[Asset] = include!(concat!(env!("OUT_DIR"), "/assets.rs"));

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
    if let Some(asset) = assets.iter().find(|asset| asset.path == path) {
        let Asset { kind, body, .. } = asset;

        if path == "/" {
            return http::asset(out, kind, extra, body);
        }

        let tag = http::etag(body);

        if if_none_match.is_some_and(|header| http::matches_etag(header, &tag)) {
            return http::not_modified(out, &tag, extra);
        }

        return http::cached_asset(out, kind, &tag, asset.packed, extra, body);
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

    const fn asset(path: &'static str, kind: &'static str, body: &'static [u8]) -> Asset {
        Asset {
            path,
            kind,
            packed: false,
            body,
        }
    }

    const FIXTURE: &[Asset] = &[
        asset("/", "text/html; charset=utf-8", b"<!doctype html>"),
        asset("/lh.wasm", "application/wasm", b"module"),
        asset("/fonts/Inter.woff2", "font/woff2", b"wOF2"),
        Asset {
            packed: true,
            ..asset("/lh.mjs", "text/javascript; charset=utf-8", b"packed")
        },
    ];

    #[cfg(feature = "web")]
    fn bundled(path: &str) -> &'static Asset {
        BUNDLED
            .iter()
            .find(|asset| asset.path == path)
            .unwrap_or_else(|| panic!("{path} is bundled"))
    }

    #[cfg(feature = "web")]
    fn words(path: &str) -> &'static str {
        std::str::from_utf8(bundled(path).body).expect("text")
    }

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

        let wasm = response("/lh.wasm", FIXTURE);
        let tag = http::etag(b"module");
        assert!(wasm.starts_with("HTTP/1.1 200 OK\r\ncontent-type: application/wasm\r\n"));
        assert!(wasm.contains("cache-control: private, no-cache\r\n"));
        assert!(wasm.contains(&format!("etag: {tag}\r\n")));
        assert!(wasm.ends_with("\r\n\r\nmodule"));

        let cached = response_with("/lh.wasm", FIXTURE, Some(&tag));
        assert!(cached.starts_with("HTTP/1.1 304 Not Modified\r\n"));
        assert!(cached.contains(&format!("etag: {tag}\r\n")));
        assert!(cached.ends_with("\r\n\r\n"));

        // A font is served as a font, and the policy lets the page load it
        // from no other origin.
        let font = response("/fonts/Inter.woff2", FIXTURE);
        assert!(font.starts_with("HTTP/1.1 200 OK\r\ncontent-type: font/woff2\r\n"));
        assert!(font.contains("font-src 'self';"));
        assert!(font.ends_with("\r\n\r\nwOF2"));

        // A packed file says so, and one that is not says nothing.
        assert!(response("/lh.mjs", FIXTURE).contains("content-encoding: gzip\r\n"));
        assert!(!wasm.contains("content-encoding"));

        // The manifest and its icons come from this origin and no other.
        assert!(page.contains("manifest-src 'self';"));
        assert!(page.contains("img-src 'self' data: blob:;"));
    }

    /// Everything the manifest and the page name for a home screen is served,
    /// under a path relative to the page, so a server mounted under a prefix
    /// installs too — and that whole list, and no other file, is what a public
    /// mount answers to a request that carries no credential.
    #[cfg(feature = "web")]
    #[test]
    fn what_a_home_screen_installs_is_bundled() {
        let served = |path: &str| BUNDLED.iter().any(|asset| asset.path == path);
        let manifest: serde_json::Value =
            serde_json::from_str(words("/manifest.webmanifest")).expect("JSON");

        assert_eq!(manifest["start_url"], "./");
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

        let page = words("/");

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

    /// Everything the page's document and its script ask for at a start is
    /// served, and what is large among it is packed.
    #[cfg(feature = "web")]
    #[test]
    fn what_the_page_starts_from_is_bundled() {
        let page = words("/");

        for href in ["page.css", "lh.js", "lh_bg.wasm"] {
            assert!(page.contains(&format!("href=\"{href}\"")), "{href}");
            bundled(&format!("/{href}"));
        }
        assert!(page.contains("src=\"start.mjs\""));
        assert!(words("/start.mjs").contains("'./lh.js'"));

        // The page asks to be drawn under what the screen cut out, and the
        // client keeps clear of it.
        assert!(page.contains("viewport-fit=cover"));

        let module = bundled("/lh_bg.wasm");
        assert!(module.packed, "a phone downloads it");
        assert_eq!(module.kind, "application/wasm");
        assert_eq!(&module.body[..2], b"\x1f\x8b", "gzip's own mark");

        for face in ["Inter", "Inter-Italic", "JetBrainsMono"] {
            bundled(&format!("/fonts/{face}.woff2"));
        }
    }

    #[test]
    fn unlisted_and_unadmitted_paths_do_not_resolve_to_assets() {
        for path in [
            "",
            "/../lh.wasm",
            "/%2e%2e/lh.wasm",
            "/lh.wasm/",
            "/lh.mjs.gz",
        ] {
            let refused = response(path, FIXTURE);
            assert!(refused.starts_with("HTTP/1.1 404 Not Found\r\n"), "{path}");
            assert!(refused.ends_with("\r\n\r\nnothing here"), "{path}");
        }
        assert!(response("/", &[]).ends_with("\r\n\r\nno web client is served"));
    }
}
