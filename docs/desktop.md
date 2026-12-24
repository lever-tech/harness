# The desktop window

`nix run github:lever-tech/harness#desktop` opens the graphical client in a
window, drawn by [Rune](https://github.com/anomalyco/rune). It is the client
`lh serve` hands out as a page. No release carries it yet: Nix builds it.

Its settings are in `~/.config/lh/desktop.json`, which may set:

- `width`, `height`: the window's size.
- `theme`: `system`, `dark` or `light`.
- `notify`: `all`, `needed` (questions and failures) or `off`.
- `host`: a command that reaches a daemon elsewhere, as `lh --host` takes it.

The page has no such file: its `theme` and `notify` are in its palette.
