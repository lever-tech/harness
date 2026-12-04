Preparing `lever/harness` for a desktop and mobile Tauri v2 shell.

What the wrapper is, what already stood ready, what was changed for it, and the
one thin window that remains. Nothing here adds a Tauri crate to the workspace:
the app lives in `desktop/`, outside `Cargo.toml`'s members, and wraps what
`lh serve` already hands out.

## Two shapes, and which one this prepares

1. **The served page in a window.** The webview opens
   `https://host/k/` — the address `lh serve` printed. The page is same-origin
   with the server it talks to, so its cookie carries the credential and no
   cross-origin rule applies. This is the smaller desktop step and needs no code
   here. It cannot be the phone's shape: a phone has no browser jar of that
   site, and the person's server is behind a carrier.
2. **The page in the app's own bundle.** The app carries `crates/web/site` and
   `lh_web.wasm` and loads them from `tauri://localhost` (macOS, iOS, Linux) or
   `http://tauri.localhost` (Windows, Android). The servers are other origins;
   the app carries a **bearer** it paired for and no cookie, and keeps one token
   per server, so one app holds many servers.

This work makes shape 2 ready, because it is the one a phone needs. Shape 1
stays the fallback for a quick desktop window, and needs none of it.

## What already stood ready

| Readiness | State before this change | Where |
| --- | --- | --- |
| The page asks to be drawn under the screen's cut-outs | present: `viewport-fit=cover, interactive-widget=resizes-content` | `crates/web/site/index.html` |
| Clear ground for a transparent window | present: `data-ground="clear"` turns the ground transparent, keeps rules whole, surfaces at 88 % | `shell.css`, `theme.js`, `prefs.rs` (`ground`) |
| A person's ground choice reaches the page | present: the server's `ground` pref wins over the device's copy | `web.mjs` `applyPreferences` |
| Pairing | present: codes worth a minute, `/pair/{code}` spends one, grants in one readable file, 32 devices | `serve/pair.rs`, `serve.rs` `pair()` |
| A code traded for a **bearer** | present: `Accept: application/json` answers `{token, server_url, label}` and sets no cookie | `serve.rs` `pair()` |
| Bearer admitted from any origin | present: a header is not ambient, so `admit` tries the bearer before anything the browser says | `serve.rs` `admit` |
| A stream a bearer can ride | present: `fetch` + `text/event-stream` (`EventSource` could send no header) | `transport.mjs` |
| The key in the path | present: a loopback URL's key still admits, unchanged | `serve.rs` `admit` |

## What was not ready, and was changed here

- **The app's origin was another site's.** `Origin: tauri://localhost` matched
  no host, so every request from the app's own bundle was `foreign`: the page's
  events stream, its uploads and its setting writes were refused `403 not from
  this page`, and pairing with a code was refused too. Worse for a phone: a
  webview calls its own bundle's request one of another site's
  (`Sec-Fetch-Site: cross-site`), which was read before the origin.
  Now `http.rs` has one notion of where a request is from — `Site::Own`,
  `Site::App(origin)`, `Site::Another` — and the app's origin is read before
  anything else the browser says. The origins are a fixed list (`http::APP`):
  `tauri://localhost`, `http://tauri.localhost`, `https://tauri.localhost`.
- **No answer could be read cross-origin.** No answer carried
  `access-control-allow-origin`, and `OPTIONS` was answered as no path at all.
  Now a request from the app's page is answered with its own origin back and
  `vary: origin`, and a preflight is answered before any credential is looked
  for (`access-control-allow-methods`, `access-control-allow-headers`,
  `access-control-max-age`). The stream's own answer says it too.
- **No cookie is read cross-origin.** `access-control-allow-credentials` is
  never said, and a cookie is honoured on this server's own page alone: a
  request from the app's bundle carries a bearer or nothing.
- **The frame was flush with the screen edges.** `env(safe-area-inset-*)` was
  read in one place only (the swipe edge), so the head went under a notch and
  the dock and the phone's nav row under the home indicator. `shell.css` now
  keeps the room each edge asks for on `#app`, and adds it to the islands' frame
  margin. `env()` is 0 on a desk, so nothing moved for a browser.
- **The app could not pair.** `link.mjs` erased `?pair=` and never spent it, and
  `keep()` held the token in memory only: a reload lost the credential. Now the
  code is kept as `pending`, `pair()` trades it for a bearer and writes the
  token down under that server's origin, and `web.mjs` pairs before it opens a
  stream. One app, many servers, each under its own address.
- **The bundled-font test panicked** under `--features web`: its response helper
  ran `String::from_utf8` over a `.woff2`. The helper now returns the answer's
  bytes, and a test reads a head as text and a body as the bytes it was served
  from (`serve.rs` tests, `words()` and `split()`).

## The shell: ~200 lines, four jobs

A window, a page, a deep link, and the person's ricing, and nothing else. The
page needs **no Tauri capability**: it fetches its own server with the
platform's `fetch`, and no command of the shell's reaches it.

### 1. What the app carries: `desktop/make-dist`

```sh
#!/bin/sh
# What the app carries: the page `lh serve` hands out, and the module the
# portable crates compile to. Neither is edited here.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
dist="$root/desktop/dist"

# The module the browser builds are: the repository's own recipe, with its
# linker, strip and LTO, rather than a second copy of them here.
sh "$root/scripts/web-wasm" "$root/target"

rm -rf "$dist"
mkdir -p "$dist"
cp -R "$root/crates/web/site/." "$dist/"
cp "$root/target/wasm32-unknown-unknown/release/lh_web.wasm" "$dist/web.wasm"
rm -f "$dist/AGENTS.md"
```

`frontendDist` is that `dist/`; the page's relative `web.wasm`, its sheets and
its modules then resolve at the app's origin, exactly as served.

### 2. `desktop/tauri.conf.json`, the parts that matter

```json
{
  "productName": "lever harness",
  "identifier": "tech.lever.harness",
  "build": {
    "beforeDevCommand": "sh make-dist",
    "beforeBuildCommand": "sh make-dist",
    "frontendDist": "../dist"
  },
  "app": {
    "withGlobalTauri": false,
    "macOSPrivateApi": true,
    "windows": [],
    "security": {
      "csp": "default-src 'none'; img-src 'self' data:; font-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    }
  },
  "bundle": { "active": true, "targets": "all", "icon": ["icons/…"] },
  "plugins": { "deep-link": { "desktop": { "schemes": ["lh"] } } }
}
```

- `connect-src http: https:` because the servers are the person's, not ours: the
  list is not knowable at build time. Everything else is the policy `lh serve`
  itself sends (`serve/http.rs::asset`).
- **Both hooks are `sh make-dist`, not `sh desktop/make-dist`.** `tauri-cli`
  runs a hook in the frontend directory, and with no `package.json` in this
  repository that is `src-tauri`'s parent, `desktop/`. A path from the
  repository's root is a hook that fails there.
- **`windows` is empty.** The window is built in code, from the person's ricing
  (`desktop/src-tauri/src/config.rs`): its size, its frame and its transparency
  are theirs. A window named here as well would be a second one with the same
  label.
- `macOSPrivateApi` is what a transparent window on macOS is made of, and the
  `tauri` dependency must name the matching `macos-private-api` feature: the
  build script refuses a config that asks for one without the other, on every
  platform.
- **No `capabilities` file is needed.** The app grants its page nothing, which is
  what `docs/research/remote.md` already asks of remote content.

### 3. `desktop/src-tauri/src/main.rs`, and the person's ricing

Four jobs and a config read before any of them: a window, its knobs, its page,
and a deep link.

The knobs are `~/.config/lh/desktop.json` (`$XDG_CONFIG_HOME/lh/desktop.json`
first), whose fields are all optional — `ground`, `width`, `height`,
`decorations`, `server` — and whose table, defaults and example are
`desktop/README.md`. A field that is misspelled, of the wrong type, or not one
of the two grounds is refused by name on stderr and the defaults are used.

- **The clear ground** is the one thing the host writes into the page:
  `initialization_script("document.documentElement.dataset.ground='clear';")`,
  run before any of the page's own scripts, so the first frame is already the
  person's. It is an attribute and not a capability, and it is the attribute
  `theme.js` writes from the device's storage in a browser tab: one attribute,
  one meaning, whichever side said it.
- **The server** the person named is handed to the page as the `?server=` it
  already reads, percent-encoded so an `&`, a `#` or a `+` inside the address
  stays inside its value. One that is not an `http` address is refused with a
  line on stderr, and the app opens without it.
- **The app's origin** is printed once at start, from
  `window.url()?.origin().ascii_serialization()`: the origin `http::APP` has to
  name, and the first line to look at when a version renames one.
- **The deep link** is unchanged in shape: `lh://pair?url=<server>&code=<code>`
  becomes the two parameters the page already boots on, `?server=` and `?pair=`,
  and a link that names no `http` address, or carries no code, is not one. Both
  are erased from the address bar as the page reads them, so the last link wins
  and the page's own address stays clean.

The page does the rest: `Link.boot` reads `?server=` for the address and keeps
`?pair=` as the code, `Link.pair` spends it for a bearer and writes the token
down for that origin, and `web.mjs` pairs before its first request. Both
parameters are erased from the address bar as they are read.

A **link the person is handed** is therefore
`lh://pair?url=https%3A%2F%2Flh.example.com%2Fk%2F&code=ABCD...`, which the
terminal can print beside the QR code the browser scans.

### 4. The phone

- **Android.** The app's origin is `http://tauri.localhost`, one of `http::APP`.
  A carrier that is plain `http` needs `android:usesCleartextTraffic="true"` (or a
  network security config for that host) in the shell's manifest: the page
  cannot ask for it. `viewport-fit=cover` plus `env(safe-area-inset-*)` is what
  keeps the composer off the gesture bar — the shell must let the WebView draw
  edge to edge for those to be non-zero.
- **iOS.** The origin is `tauri://localhost`. An `http` carrier needs an ATS
  exception in `Info.plist`; `WKWebView` reports the safe-area insets to CSS
  itself.
- Neither builds in this workspace, and neither was tested on a device here: see
  what remains open.

## What the shell must not do

- No `shell`, `fs`, `http` or `process` permission. The page fetches its own
  server; a Tauri `http` plugin would put the bearer through the shell.
- No `withGlobalTauri`.
- No second protocol: the page's lines are the daemon's, carried through the
  same `Up`/`Down` as the terminal's.
- No HTML injected into the page: everything the server says is text.

## What remains open

1. **A device test.** The shell builds and its own tests pass
   (`cargo build` and `cargo test` in `desktop/src-tauri`, 15 tests: the
   `desktop.json` parser, the clear ground's script, and the two address
   builders), and `desktop/make-dist` assembles the page it carries. No webview
   ran here: the safe-area insets, a transparent window, the deep link and the
   preflight are covered by a unit test, not by a screen: `serve/http.rs`
   (`Site`, the preflight's heads), `serve.rs` (an app pairing, reading and
   refusing a cookie), `serve/assets.rs` (the insets in the frame the page
   links). The rest is read, not run.
2. **The app origin on the pinned Tauri version.** `http::APP` holds the three
   origins the v2 docs name. The shell prints the page's origin at start,
   and a fourth line in `APP` is the whole of the change if a version renames
   one. One case would break the shape, and only a device settles it: a webview
   that sent `Origin: null` for its own bundle's requests (an opaque origin)
   would be read as another site's, and its answers would carry no origin. `null`
   is not added to `APP`: every sandboxed frame has that origin, and admitting it
   would admit them. The preflight is the first thing to look at on a device: it
   is answered from the origin alone, so it either carries
   `access-control-allow-origin` back or nothing at all.
3. **A preflight admits nothing, so it tells no one anything.** The origins are
   a fixed list, and the same origins any Tauri app has: another app on the same
   machine can claim `tauri://localhost`, and is then answered as the app's page
   is. It reads only what a bearer it paired for admits, and without one it is
   answered `401` — which is what a program can already get by asking.
4. **A body past `BODY_LIMIT` is answered without the origin**, since the head
   was refused before it named one: the app sees a network error for an
   attachment over 8 MiB instead of a `413`.
5. **The server switcher UI is not built.** `link.mjs` keeps one token per
   origin and `?server=` switches between them; the list a switcher needs is the
   `lh.link.v1:*` keys `keep()` writes, and enumerating them is the one hook
   left to add when the UI lands.
6. **Notifications, backgrounding and a suspended stream** are not addressed
   here; `docs/research/remote.md` keeps the phone qualification open.
