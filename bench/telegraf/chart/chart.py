#!/usr/bin/env python3
# /// script
# requires-python = ">=3.12"
# dependencies = ["fonttools==4.69.1", "uharfbuzz==0.57.0", "playwright==1.65.2"]
# ///
"""CPU time per message for sinqtt and Telegraf, as a 1600 x 900 chart.

Reads the final CPU comparison from ../results, checks the figures against the
"Final comparison" table in ../README.md, and writes cpu-per-message-light and
cpu-per-message-dark, as SVG and PNG, next to this file.

    uv run chart.py

The text is converted to paths with the Inter fonts (Regular, SemiBold and
Bold OTF from ~/Library/Fonts, or from INTER_DIR), so the SVGs look the same on
machines without Inter. The PNGs are rendered in Chromium through Playwright;
install it once with `uv run --with playwright==1.65.2 playwright install chromium`.
"""

import csv
import math
import os
import re
import statistics
import sys
from pathlib import Path

import uharfbuzz as hb
from fontTools.pens.boundsPen import BoundsPen
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.ttLib import TTFont

HERE = Path(__file__).resolve().parent
README = HERE.parent / "README.md"
LOAD_TSV = HERE.parent / "results" / "2026-12-13-cpu-final.tsv"
# The final session has no idle runs; the README subtracts the medians of these.
IDLE_TSV = HERE.parent / "results" / "2026-12-13-cpu-1.1.0-night.tsv"
FONT_DIR = Path(os.environ.get("INTER_DIR", Path.home() / "Library" / "Fonts"))

NBSP = " "
TITLE = "CPU time per message"
SUBTITLE = "The same MQTT to InfluxDB 3 pipeline and load. Lower is better."
SOURCE = (
    "Source: github.com/hardwario/sinqtt, bench/telegraf. "
    "Medians of three runs on an Apple M5 Pro, macOS, December 2026."
)
# (tool in the TSVs, bar label, row of the README's final comparison, highlighted)
BARS = [
    ("sinqtt", "sinqtt 1.2.0", "sinqtt, after 1.1.0", True),
    ("telegraf", "Telegraf 1.40.4, official binary", "Telegraf 1.40.4, official binary", False),
    ("telegraf-custom", "Telegraf 1.40.4, custom build", "Telegraf 1.40.4, custom build", False),
]

W, H = 1600, 900
# The link preview crops the card to 1200 x 630, so everything stays inside this.
LEFT, TOP, RIGHT, BOTTOM = 80, 70, W - 80, H - 70

TITLE_SIZE, SUBTITLE_SIZE, LABEL_SIZE, VALUE_SIZE, SOURCE_SIZE = 56, 32, 40, 72, 24
SUBTITLE_STEP = 54  # baseline to baseline
SOURCE_STEP = 34
LABEL_GAP = 20  # label baseline to the top of its bar
BAR_HEIGHT = 72
GROUP_GAP = 48  # bottom of a bar to the cap height of the next label
VALUE_GAP = 24  # end of a bar to its value
END_RADIUS = 4  # rounded data end; the baseline end stays square

THEMES = {
    "light": {
        "ground": "#F7F7F7",
        "title": "#252532",
        "muted": "#6B6A6A",
        "text": "#252532",
        "bar": "#016AD4",
        "highlight": "#06367A",
    },
    "dark": {
        "ground": "#16161D",
        "title": "#FFFFFF",
        "muted": "#D1D5DB",
        "text": "#FFFFFF",
        "bar": "#009CFA",
        "highlight": "#FFFFFF",
    },
}
# In HARDWARIO charts red means a failure.
assert all("#E30427" not in theme.values() for theme in THEMES.values())


def fail(message):
    sys.exit(f"chart.py: {message}")


def read_tsv(path):
    with path.open(newline="", encoding="utf-8") as f:
        return list(csv.DictReader(f, delimiter="\t"))


def cpu_seconds(row):
    return float(row["user_s"]) + float(row["sys_s"])


def cpu_per_message():
    """Median CPU time per message in µs, after subtracting the idle cost."""
    load, idle = read_tsv(LOAD_TSV), read_tsv(IDLE_TSV)
    medians = {}
    for tool, _, _, _ in BARS:
        idle_runs = [cpu_seconds(r) for r in idle if r["tool"] == tool and r["mode"] == "idle"]
        runs = [r for r in load if r["tool"] == tool and r["mode"] == "load"]
        if not idle_runs or len(runs) != 3:
            fail(f"expected idle runs and three load runs of {tool}")
        if any(r["stored"] != r["messages"] for r in runs):
            fail(f"a run of {tool} did not store every message")
        base = statistics.median(idle_runs)
        medians[tool] = statistics.median(
            (cpu_seconds(r) - base) * 1e6 / int(r["messages"]) for r in runs
        )
    return medians


def readme_figures():
    text = README.read_text(encoding="utf-8")
    section = text[text.index("Final comparison") :]
    figures = {}
    for _, _, row, _ in BARS:
        m = re.search(r"^\| " + re.escape(row) + r" \|.*\| (\d+) µs \([^)]*\) \|$", section, re.M)
        if not m:
            fail(f"no row {row!r} in the final comparison of {README}")
        figures[row] = int(m.group(1))
    return figures


def round_half_up(x):
    return math.floor(x + 0.5)


def number(x):
    s = f"{x:.2f}".rstrip("0").rstrip(".")
    return "0" if s == "-0" else s


class Font:
    def __init__(self, filename):
        path = FONT_DIR / filename
        if not path.exists():
            fail(f"{path} not found; set INTER_DIR to the folder with the Inter OTF files")
        self.hb_font = hb.Font(hb.Face(hb.Blob.from_file_path(str(path))))
        tt = TTFont(path)
        self.glyphs = tt.getGlyphSet()
        self.order = tt.getGlyphOrder()
        self.upem = tt["head"].unitsPerEm


def tracking(size):
    """Inter's recommended letter spacing for a size, in em (rsms.me/inter/dynmetrics)."""
    return -0.0223 + 0.185 * math.exp(-0.1745 * size)


class Text:
    """A line of text shaped with HarfBuzz and drawn as one SVG path."""

    def __init__(self, font, text, size):
        buf = hb.Buffer()
        buf.add_str(text)
        buf.guess_segment_properties()
        hb.shape(font.hb_font, buf, {})
        scale = size / font.upem
        track = tracking(size) * size
        self.font, self.text, self.scale = font, text, scale
        self.placed = []
        x = 0.0
        for info, pos in zip(buf.glyph_infos, buf.glyph_positions):
            if info.codepoint == 0:
                fail(f"Inter has no glyph for a character of {text!r}")
            name = font.order[info.codepoint]
            self.placed.append((name, x + pos.x_offset * scale, pos.y_offset * scale))
            x += pos.x_advance * scale + track
        # Ink bounds relative to the pen position at the start of the baseline.
        self.left, self.top, self.right, self.bottom = self._draw(BoundsPen(font.glyphs), 0, 0).bounds

    def _draw(self, pen, x, y):
        for name, gx, gy in self.placed:
            t = (self.scale, 0, 0, -self.scale, x + gx, y - gy)
            self.font.glyphs[name].draw(TransformPen(pen, t))
        return pen

    def path(self, x, y):
        return self._draw(SVGPathPen(self.font.glyphs, ntos=number), x, y).getCommands()


def attr(text):
    out = text.replace("&", "&amp;").replace("<", "&lt;").replace('"', "&quot;")
    return out.replace(NBSP, "&#xA0;")


def bar_path(x, y, length, height, r):
    """A bar with a square end on the baseline and rounded corners at the data end."""
    x1 = x + length
    return (
        f"M{x} {y}H{x1 - r}A{r} {r} 0 0 1 {x1} {y + r}V{y + height - r}"
        f"A{r} {r} 0 0 1 {x1 - r} {y + height}H{x}Z"
    )


def layout(values):
    regular, semibold, bold = (Font(f"Inter-{w}.otf") for w in ("Regular", "SemiBold", "Bold"))
    items = []  # (kind, colour key, Text or bar geometry, x, y)

    def place(text, x, y, colour):
        items.append(("text", colour, text, x, y))
        return text

    # Text is placed so that its ink, not its pen position, lines up with the
    # left edge of the bars.
    title = Text(semibold, TITLE, TITLE_SIZE)
    title_y = TOP - title.top
    place(title, LEFT - title.left, title_y, "title")
    subtitle = Text(regular, SUBTITLE, SUBTITLE_SIZE)
    subtitle_y = title_y + SUBTITLE_STEP
    place(subtitle, LEFT - subtitle.left, subtitle_y, "muted")

    source_lines = [Text(regular, SOURCE, SOURCE_SIZE)]
    if source_lines[0].right - source_lines[0].left > RIGHT - LEFT:
        first, second = SOURCE.split(". ", 1)
        source_lines = [Text(regular, first + ".", SOURCE_SIZE), Text(regular, second, SOURCE_SIZE)]
    last_y = BOTTOM - max(line.bottom for line in source_lines)
    source_ys = [last_y - SOURCE_STEP * (len(source_lines) - 1 - i) for i in range(len(source_lines))]
    for line, y in zip(source_lines, source_ys):
        place(line, LEFT - line.left, y, "muted")

    labels = [Text(bold if hi else regular, label, LABEL_SIZE) for _, label, _, hi in BARS]
    value_texts = [Text(bold, f"{values[tool]}{NBSP}µs", VALUE_SIZE) for tool, _, _, _ in BARS]
    cap = math.ceil(max(-label.top for label in labels))  # whole pixels keep the bar edges sharp
    group = cap + LABEL_GAP + BAR_HEIGHT
    block = 3 * group + 2 * GROUP_GAP
    space_top = subtitle_y + subtitle.bottom
    space_bottom = source_ys[0] + min(line.top for line in source_lines)
    y = round(space_top + (space_bottom - space_top - block) / 2)

    # The largest whole number of pixels per µs at which every value still fits.
    px_per_us = min(
        math.floor((RIGHT - VALUE_GAP - value.right - LEFT) / values[tool])
        for (tool, _, _, _), value in zip(BARS, value_texts)
    )
    bars = []
    for (tool, label_text, _, hi), label, value in zip(BARS, labels, value_texts):
        label_y = y + cap
        bar_y = label_y + LABEL_GAP
        length = values[tool] * px_per_us
        text_colour = "highlight" if hi else "text"
        place(label, LEFT - label.left, label_y, text_colour)
        items.append(("bar", "highlight" if hi else "bar", (LEFT, bar_y, length, BAR_HEIGHT), None, None))
        value_y = bar_y + BAR_HEIGHT / 2 - value.top / 2  # cap height centred on the bar
        place(value, LEFT + length + VALUE_GAP, round(value_y, 2), text_colour)
        bars.append((tool, label_text, values[tool], length, bar_y))
        y = bar_y + BAR_HEIGHT + GROUP_GAP

    # Everything must stay inside the area the link preview keeps.
    for kind, _, obj, x, y in items:
        if kind == "text":
            box = (x + obj.left, y + obj.top, x + obj.right, y + obj.bottom)
            name = obj.text
        else:
            bx, by, length, height = obj
            box = (bx, by, bx + length, by + height)
            name = "a bar"
        if box[0] < LEFT - 0.01 or box[1] < TOP - 0.01 or box[2] > RIGHT or box[3] > BOTTOM:
            fail(f"{name!r} leaves the safe area: {box}")
    return items, bars, px_per_us


def svg(theme_name, items, bars, px_per_us, alt):
    theme = THEMES[theme_name]
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" '
        f'role="img" aria-labelledby="title desc" data-px-per-us="{px_per_us}">',
        f'<title id="title">{attr(TITLE)}</title>',
        f'<desc id="desc">{attr(alt)}</desc>',
        f'<rect width="{W}" height="{H}" fill="{theme["ground"]}"/>',
    ]
    bar_iter = iter(bars)
    for kind, colour, obj, x, y in items:
        if kind == "text":
            out.append(
                f'<path data-text="{attr(obj.text)}" fill="{theme[colour]}" d="{obj.path(x, y)}"/>'
            )
        else:
            tool, _, value, length, _ = next(bar_iter)
            bx, by, length, height = obj
            out.append(
                f'<path data-tool="{tool}" data-value="{value}" data-length="{length}" '
                f'fill="{theme[colour]}" d="{bar_path(bx, by, length, height, END_RADIUS)}"/>'
            )
    out.append("</svg>")
    return "\n".join(out) + "\n"


def render_pngs(files):
    from playwright.sync_api import sync_playwright

    with sync_playwright() as p:
        browser = p.chromium.launch()
        page = browser.new_page(viewport={"width": W, "height": H}, device_scale_factor=1)
        for svg_file, png_file in files:
            page.goto(svg_file.as_uri())
            page.screenshot(path=png_file, clip={"x": 0, "y": 0, "width": W, "height": H})
        browser.close()


def main():
    medians = cpu_per_message()
    values = {tool: round_half_up(m) for tool, m in medians.items()}
    readme = readme_figures()
    for tool, _, row, _ in BARS:
        print(f"{tool:16} median {medians[tool]:6.2f} µs -> {values[tool]} µs (README: {readme[row]} µs)")
        if values[tool] != readme[row]:
            fail(f"{tool}: the results give {values[tool]} µs, the README {readme[row]} µs")

    alt = (
        "Bar chart of CPU time per message for the same MQTT to InfluxDB 3 pipeline: "
        f"sinqtt 1.2.0 needs {values['sinqtt']} µs, Telegraf 1.40.4 needs "
        f"{values['telegraf']} µs as the official binary and {values['telegraf-custom']} µs "
        "as a custom build."
    )
    items, bars, px_per_us = layout(values)
    files = []
    for theme in THEMES:
        svg_file = HERE / f"cpu-per-message-{theme}.svg"
        svg_file.write_text(svg(theme, items, bars, px_per_us, alt), encoding="utf-8")
        files.append((svg_file, HERE / f"cpu-per-message-{theme}.png"))
    for tool, _, value, length, _ in bars:
        print(f"{tool:16} {value} µs -> bar {length} px ({px_per_us} px per µs)")
    render_pngs(files)
    for svg_file, png_file in files:
        print(f"wrote {svg_file.name}, {png_file.name}")


if __name__ == "__main__":
    main()
