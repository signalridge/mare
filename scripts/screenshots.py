#!/usr/bin/env -S uv run --quiet --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["pyte>=0.8.2"]
# ///
"""Render the documentation's TUI screenshots as SVG.

Runs the real `mare` TUI in a pseudo-terminal against the offline scripted provider
(`provider-faux`, debug builds only), replays a fixed list of keystrokes per scene, and
draws the final screen as an SVG. Nothing here talks to a model or the network.

    scripts/screenshots.py --mare target/debug/mare            # all scenes -> docs/assets/screenshots
    scripts/screenshots.py --mare target/debug/mare main-dark  # one scene
"""

from __future__ import annotations

import argparse
import fcntl
import html
import json
import os
import pty
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unicodedata
from pathlib import Path

import pyte

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "docs/assets/screenshots"
COLS, ROWS = 96, 30

# Terminal default colors per flavor (Catppuccin backgrounds the default theme is tuned for).
FLAVORS = {
    "dark": {"bg": "#1e1e2e", "fg": "#cdd6f4", "chrome": "#181825", "dot": "#45475a"},
    "light": {"bg": "#eff1f5", "fg": "#4c4f69", "chrome": "#e6e9ef", "dot": "#bcc0cc"},
}
ANSI = {
    "black": "#45475a", "red": "#f38ba8", "green": "#a6e3a1", "brown": "#f9e2af", "blue": "#89b4fa",
    "magenta": "#cba6f7", "cyan": "#94e2d5", "white": "#bac2de", "brightblack": "#585b70",
    "brightred": "#f38ba8", "brightgreen": "#a6e3a1", "brightbrown": "#f9e2af", "brightblue": "#89b4fa",
    "brightmagenta": "#cba6f7", "brightcyan": "#94e2d5", "brightwhite": "#a6adc8",
}  # fmt: skip

LIB_RS = """\
pub fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mid = values.len() / 2;
    Some(values[mid])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_length_averages_the_middle_pair() {
        assert_eq!(median(&mut [4.0, 1.0, 3.0, 2.0]), Some(2.5));
    }
}
"""

FIX_SCRIPT = [
    {
        "thinking": "The test expects the mean of the two middle values for an even-length slice.",
        "text": "I'll read the implementation first.",
        "tool_calls": [{"name": "read", "arguments": {"path": "src/lib.rs"}}],
    },
    {
        "text": "`median` returns the upper middle element for even lengths. It should average the middle pair.",
        "tool_calls": [
            {
                "name": "edit",
                "arguments": {
                    "path": "src/lib.rs",
                    "old_string": "    Some(values[mid])",
                    "new_string": "    if values.len() % 2 == 0 {\n        Some((values[mid - 1] + values[mid]) / 2.0)\n    } else {\n        Some(values[mid])\n    }",
                },
            }
        ],
    },
    {
        "text": "Fixed in `src/lib.rs`: for an even number of values `median` now returns the mean of the two middle ones. Odd lengths are unchanged.\n\nRun `cargo test` to confirm.",
    },
]

APPROVAL_SCRIPT = [
    {
        "text": "`median` should average the middle pair for even lengths. I'll make that change.",
        "tool_calls": [FIX_SCRIPT[1]["tool_calls"][0]],
    },
    {"text": "Done."},
]

# scene -> (flavor, extra CLI args, faux script, [(keys, seconds to wait)], rows)
SCENES = {
    "main-dark": (
        "dark",
        ["--permission", "auto"],
        FIX_SCRIPT,
        [("the median test is failing, fix it\r", 6.0)],
        46,
    ),
    "main-light": (
        "light",
        ["--permission", "auto"],
        FIX_SCRIPT,
        [("the median test is failing, fix it\r", 6.0)],
        46,
    ),
    "approval": (
        "dark",
        ["--permission", "read-only"],
        APPROVAL_SCRIPT,
        [("fix the median function\r", 4.0)],
        26,
    ),
    "commands": ("dark", ["--permission", "auto"], [], [("", 6.0), ("/", 1.5)], 22),
    "startup": ("dark", ["--permission", "auto"], [], [], 18),
}


def run_scene(mare: str, name: str) -> pyte.Screen:
    flavor, args, script, steps, rows = SCENES[name]
    tmp = Path(tempfile.mkdtemp(prefix="mare-shot-"))
    try:
        home = tmp / "home"
        project = home / "median"
        (home / ".config/mare").mkdir(parents=True)
        (project / "src").mkdir(parents=True)
        (project / "src/lib.rs").write_text(LIB_RS)
        (project / "Cargo.toml").write_text(
            '[package]\nname = "median"\nversion = "0.1.0"\nedition = "2021"\n'
        )
        subprocess.run(["git", "init", "-q", str(project)], check=True)
        init = f'mare.setup {{ model = "faux/echo", flavor = "{flavor}", update_check = false, news = false }}\n'
        if script:
            init += f'mare.plugin("provider-faux", {{ script_json = [==[{json.dumps(script)}]==] }})\n'
        (home / ".config/mare/init.lua").write_text(init)
        env = {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "PATH": os.environ["PATH"],
            "TERM": "xterm-256color",
            "COLORTERM": "truecolor",
            "LANG": "en_US.UTF-8",
            "USER": "you",
        }
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(project)
            os.execvpe(mare, [mare, "--approve", *args], env)
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, COLS, 0, 0))
        screen = pyte.Screen(COLS, rows)
        stream = pyte.ByteStream(screen)

        def pump(seconds: float) -> None:
            end = time.monotonic() + seconds
            while (left := end - time.monotonic()) > 0:
                ready, _, _ = select.select([fd], [], [], min(left, 0.1))
                if ready:
                    try:
                        data = os.read(fd, 65536)
                    except OSError:
                        return
                    # answer the queries a real terminal would (cursor position, background color)
                    if b"\x1b[6n" in data:
                        os.write(fd, b"\x1b[1;1R")
                    if b"\x1b]11;?" in data:
                        bg = FLAVORS[flavor]["bg"]
                        rgb = "/".join(bg[i : i + 2] * 2 for i in (1, 3, 5))
                        os.write(fd, f"\x1b]11;rgb:{rgb}\x1b\\".encode())
                    stream.feed(data)

        pump(3.0)
        for keys, wait in steps:
            for ch in keys:
                os.write(fd, ch.encode())
                pump(0.02)
            pump(wait)
        os.kill(pid, 9)
        os.waitpid(pid, 0)
        return screen
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def color(value: str, flavor: str, default: str) -> str:
    if value == "default":
        return FLAVORS[flavor][default]
    if value in ANSI:
        return ANSI[value]
    return "#" + value if len(value) == 6 else FLAVORS[flavor][default]


def to_svg(screen: pyte.Screen, flavor: str, title: str) -> str:
    cw, ch, pad, bar = 8.4, 18, 16, 34
    last = max(
        (
            y
            for y in range(screen.lines)
            if any(c.data.strip() for c in screen.buffer[y].values())
        ),
        default=0,
    )
    rows = last + 2
    width, height = COLS * cw + pad * 2, rows * ch + pad * 2 + bar
    f = FLAVORS[flavor]
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width:.0f} {height:.0f}" role="img" aria-label="{html.escape(title)}">',
        f"<title>{html.escape(title)}</title>",
        f'<rect width="100%" height="100%" rx="10" fill="{f["bg"]}"/>',
        f'<path d="M0 10a10 10 0 0 1 10-10h{width - 20:.0f}a10 10 0 0 1 10 10v{bar - 10}H0z" fill="{f["chrome"]}"/>',
        *(
            f'<circle cx="{18 + i * 18}" cy="{bar / 2}" r="5.5" fill="{f["dot"]}"/>'
            for i in range(3)
        ),
        "<g font-family=\"'JetBrains Mono','SF Mono',Menlo,Consolas,'DejaVu Sans Mono',monospace\" font-size=\"14\" xml:space=\"preserve\">",
    ]
    for y in range(rows):
        line = screen.buffer[y]
        x = 0
        while x < COLS:
            c = line[x]
            fg, bg = color(c.fg, flavor, "fg"), color(c.bg, flavor, "bg")
            if c.reverse:
                fg, bg = bg, fg
            wide = unicodedata.east_asian_width(c.data[:1] or " ") in ("W", "F")
            span = 2 if wide else 1
            px, py = pad + x * cw, bar + pad + y * ch
            if bg != f["bg"]:
                out.append(
                    f'<rect x="{px:.1f}" y="{py}" width="{cw * span + 0.3:.1f}" height="{ch}" fill="{bg}"/>'
                )
            if c.data.strip():
                attrs = f'fill="{fg}"'
                if c.bold:
                    attrs += ' font-weight="700"'
                if c.italics:
                    attrs += ' font-style="italic"'
                if c.underscore:
                    attrs += ' text-decoration="underline"'
                out.append(
                    f'<text x="{px:.1f}" y="{py + 13.5}" textLength="{cw * span:.1f}" lengthAdjust="spacingAndGlyphs" {attrs}>{html.escape(c.data)}</text>'
                )
            x += span
    out += ["</g>", "</svg>"]
    return "\n".join(out) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--mare", default=str(ROOT / "target/debug/mare"))
    ap.add_argument(
        "--text",
        action="store_true",
        help="print the captured screen as text instead of writing SVG",
    )
    ap.add_argument("scenes", nargs="*", default=list(SCENES))
    args = ap.parse_args()
    OUT.mkdir(parents=True, exist_ok=True)
    for name in args.scenes:
        screen = run_scene(args.mare, name)
        if args.text:
            print(f"--- {name}", *(line.rstrip() for line in screen.display), sep="\n")
            continue
        (OUT / f"{name}.svg").write_text(
            to_svg(screen, SCENES[name][0], f"mare: {name}"), encoding="utf-8"
        )
        print(f"wrote docs/assets/screenshots/{name}.svg")
    return 0


if __name__ == "__main__":
    sys.exit(main())
