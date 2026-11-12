//! The embedded page and its build-addressed assets share one manifest.
use crate::http::{self, Stream};
use lh_core::error::Result;
use lh_host::file;

pub(super) const APP_PAGE: &str = "app.html";
const JS: &str = "text/javascript; charset=utf-8";
pub(super) const WASM_ABSENT: &str = "this build of lh serves no WebAssembly client: rebuild with LH_WASM set to a lh-wasm artifact\n";

pub(super) struct Asset {
    pub(super) name: &'static str,
    pub(super) kind: &'static str,
    pub(super) bytes: &'static [u8],
}

// One storage owner, including the optional WASM selected by build.rs.
pub(super) static FILES: [Asset; 9] = [
    Asset {
        name: "app.mjs",
        kind: JS,
        bytes: include_bytes!("../../../web/app.mjs"),
    },
    Asset {
        name: "document.mjs",
        kind: JS,
        bytes: include_bytes!("../../../web/document.mjs"),
    },
    Asset {
        name: "composer.mjs",
        kind: JS,
        bytes: include_bytes!("../../../web/composer.mjs"),
    },
    Asset {
        name: "boot.mjs",
        kind: JS,
        bytes: include_bytes!("../../../web/boot.mjs"),
    },
    Asset {
        name: "transport.mjs",
        kind: JS,
        bytes: include_bytes!("../../../web/transport.mjs"),
    },
    Asset {
        name: "lh.mjs",
        kind: JS,
        bytes: include_bytes!("../../../web/lh.mjs"),
    },
    Asset {
        name: "json.mjs",
        kind: JS,
        bytes: include_bytes!("../../../web/json.mjs"),
    },
    Asset {
        name: "lh.css",
        kind: "text/css; charset=utf-8",
        bytes: include_bytes!("../../../web/lh.css"),
    },
    Asset {
        name: "lh.wasm",
        kind: "application/wasm",
        bytes: include_bytes!(concat!(env!("OUT_DIR"), "/lh.wasm")),
    },
];

pub(super) fn named(name: &str) -> Option<&'static Asset> {
    FILES.iter().find(|asset| asset.name == name)
}

pub(super) fn version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        let mut manifest = Vec::new();
        for asset in &FILES {
            for field in [asset.name.as_bytes(), asset.kind.as_bytes()] {
                manifest.extend_from_slice(&(field.len() as u64).to_le_bytes());
                manifest.extend_from_slice(field);
            }
            manifest.extend_from_slice(&file::sha256(asset.bytes));
        }
        lh_core::digest::hex(&file::sha256(&manifest))
    })
}

pub(super) fn at(path: &str) -> Option<&'static Asset> {
    let rest = path.strip_prefix("/assets/")?;
    let (hash, name) = rest.split_once('/')?;
    (hash == version()).then(|| named(name)).flatten()
}

pub(super) fn serve(stream: &mut Stream, asset: &Asset, cached: Option<&str>) -> Result<()> {
    if asset.name == "lh.wasm" && asset.bytes.is_empty() {
        return http::missing_asset(stream, WASM_ABSENT);
    }
    http::asset(stream, asset.kind, asset.bytes, cached)
}

fn page(html: &str) -> String {
    html.replace("@ASSETS@", &format!("/assets/{}", version()))
}

pub(super) fn boot(id: &str) -> String {
    page(&BOOT.replace("@SESSION@", id))
}

pub(super) fn app(proxy: bool) -> String {
    let html = APP
        .replace("@PROGRAM@", lh_host::NAME)
        .replace("@TITLE@", lh_host::TITLE)
        .replace("@VERSION@", lh_host::VERSION);
    let html = if proxy {
        html.replace("content=\"capability\"", "content=\"proxy\"")
    } else {
        html
    };
    page(&html)
}

const BOOT: &str = r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="lh-session" content="@SESSION@">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>lh</title>
<body>
<p>opening the session…</p>
<script type="module" src="@ASSETS@/boot.mjs"></script>
</body>
</html>
"#;

const APP: &str = r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="lh-access" content="capability">
<meta name="lh-program" content="@PROGRAM@">
<meta name="lh-title" content="@TITLE@">
<meta name="lh-version" content="@VERSION@">
<meta name="viewport" content="width=device-width, initial-scale=1, interactive-widget=resizes-content">
<title>lh</title>
<link rel="stylesheet" href="@ASSETS@/lh.css">
<body>
<div id="lh"></div>
<noscript>this page needs JavaScript: the session is a document the browser draws.</noscript>
<script type="module" src="@ASSETS@/app.mjs"></script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_has_unique_names_and_all_relative_module_dependencies() {
        for (index, asset) in FILES.iter().enumerate() {
            assert!(FILES[..index].iter().all(|other| other.name != asset.name));
            if !asset.name.ends_with(".mjs") {
                continue;
            }
            let source = std::str::from_utf8(asset.bytes).unwrap();
            // Relative module and WASM literals must resolve in this same bundle.
            for literal in source.split(['\"', '\'']) {
                if let Some(name) = literal.strip_prefix("./") {
                    assert!(named(name).is_some(), "{} needs {name}", asset.name);
                }
            }
        }
    }

    #[test]
    fn only_exact_build_paths_resolve_and_wasm_has_one_storage_owner() {
        for asset in &FILES {
            let path = format!("/assets/{}/{}", version(), asset.name);
            assert!(std::ptr::eq(at(&path).unwrap(), asset));
            assert!(at(&format!("/assets/stale/{}", asset.name)).is_none());
            assert!(at(&format!("/{0}", asset.name)).is_none());
            assert!(at(&format!("{path}/extra")).is_none());
        }
        assert!(at(&format!("/assets/{}/../lh.wasm", version())).is_none());
    }
}
