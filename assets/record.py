"""Records a command in a pseudo-terminal and turns it into an MP4, a GIF and a last-frame PNG, drawn in
McCrawl's Monokai Pro colors inside a terminal window.

    python3 assets/record.py OUT_STEM COLS ROWS TITLE SHOWN_COMMAND RUN_COMMAND [--idle 1.5] [--hold 4] [--fps 12]

SHOWN_COMMAND is typed at a prompt; RUN_COMMAND is what really runs (from the McCrawl folder). Pauses
longer than --idle seconds are shortened to it; the last screen stays --hold seconds. Needs `script`
(util-linux), Chromium and ffmpeg. The README's two, from the McCrawl folder:

    python3 assets/record.py assets/search 100 32 "mccrawl search" \
        'mccrawl search "why do futures need to be pinned in Rust" -n 4' \
        './target/release/mccrawl search "why do futures need to be pinned in Rust" -n 4' --idle 2.2 --hold 6
    python3 assets/record.py assets/bench 100 24 "mccrawl bench" \
        'mccrawl bench --mode polite --concurrency 1024 --pages 60000' \
        './target/release/mccrawl bench --mode polite --concurrency 1024 --pages 60000 --out /tmp/bench-demo' \
        --idle 1.0 --hold 5        # then delete /tmp/bench-demo (about 2 GB)

Each writes STEM.mp4, STEM.gif and STEM.png (the last screen; the README doesn't use it).
"""
import argparse
import html
import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

PROJECT = Path(__file__).resolve().parent.parent
BG, FG, DIM, OK = "#2d2a2e", "#fcfcfa", "#939293", "#a9dc76"
FONT_PX, LINE_PX, CHAR_PX = 15, 19, 15 * 1200 / 1950   # Fira Code: 1200 of 1950 units wide
PAD, BAR = 18, 34


class Screen:
    """Just enough of a terminal for McCrawl: printing, wrapping, CR/LF, cursor up and erase, colors."""

    def __init__(self, cols, rows):
        self.cols, self.rows = cols, rows
        self.grid = [[(" ", None, False) for _ in range(cols)] for _ in range(rows)]
        self.r = self.c = 0
        self.fg, self.bold = None, False
        self.wrap, self.cursor, self.sync, self.pending = True, True, False, False

    def scroll(self):
        self.grid.pop(0)
        self.grid.append([(" ", None, False) for _ in range(self.cols)])

    def newline(self):
        self.pending = False
        if self.r == self.rows - 1:
            self.scroll()
        else:
            self.r += 1

    def put(self, ch):
        if self.pending and self.wrap:
            self.c = 0
            self.newline()
        self.grid[self.r][self.c] = (ch, self.fg, self.bold)
        if self.c == self.cols - 1:
            self.pending = True
        else:
            self.c += 1

    def erase(self, row, start, end):
        for x in range(start, end):
            self.grid[row][x] = (" ", None, False)

    def sgr(self, params):
        ps = [int(p) if p else 0 for p in params.split(";")] if params else [0]
        i = 0
        while i < len(ps):
            p = ps[i]
            if p == 0:
                self.fg, self.bold = None, False
            elif p == 1:
                self.bold = True
            elif p == 22:
                self.bold = False
            elif p == 39:
                self.fg = None
            elif p == 38 and i + 4 < len(ps) and ps[i + 1] == 2:
                self.fg = "#%02x%02x%02x" % tuple(ps[i + 2:i + 5])
                i += 4
            elif p == 38 and i + 2 < len(ps) and ps[i + 1] == 5:
                i += 2
            elif 30 <= p <= 37 or 90 <= p <= 97:
                self.fg = ["#5b595c", "#ff6188", "#a9dc76", "#ffd866", "#fc9867", "#ab9df2", "#78dce8", FG][p % 10]
            i += 1

    def feed(self, text):
        i = 0
        while i < len(text):
            ch = text[i]
            if ch == "\x1b":
                m = re.match(r"\x1b\[([?]?)([0-9;]*)([A-Za-z])", text[i:])
                if m:
                    private, params, final = m.groups()
                    n = int(params.split(";")[0]) if params.split(";")[0] else 1
                    if final == "m":
                        self.sgr(params)
                    elif final in "hl" and private:
                        on = final == "h"
                        for p in params.split(";"):
                            if p == "25":
                                self.cursor = on
                            elif p == "7":
                                self.wrap = on
                            elif p == "2026":
                                self.sync = on
                    elif final == "F":
                        self.r, self.c, self.pending = max(0, self.r - n), 0, False
                    elif final == "A":
                        self.r, self.pending = max(0, self.r - n), False
                    elif final == "B":
                        self.r = min(self.rows - 1, self.r + n)
                    elif final == "C":
                        self.c = min(self.cols - 1, self.c + n)
                    elif final == "D":
                        self.c, self.pending = max(0, self.c - n), False
                    elif final == "G":
                        self.c, self.pending = min(self.cols - 1, n - 1), False
                    elif final == "J":
                        mode = int(params or 0)
                        if mode == 0:
                            self.erase(self.r, self.c, self.cols)
                            for y in range(self.r + 1, self.rows):
                                self.erase(y, 0, self.cols)
                        elif mode == 2:
                            for y in range(self.rows):
                                self.erase(y, 0, self.cols)
                    elif final == "K":
                        mode = int(params or 0)
                        self.erase(self.r, *((self.c, self.cols) if mode == 0 else (0, self.c + 1) if mode == 1 else (0, self.cols)))
                    i += m.end()
                    continue
                m = re.match(r"\x1b\][^\x07\x1b]*(\x07|\x1b\\)|\x1b[()][A-Z0-9]|\x1b[=>78]", text[i:])
                i += m.end() if m else 1
                continue
            if ch == "\r":
                self.c, self.pending = 0, False
            elif ch == "\n":
                self.newline()
            elif ch == "\b":
                self.c, self.pending = max(0, self.c - 1), False
            elif ch == "\t":
                self.c = min(self.cols - 1, (self.c // 8 + 1) * 8)
            elif ch >= " ":
                self.put(ch)
            i += 1

    def snapshot(self):
        return (tuple(tuple(row) for row in self.grid), (self.r, self.c) if self.cursor else None)


def record(cols, rows, command):
    """Runs the command in a pseudo-terminal; gives [(seconds since start, text)]."""
    tmp = Path(tempfile.mkdtemp())
    out, timing = tmp / "out", tmp / "timing"
    inner = f"stty rows {rows} cols {cols}; {command}"
    env = {**os.environ, "TERM": "xterm-256color", "COLUMNS": str(cols), "LINES": str(rows)}
    env.pop("NO_COLOR", None)
    subprocess.run(["script", "-q", "-e", "-T", str(timing), "-O", str(out), "-c", inner],
                   cwd=PROJECT, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, check=False)
    raw = out.read_bytes()
    steps = [line.split() for line in timing.read_text().splitlines() if line.strip()]
    total = sum(int(n) for _, n in steps)
    at = raw.index(b"\n") + 1 if raw.startswith(b"Script started") else 0
    assert len(raw) - at >= total, (len(raw), at, total)
    chunks, t = [], 0.0
    for delay, n in steps:
        t += float(delay)
        chunks.append((t, raw[at:at + int(n)].decode("utf-8", "replace")))
        at += int(n)
    shutil.rmtree(tmp)
    return chunks


def timeline(cols, rows, shown, chunks, idle, hold):
    """[(duration, snapshot)]: the prompt and the command typed, then the recording, then a prompt."""
    s = Screen(cols, rows)
    prompt = f"\x1b[1;38;2;169;220;118m❯\x1b[0m "
    events = []
    s.feed(prompt)
    events.append((0.6, s.snapshot()))
    for k in range(0, len(shown), 2):
        s.feed(shown[k:k + 2])
        events.append((0.045, s.snapshot()))
    events.append((0.5, s.snapshot()))
    s.feed("\r\n")
    last_t, last_snap = 0.0, s.snapshot()
    for t, text in chunks:
        s.feed(text)
        if s.sync:
            continue
        snap = s.snapshot()
        if snap != last_snap:
            events.append((min(t - last_t, idle), last_snap))
            last_t, last_snap = t, snap
    events.append((0.8, last_snap))
    s.feed("\r\n" + prompt)
    events.append((hold, s.snapshot()))
    # Frames shorter than a tick are merged into the next one; identical neighbours become one.
    merged = []
    for d, snap in events:
        if merged and merged[-1][1] == snap:
            merged[-1] = (merged[-1][0] + d, snap)
        else:
            merged.append((d, snap))
    return merged


def frame_html(snap, cols, rows, title):
    grid, cursor = snap
    lines = []
    for y, row in enumerate(grid):
        parts, x = [], 0
        while x < cols:
            ch, fg, bold = row[x]
            run = [ch]
            x2 = x + 1
            while x2 < cols and row[x2][1:] == (fg, bold) and not (cursor and (y, x2) == cursor) \
                    and not (cursor and (y, x) == cursor):
                run.append(row[x2][0])
                x2 += 1
            style = f"color:{fg or FG};" + ("font-weight:700;" if bold else "")
            if cursor and (y, x) == cursor:
                style = f"color:{BG};background:{FG};"
            parts.append(f'<span style="{style}">{html.escape("".join(run))}</span>')
            x = x2
        lines.append("".join(parts))
    body = "\n".join(lines)
    return (f'<div class="win"><div class="bar"><i style="background:#ff5f57"></i><i style="background:#febc2e"></i>'
            f'<i style="background:#28c840"></i><b>{html.escape(title)}</b></div><pre>{body}</pre></div>')


def render(frames, cols, rows, title, outdir):
    """Each frame to PNG, by stacking them in pages that Chromium screenshots, then cutting them apart."""
    w = int(PAD * 2 + cols * CHAR_PX + 1) // 2 * 2       # video needs even sizes
    h = (BAR + PAD * 2 + rows * LINE_PX + 1) // 2 * 2
    per = max(1, 15000 // h)
    shot = Path(outdir) / "shot"
    shot.mkdir(parents=True, exist_ok=True)
    pngs = []
    for b in range(0, len(frames), per):
        batch = frames[b:b + per]
        page = shot / f"b{b:05d}.html"
        page.write_text(f"""<!DOCTYPE html><html><head><meta charset="utf-8"><style>
html,body{{margin:0;background:{BG}}}
.win{{width:{w}px;height:{h}px;background:{BG};overflow:hidden;box-sizing:border-box}}
.bar{{height:{BAR}px;background:#221f22;display:flex;align-items:center;gap:8px;padding:0 14px;position:relative}}
.bar i{{width:12px;height:12px;border-radius:50%;display:block}}
.bar b{{position:absolute;left:0;right:0;text-align:center;font:500 13px 'Fira Code',monospace;color:{DIM}}}
pre{{margin:0;padding:{PAD}px;font:{FONT_PX}px/{LINE_PX}px 'FiraCode Nerd Font Mono','Fira Code','DejaVu Sans Mono',monospace;
font-variant-ligatures:none;color:{FG};white-space:pre;letter-spacing:0}}
</style></head><body>{''.join(frame_html(f, cols, rows, title) for _, f in batch)}</body></html>""")
        png = shot / f"b{b:05d}.png"
        subprocess.run(["chromium", "--headless=new", "--disable-gpu", "--no-sandbox", "--hide-scrollbars",
                        f"--user-data-dir={shot / 'profile'}", f"--window-size={w},{h * len(batch)}",
                        "--force-device-scale-factor=1", f"--screenshot={png}", f"file://{page}"],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120, check=True)
        subprocess.run(["ffmpeg", "-v", "error", "-y", "-i", str(png), "-vf", f"untile=1x{len(batch)}",
                        str(shot / f"f{b:05d}_%03d.png")], check=True)
        pngs += [shot / f"f{b:05d}_{k:03d}.png" for k in range(1, len(batch) + 1)]
    return pngs, w, h


def encode(frames, pngs, stem, fps):
    lst = Path(stem).with_suffix(".txt")
    with lst.open("w") as f:
        for (d, _), p in zip(frames, pngs):
            f.write(f"file '{p}'\nduration {d:.3f}\n")
        f.write(f"file '{pngs[-1]}'\n")
    mp4, gif, last = f"{stem}.mp4", f"{stem}.gif", f"{stem}.png"
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "concat", "-safe", "0", "-i", str(lst), "-vf",
                    f"fps={fps},format=yuv420p", "-c:v", "libx264", "-crf", "20", "-preset", "slow",
                    "-movflags", "+faststart", mp4], check=True)
    subprocess.run(["ffmpeg", "-v", "error", "-y", "-f", "concat", "-safe", "0", "-i", str(lst), "-vf",
                    f"fps={fps},split[a][b];[a]palettegen=max_colors=96:stats_mode=full[p];[b][p]paletteuse=dither=none",
                    "-loop", "0", gif], check=True)
    shutil.copy(pngs[-1], last)
    lst.unlink()
    return mp4, gif, last


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("stem")
    ap.add_argument("cols", type=int)
    ap.add_argument("rows", type=int)
    ap.add_argument("title")
    ap.add_argument("shown")
    ap.add_argument("run")
    ap.add_argument("--idle", type=float, default=1.5)
    ap.add_argument("--hold", type=float, default=4.0)
    ap.add_argument("--fps", type=int, default=12)
    a = ap.parse_args()
    chunks = record(a.cols, a.rows, a.run)
    frames = timeline(a.cols, a.rows, a.shown, chunks, a.idle, a.hold)
    work = Path(tempfile.mkdtemp(dir=Path(a.stem).parent))
    pngs, w, h = render(frames, a.cols, a.rows, a.title, work)
    mp4, gif, last = encode(frames, pngs, a.stem, a.fps)
    shutil.rmtree(work)
    secs = sum(d for d, _ in frames)
    print(f"{len(frames)} frames, {secs:.1f} s, {w}x{h}: " +
          ", ".join(f"{p} {os.path.getsize(p) // 1024} KB" for p in (mp4, gif, last)))


if __name__ == "__main__":
    main()
