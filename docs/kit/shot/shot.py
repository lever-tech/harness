# Drives lh in a pty and writes what the screen shows as HTML, per step.
# python3 shot.py OUT_PREFIX PAGE_BG PAGE_FG LH STEPS [attach args...]
import os, pty, sys, time, select, fcntl, termios, struct, html, pyte
prefix, page_bg, page_fg, lh = sys.argv[1:5]
steps = eval(sys.argv[5])
import os as _os
ROWS, COLS = int(_os.environ.get("ROWS", 46)), int(_os.environ.get("COLS", 104))
pid, fd = pty.fork()
if pid == 0:
    os.environ["TERM"] = "xterm-256color"
    os.environ["COLORTERM"] = "truecolor"
    os.environ.pop("NO_COLOR", None)
    os.execv(lh, [lh, "attach"] + sys.argv[6:])
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
screen = pyte.Screen(COLS, ROWS)
stream = pyte.ByteStream(screen)
def read(wait):
    end = time.time() + wait
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                stream.feed(os.read(fd, 65536))
            except OSError:
                break
NAMES = {"black": "#1d1f21", "red": "#cc6666", "green": "#b5bd68", "brown": "#f0c674", "blue": "#81a2be", "magenta": "#b294bb", "cyan": "#8abeb7", "white": "#c5c8c6",
         "brightblack": "#666b70", "brightred": "#d54e53", "brightgreen": "#b9ca4a", "brightbrown": "#e7c547", "brightblue": "#7aa6da", "brightmagenta": "#c397d8", "brightcyan": "#70c0b1", "brightwhite": "#eaeaea"}
def color(name, default):
    if name == "default":
        return default
    return NAMES.get(name) or "#" + name
def dump(name):
    rows = []
    for y in range(ROWS):
        out = []
        for x in range(COLS):
            c = screen.buffer[y][x]
            fg, bg = color(c.fg, page_fg), color(c.bg, page_bg)
            if c.reverse:
                fg, bg = bg, fg
            style = f"display:inline-block;height:18px;color:{fg};background:{bg};"
            if c.bold: style += "font-weight:bold;"
            if c.italics: style += "font-style:italic;"
            if c.underscore: style += "text-decoration:underline;"
            out.append(f'<span style="{style}">{html.escape(c.data or " ")}</span>')
        rows.append('<div style="height:18px;white-space:pre">' + "".join(out) + "</div>")
    body = "".join(rows)
    page = f'<html><meta charset="utf-8"><body style="margin:0;background:{page_bg}"><div style="margin:12px;font:14px/18px Menlo,monospace">{body}</div></body></html>'
    open(f"{prefix}-{name}.html", "w").write(page)
read(2.5)
dump("start")
for name, keys, wait in steps:
    os.write(fd, keys.encode())
    read(wait)
    dump(name)
try:
    os.kill(pid, 15)
except OSError:
    pass
