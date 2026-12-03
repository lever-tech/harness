
// The saved theme and ground, before the first paint: a choice that differs
// from the defaults would otherwise show one frame of the wrong one. Classic
// and blocking, so it runs while the head is parsed; inline is refused by
// `script-src 'self'`. The keys and the values are `web.mjs`'s, and the two
// are the page's cache of what the server keeps: a device's copy of a
// preference, not the preference itself.

try {
  const theme = localStorage.getItem('lh.theme.v1');

  if (theme === 'light' || theme === 'dark') document.documentElement.dataset.theme = theme;
} catch {
  // Storage restricted: the system's theme, as with nothing saved.
}

try {
  // The clear ground is the one a desktop host draws its own wallpaper behind:
  // it is set here so that the first frame is already the person's.
  if (localStorage.getItem('lh.ground.v1') === 'clear') {
    document.documentElement.dataset.ground = 'clear';
  }
} catch {
  // Storage restricted: the painted ground, as with nothing saved.
}
