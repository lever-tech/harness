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
- The native page uses a 45 s silence watchdog with the bridge's 15 s
  keepalives. Browser suspension still needs an actual device test.

## What can the native page reuse?

- `mk build-web` builds `target/release/lh` with the native page. Run
  `target/release/lh serve` and open its printed address privately, with
  the trailing slash. The ordinary Cargo build still serves the HTTP
  bridge only. The virtual terminal grid and its toggle stay removed.
- The pre-rewrite client did render semantic DOM, including a native
  composer, Markdown blocks, and call and approval controls. See
  `62ef59a:web/{composer,document,app}.mjs` and the old audit at
  `6b0537c:docs/overhaul/web.md`. They are references; their endpoints and
  reducer differ from the current daemon's.
- The rewrite retains the `Up`/`Down` protocol, `lh_session::protocol::Mirror`
  and portable view types. `lh-web` projects semantic blocks and the same
  session order as the TUI. The browser wraps, scrolls and edits. Narrow
  pages open at the roster; wide pages show it beside the conversation.
  The conversation renders assistant Markdown, folds technical activity and
  puts the composer at the end of the thread. Deeper tool inspection is open.
- The removed grid compiled `lh_view::app::App` into a Wasm module:
  1,143,412 bytes raw and 328,779 bytes with gzip in release. That measures
  the old grid, not a size requirement for the native page.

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
  The source is in `62ef59a:desktop/`; the rewrite removed it in `82f4417`.
  It took a private startup file from the old `lh serve`, opened its page,
  stayed on that origin, and gave the page no Tauri capabilities. It had no
  sidecar. Live WKWebView attachment, mobile builds and signed distribution
  were not tested.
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

## What did the browser smoke test establish?

The native browser smoke starts a scratch daemon and a local fake provider:

```sh
mk build-web
node docs/kit/web/smoke.mjs target/release/lh /path/to/chromium
```

Chromium 156 passed the workflow at desktop and phone widths. A newly made
draft stayed out of the roster until its first prompt. The second tab
picked up the running session through a loopback proxy mounted at a path
prefix. A forced stream drop caught up without duplicating the prompt or
provider request. The provider released the held reply after both tabs
closed, and a fresh tab showed the result. Switching restored the draft,
selection and transcript position on a saved session.
The smoke checks Stop, the draft limits, Markdown structure and link safety,
folded tool output, and approval with the full call visible. This does not
qualify a soft keyboard, backgrounding or a remote carrier.

The `mk build-web` module with Markdown measures 1,136,012 bytes. The bridge
serves it uncompressed. For an interactive test against a local fake, run
`python3 docs/kit/web/phone.py --lh target/release/lh`. Keep the keyed URL
private. The fixture releases its held reply on Enter or after two minutes.

## What remains open?

See the [native web client plan](web-client-plan.md) for the implementation
sequence and acceptance checks.

1. **Phone qualification.** Check the soft keyboard, touch selection,
   background and return, then test a forced disconnect through the carrier.
2. **Everyday web actions.** Add the queue controls, recall and attached
   files, history search and browser equivalents for Read and
   Edit. A browser-created session takes a configured profile and a path
   on the daemon host; leave notifications for a demonstrated need.
3. **App.** Reuse the native page in a thin Tauri window. First qualify
   attachment in a real WebView. On desktop, opening a running `lh serve`
   address is the smaller step; `lh pipe` is a possible local host path,
   not part of the old spike. On mobile use a remote host. Keep the app
   toolchain outside the main workspace. The page's side of that shell — the
   origins it is loaded from and asks, the preflight, the safe-area insets, and
   the bearer pairing kept per server — is [prepared and written down](../tauri-prep.md).
4. **Manual.** Document qualified carriers and the unattended-host recipe
   with `lh serve` and daemon `--rest 0`.
