// What the page is drawn with before the first paint: a choice that differs
// from the defaults would otherwise show one frame of the wrong one. Classic
// and blocking, so it runs while the head is parsed; inline is refused by
// `script-src 'self'`.
//
// The theme, the ground and the frame are the page's cache of what the server
// keeps (`web.mjs`): a device's copy of a preference, not the preference
// itself. The column and the motion are the device's own (`device.mjs`), kept
// under the one key that module writes.

const root = document.documentElement;

// A desktop host that draws the page over its own wallpaper says so before any
// script of the page runs, so nothing else can have written the ground yet:
// its word is kept apart here, and a server's `solid` never paints over the
// window the host made see-through.
if (root.dataset.ground === 'clear') root.dataset.hostGround = 'clear';

try {
  const theme = localStorage.getItem('lh.theme.v1');

  if (theme === 'light' || theme === 'dark') root.dataset.theme = theme;
} catch {
  // Storage restricted: the system's theme, as with nothing saved.
}

try {
  // The clear ground is the one a desktop host draws its own wallpaper behind:
  // it is set here so that the first frame is already the person's.
  if (localStorage.getItem('lh.ground.v1') === 'clear') root.dataset.ground = 'clear';
} catch {
  // Storage restricted: the painted ground, as with nothing saved.
}

try {
  // The frame: the compact one is what the sheet draws with no attribute, so
  // only the other one is written, and the first frame already has it.
  if (localStorage.getItem('lh.layout.v1') === 'bento') root.dataset.layout = 'bento';
} catch {
  // Storage restricted: the compact frame, as with nothing saved.
}

try {
  // The device's own: only a value that is not the default is an attribute,
  // as `device.mjs` draws them.
  const device = JSON.parse(localStorage.getItem('lh.device.v1') ?? '{}');

  if (device?.column === 'wide') root.dataset.column = 'wide';
  if (device?.motion === 'reduced') root.dataset.reduceMotion = '';
} catch {
  // Storage restricted or a value not written by this page: the defaults.
}
