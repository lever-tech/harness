// The saved theme, before the first paint: a choice that differs from the
// system's would otherwise show one frame of the wrong one. Classic and
// blocking, so it runs while the head is parsed; inline is refused by
// `script-src 'self'`. The key and the values are `web.mjs`'s.

try {
  const theme = localStorage.getItem('lh.theme.v1');

  if (theme === 'light' || theme === 'dark') document.documentElement.dataset.theme = theme;
} catch {
  // Storage restricted: the system's theme, as with nothing saved.
}
