// `/`: the capability hop. The startup link's fragment is the only secret a
// tab is given; this page hands it to the session's own page, which stores it
// and strips it from the URL before it makes a request.
const CAPABILITY = /^[A-Za-z0-9_-]{43}$/;
/** A session id may hold a parent: `/s/parent/child/` is one page. */
const SESSION = /^(?:[A-Za-z0-9_-][A-Za-z0-9_.-]*\/)*[A-Za-z0-9_-][A-Za-z0-9_.-]*$/;

/** Where the hop goes, or `null` when there is no session to go to. */
export function target(location = globalThis.location, document = globalThis.document) {
  const meta = document?.querySelector?.('meta[name="lh-session"]') ?? null;
  const session = meta?.getAttribute?.("content") ?? "";
  if (session.length > 2036 || !SESSION.test(session)) return null;
  const hash = typeof location?.hash === "string" ? location.hash : "";
  const capability = hash.length === 48 && hash.startsWith("#cap=") ? hash.slice(5) : "";
  const keep = CAPABILITY.test(capability) ? `#cap=${capability}` : "";
  return `/s/${session}/app.html${keep}`;
}

/** The hop itself, once, as the page loads. */
export function hop(location = globalThis.location, document = globalThis.document) {
  const to = target(location, document);
  if (!to) return false;
  location.replace?.(to);
  return true;
}

// The hop page has no inline script, so the module starts itself when the
// served root names a session. A host that imports it calls `hop` instead.
const meta = globalThis.document?.querySelector?.('meta[name="lh-session"]') ?? null;
if (meta) hop();
