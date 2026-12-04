# The desktop wrapper

One window, the page `lh serve` hands out, and the person's own server: the
"page in the app's own bundle" shape `docs/tauri-prep.md` prepared. The app
carries `crates/web/site` and `lh_web.wasm` and opens them at
`tauri://localhost` (macOS, Linux) or `http://tauri.localhost` (Windows), so
every request it makes to a server is another origin's, with a bearer instead
of a cookie.

The page needs **no Tauri capability**: it fetches its own server with the
platform's `fetch`, and no command of the shell's reaches it. That is why there
is no `capabilities/` file here, no `withGlobalTauri`, and no `shell`, `http`,
`fs` or `process` plugin: the shell is a window, a page and a deep link.

## The pieces

| Piece | What it is |
| --- | --- |
| `make-dist` | What the app carries: `crates/web/site` and the module `scripts/web-wasm` builds, assembled into `dist/`. Neither is edited here. |
| `src-tauri/tauri.conf.json` | The bundle: the page's directory, the CSP `lh serve` itself sends, the `lh` deep-link scheme. Its `windows` list is empty; the window is built in code, from `desktop.json`. |
| `src-tauri/src/main.rs` | The window, its title and knobs, and the deep link (`lh://pair?url=…&code=…` becomes the page's `?server=` and `?pair=`). |
| `src-tauri/src/config.rs` | The person's ricing, `~/.config/lh/desktop.json`, and the one line it writes into the page. |
| `src-tauri/icons/` | The window's and the bundle's icons: the mark the page draws, in white on the ground's black, at 32, 128, 256 and 512 px. Generated from that 16 by 16 path, not drawn by hand; macOS `.icns` and Windows `.ico` are what `cargo tauri icon` adds when those bundles are built. |

`src-tauri` is **not** a member of the repository's workspace: it is its own
Cargo project (that is what its `[workspace]` table says), with its own
`Cargo.lock`, and `crates/` never builds Tauri.

## Building it

The page first, then the app. On NixOS, the `desktop` dev shell is the one with
WebKitGTK's `pkg-config` files and libraries on the environment:

```sh
nix develop -c sh desktop/make-dist        # dist/index.html, dist/web.wasm
nix develop .#desktop -c \
  cargo build --manifest-path desktop/src-tauri/Cargo.toml
nix develop .#desktop -c \
  cargo run --manifest-path desktop/src-tauri/Cargo.toml
```

`make-dist` needs only `cargo` (and the `wasm32-unknown-unknown` target); the
app itself needs the `desktop` shell, whose `pkg-config` finds WebKitGTK.
`cargo build` does not run `make-dist` — only the `tauri` CLI runs the config's
hooks — and `generate_context!` refuses a `frontendDist` that is not there: run
the first line whenever `dist/` is missing.

The tests are the config parser's and the two address builders':

```sh
nix develop .#desktop -c cargo test --manifest-path desktop/src-tauri/Cargo.toml
```

## The ricing: `~/.config/lh/desktop.json`

Read once, at start, from `$XDG_CONFIG_HOME/lh/desktop.json` and falling back
to `~/.config/lh/desktop.json`. Every field is optional, an absent field is its
default, and no file at all is the same as an empty one. A field that is
misspelled, of the wrong type, or not one of the two grounds is refused by name
on stderr and the defaults are used: a ricing silently ignored is worse than one
refused.

```json
{
  "ground": "clear",
  "width": 1400,
  "height": 900,
  "decorations": false,
  "server": "https://lh.example.com/k/"
}
```

| Field | Default | What it does |
| --- | --- | --- |
| `ground` | `"solid"` | `"clear"` makes the window see-through and puts `data-ground="clear"` on the document's root, so the person's wallpaper is what the page's ground would have covered: the rules stay whole, the surfaces keep 88 % of themselves. `"solid"` is the page's own ground, and nothing is written into the page. |
| `width`, `height` | `1200`, `800` | The window's size, in logical pixels. |
| `decorations` | `true` | The window manager's frame; `false` is the flush window. |
| `server` | none | The server the app opens on, as the page's `?server=`, which `link.mjs` reads once and erases. Without it the page opens its own bundle and asks to pair. An address that is not `http` or `https` is refused, with a line on stderr, and the app opens without it. |

The clear ground is the one thing the host writes into the page: a
`data-ground` attribute on the root element, before any of the page's own
scripts run, so the first frame is already the person's. It is an attribute,
not a capability — a string, not IPC. The page's own `theme.js` writes the same
attribute from the device's storage, which is what a browser tab shows; the two
agree because it is one attribute and one meaning.

## What a person sees

`app origin: tauri://localhost` on stderr at start, from a build run in a
terminal: it is the origin `serve/http.rs::APP` has to name for the page's own
requests to be read as the app's, and it is the one line to look at first if a
device a new Tauri version targets answers `403 not from this page`.
