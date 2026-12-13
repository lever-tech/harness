# The desktop wrapper

One window, the page `lh serve` hands out, and a server of the person's — their
own, or one this app starts on this machine and ends with the window: the "page
in the app's own bundle" shape `docs/tauri-prep.md` prepared. The app carries
`crates/web/site` and `lh_web.wasm` and opens them at `tauri://localhost`
(macOS, Linux) or `http://tauri.localhost` (Windows), so every request it makes
to a server is another origin's, with a bearer instead of a cookie.

Open the app and work: there is nothing to start first. Without a `"server"` in
`~/.config/lh/desktop.json` the app starts its own `lh serve`, which is a pipe
to the `lh daemon` every client of this machine shares — so the sessions in the
window are the terminal's and the browser tab's, live, and one `lh daemon` owns
them all.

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
| `src-tauri/src/server.rs` | The `lh` it starts when the ricing names no server: where that binary is, the address it prints, and the one process the window owns. |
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

The tests are the config parser's, the two address builders', and the server's:
where `lh` is found, the address read back from its own line, and the child that
is ended and reaped when the window is.

```sh
nix develop .#desktop -c cargo test --manifest-path desktop/src-tauri/Cargo.toml
```

## The server it starts

A person who has not named a server in their ricing opens the app and works:
the app starts `lh serve --listen 127.0.0.1:0` itself, waits for the address it
prints, and opens the page on it as `index.html?server=<address>`. The port is
the kernel's to pick, so two windows and a dozen runs never contend for one; the
key in the path is what admits the page.

That `lh serve` connects to the `lh daemon` already running — the one the
terminal's sessions are in, starting it if there is none — so the app, the TUI
and a browser tab are clients of one owner, and a session made in any of them
is in all of them. What the app owns is the `lh serve` it started, and only
that: when the last window closes the child is ended and reaped, and the daemon
is left alone, because a terminal's session is still living in it.

Which `lh` it starts, in the order the machine is asked:

| Where | What it is |
| --- | --- |
| `LH_BIN` | What the machine says outright. Not checked: a person who names a binary meant that one. |
| beside the app | A bundle carries both binaries. |
| the checkout's own build | `../../target/debug/lh`, then `../../target/release/lh`, from `CARGO_MANIFEST_DIR` and from this app's own binary: `cargo run --manifest-path desktop/src-tauri/Cargo.toml` works with nothing installed. |
| `PATH` | Last, and only where it holds a program this machine can run. |

Where none of them holds one, the app says so on stderr and opens its bundle
without a server, as it did before there was one — the page then asks to pair.

A startup that fails is not a silent one: one that ended before it printed is
reported with the last lines of its own error stream (`lh: MissingConfiguration:
no configuration at ~/.config/lh/config.yaml` is the first thing to look for on
a machine that has never run `lh config default`), and one that printed nothing
within ten seconds is ended and named.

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
| `server` | none | The server the app opens on, as the page's `?server=`, which `link.mjs` reads once and erases. Without it the app starts a `lh serve` of this machine's and opens that (see above). An address that is not `http` or `https` is refused, with a line on stderr, and the app opens without it — and no server is started for a person who named one. |

The clear ground is the one thing the host writes into the page: a
`data-ground` attribute on the root element, before any of the page's own
scripts run, so the first frame is already the person's. It is an attribute,
not a capability — a string, not IPC. The page's own `theme.js` writes the same
attribute from the device's storage, which is what a browser tab shows; the two
agree because it is one attribute and one meaning.

## The phone: Android and iOS

The same crate, the same page, the same `lh_web.wasm`: `src/lib.rs` is the app
on every platform, `src/main.rs` is the desk's three-line binary, and a phone
loads the library as its own entry (`tauri::mobile_entry_point`). What differs
is what a phone has not got — no `desktop.json` to read and no `lh` to start —
so the phone's app opens on the server it paired with last (`lh.last.v1`), or,
having none, asks which: one field for the address `lh serve --public-url`
prints under its code (`views/reach.mjs`). A `lh://pair?url=…&code=…` link a
camera or a chat opens does the same in one step. The palette's `server` row
switches between paired servers and adds another.

The pieces only a phone has:

| Piece | What it is |
| --- | --- |
| `src-tauri/tauri.android.conf.json`, `tauri.ios.conf.json` | The version a store will take (`0.0.0` is refused), and iOS's floor. |
| `src-tauri/gen/android/` | The Android project, generated by `cargo tauri android init` and then made ours: the launcher icon (the mark, adaptive, with the themed-icon layer), the window's ground before the page paints, the system's back walking the page's history, edge to edge, and the local-network permission Android 17 asks for. Its build outputs and generated sources are ignored. |
| `src-tauri/Info.ios.plist` | Merged into the iOS app's: plain `http` to the person's own server, and the local-network prompt's words. |
| `scripts/android-run` | Builds, installs and starts the app on the phone `adb` sees, or on an emulator it boots when there is none. |

### Android

```sh
nix develop .#android                       # SDK 36/37, NDK 29, JDK 17, Rust's Android targets
sh desktop/make-dist                        # the page, as for the desk
scripts/android-run                         # debug build, installed and started
scripts/android-run release                 # every ABI, unsigned: sign it to ship
```

The `android` shell carries Google's SDK, which is unfree; its licence is
accepted for that shell alone. A phone on USB or on `adb pair` is used when
`adb devices` lists one, and the emulator (`lh`, Android 17, x86_64) otherwise.

The server is the person's, reached as a desk reaches one: `lh serve
--public-url` with whatever stands in front of it (a mesh address, a tunnel, a
proxy). Pairing over plain `http` is allowed by the manifest; Android 17 asks
the person before an app reaches a private address, and the app asks once, when
it opens.

### iOS

iOS builds need macOS with Xcode, so none of it is built or tested here:

```sh
cd desktop/src-tauri
cargo tauri ios init                        # once: gen/apple, which is then ours
cargo tauri ios dev                         # simulator, or a device with a team
cargo tauri ios build                       # with APPLE_DEVELOPMENT_TEAM set
```

`Info.ios.plist` already says what iOS needs of this app (plain `http`, the
local network); `gen/apple` is not in the tree until a Mac generates it, and
its icon set is the step after: `cargo tauri icon` over the mark.

## What a person sees

`app origin: tauri://localhost` on stderr at start, from a build run in a
terminal: it is the origin `serve/http.rs::APP` has to name for the page's own
requests to be read as the app's, and it is the one line to look at first if a
device a new Tauri version targets answers `403 not from this page`. Beside it,
when the app started a server of its own, `local: <lh> at <address>`.

## The loopback address, from the app's own origin

The page is `tauri://localhost` and the server it talks to is `http://127.0.0.1:
<port>/<key>/`: another origin, over `http`, and the one address whose path is
itself the credential. Three things make that a connection rather than a
`offline` banner, and all three are load-bearing:

- the key is the whole of the address's path, so `link.mjs` reads the link as
  one that needs no bearer — the path is the grant (`keyed`);
- the query is read from the page's own address whatever its scheme, or an app's
  bundle would never see the `?server=` it was opened on (`parsed`);
- WebKitGTK registers the `tauri:` scheme as secure and a loopback `http`
  address is a potentially trustworthy origin, so the request is not blocked as
  mixed content — measured on WebKitGTK 2.54: the stream opens from
  `tauri://localhost`, and the page paints the daemon's sessions.
