Reaching sessions from another machine, a browser, or an app.
Decisions, measured costs, untested paths, and the remaining work.

## Why is SSH not enough?

The owner: "No, I need to be able to access via web or client app, as on
many devices I simply can't dirrectly connect via ssh or it's too
troublesome." [D-53] The page must be as capable as the terminal without
becoming another product. Desktop and mobile Tauri shells are in scope.

## Who supplies reach and identity?

- The owner on reach: "agree. I think we should keep it simple and also
  allow user to bring their own solutions if needed allowing them to choose
  the level of complexity and functionality based on their needs. Our
  harness though must be extremely frandly to mix with and such sort of
  softare and to build services, authorization, statistic boards, etc from
  it." [D-59]
- On identity: "I'm not sure if there is a point. Isn't it's something that
  could be done by the user on top of harness?" [D-59] Pairing codes, device
  accounts and cookies from the remote design are dropped, not pending.
- Reach, TLS and admission belong to the proxy or tunnel in front. lh keeps
  only local admission: a key in a loopback URL or a private Unix socket.
  `serve.rs` refuses network listeners. Network membership is not identity.
- Tailscale, Caddy, Cloudflare Tunnel and SSH forwarding are candidates,
  not qualified recipes. Tailscale's documented HTTP upstream is loopback,
  not a Unix socket: <https://tailscale.com/docs/reference/tailscale-cli/serve>.
- Embedding iroh is rejected: resolving its normal/build dependency graph
  adds 216 packages, including Tokio, for reach still dependent on relays.
  Source: <https://crates.io/crates/iroh/1.4.1>.

## Why keep two ways to carry the same lines?

- `--host COMMAND` and `lh pipe` let an existing carrier supply reach and
  admission without a local daemon. `daemon/src/client.rs` runs the carrier
  through `/bin/sh`; `cli/pipe.rs` relays bytes without interpreting them.
  Both ends check protocol compatibility. There is no fleet federation.
- The browser uses the same `Up` and `Down` lines. `cli/serve.rs` and
  `serve/http.rs` join each event stream to a daemon connection. They do not
  interpret the messages. A dead HTTP process does not own accepted work.
- Events down and ordered posts up avoid WebSocket handshake, masking and
  proxy upgrade support. They do not prove that a proxy avoids buffering.
  The browser serializes posts; the bridge never retries a lost mutation.
- Keep the cross-site stream-request refusal on every new session route.
  A browser can carry proxy admission even for a request another page made.
- Keep reconnect in the shared view, not a second browser state machine.
  `lh.js` aborts after 45 s of silence, including keepalives sent every 15 s.
  This is not evidence that a suspended phone keeps running timers or JS.

## Why compile the view instead of replacing it?

- `crates/page` uses the terminal's `lh_view::app::App`. Two JSON exports
  leave browser effects and DOM painting to a framework-free `web/lh.js`.
  One behaviour avoids divergent commands, approvals and session identities.
  Server-side input adds network latency; a JS rewrite duplicates the reducer.
- `crates/lh/build.rs` builds the module offline with the same lockfile and
  embeds it. The separate target directory avoids the outer Cargo lock;
  host compiler flags and wrappers must not leak into the WebAssembly build.
- Rows are the foundation, not the intended default. The owner wants native
  page elements with a terminal-look toggle: "Make sure it is lean, coherent
  and lightweight so users do not need to instal megabytes of wasm binaries
  first to get it work." [D-59]
- The phone roster is intended as the first screen; on a wide page it stands
  beside the conversation. This is not implemented by painting terminal rows.

## What does the app cost beyond a window?

- The chosen app is a shell on the same page and owner, not another session
  store. Mobile is a remote client: Tauri's shell plugin supports opening
  URLs on phones, not spawning the desktop runtime.
  Source: <https://v2.tauri.app/plugin/shell/>.
- Remote page content must receive no local shell or filesystem capabilities.
  Source: <https://v2.tauri.app/security/capabilities/>.
- Platform prerequisites differ: Linux needs WebKitGTK/system libraries;
  Windows needs its build tools and WebView2; macOS uses Xcode tooling.
  iOS needs full Xcode; Android needs JDK, SDK, NDK and Gradle. Signing and
  distribution are separate from compilation.
  Source: <https://v2.tauri.app/start/prerequisites/>.
- An unsigned Tauri 2.12.5 attach spike built and passed offline file-input
  tests on aarch64-darwin without a GUI session. Its measured Nix closure is
  50,086,024 bytes, excluding macOS frameworks, not an APK/IPA or app size.
  No live WKWebView attachment or signed distribution is qualified; the
  spike is not a shipped app in the rewritten workspace.
- Native notifications do not supply remote push. iOS web push requires a
  Home Screen web app and permission requested after user interaction.
  Source: <https://webkit.org/blog/13878/web-push-for-web-apps-on-ios-and-ipados/>.

## What remains at the command boundary?

- Terminal reconnect through `--host` still blocks input while connecting,
  for up to 30 s. Move connection work off the UI path before promising
  seamless remote recovery. A local path sent on creation must exist there.
- Commands inherit the daemon's environment, which depends on who starts
  it, not the remote client's. A browser has no shell environment to send.
  Decide the environment contract with remote directory/profile selection.
  `BASH_ENV` and `ENV` intentionally remain for commands; credential launchers
  remove them to keep startup output out of keys. [X90]
- A path-discovery interface for sandbox setup and a launcher recipe remain
  open. Trying `websocketd lh pipe` is an unqualified carrier experiment,
  not a reason to add a second built-in browser protocol. [X118]

## What is left, in order?

1. **Real devices and carriers.** Nothing is tried outside headless Chrome
   on the development machine: no real device and no carrier. For each
   carrier, check event buffering, stream survival, backgrounding and return
   on a phone, including the 45 s watchdog. Put each working recipe in the
   manual in two or three lines. This live check needs the owner on a phone.
2. **The native page.** Export `lh_view` conversation blocks beside rows
   (`crates/view/src/page`, `outline`), including role, spans and state.
   Let the browser wrap, scroll, select text and follow links. Give the phone
   its own keyboard, a real draft text field and question buttons. Keep key
   and tap meaning in the reducer. Start with reading, answering `allow?`,
   sending a prompt and moving between sessions needing attention. Keep rows
   as the toggle.
3. **Size.** The foundation release module measures 1,143,412 bytes raw and
   328,779 bytes with gzip. Find the large parts before cutting, using
   `twiggy` or `wasm-objdump` through Nix. Candidates are `serde_json`,
   Markdown, width tables and formatting. Do not add an lh compressor:
   document compression at the proxy.
4. **Missing page actions.** `Edit` and `Read` return "a page has no editor
   to open": show text in the page and edit it in a text field. Initial
   creation uses the daemon's default profile and sends an empty directory,
   which selects the host's home. Decide remote profile/directory selection
   with the environment contract.
   The shared new-session menu already accepts a profile. Finish row-view
   copy and selection, links, notifications with permission asked on a tap,
   never at load, and the mark as the page icon.
5. **The app.** A Tauri window opens a running `lh serve` address or starts
   `lh pipe` and speaks its lines directly, without device-side HTTP. On a
   phone the host is elsewhere, so use the address. Keep the shell free of
   product logic. Build this second toolchain outside the main workspace so
   ordinary lh builds do not acquire it.
6. **The manual.** Expand the current `cli/help.rs` note into a `serve`
   section. Add `lh serve` to the unattended-host launcher recipe with
   `--rest 0`.
