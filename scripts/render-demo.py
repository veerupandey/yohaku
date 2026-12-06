#!/usr/bin/env python3
"""Render a Telegram and GitHub pilot recap for maintainers."""

import argparse
import json
from pathlib import Path
import subprocess

from PIL import Image, ImageDraw, ImageFont


SIZE = (1600, 900)
FPS = 24
LEFT, RIGHT = 104, 1496
INK = "#f1f7f3"
SECONDARY = "#aec8c6"
MUTED = "#87a9a6"
MINT = "#a3efc7"
SURFACE = "#142728"
EDGE = "#345150"


def make_font(directory, name, size, weight=None):
    face = ImageFont.truetype(str(directory / name), size)
    if weight:
        face.set_variation_by_name(weight)
    return face


class Demo:
    def __init__(self, fonts):
        self.title = make_font(fonts, "SFNS.ttf", 65, "Semibold")
        self.body = make_font(fonts, "SFNS.ttf", 31)
        self.label = make_font(fonts, "SFNS.ttf", 23, "Semibold")
        self.code = make_font(fonts, "Menlo.ttc", 35)
        self.stages = []
        # A subdued background keeps both white type and terminal output legible in dark players.
        ramp = Image.linear_gradient("L").resize(SIZE)
        self.background = Image.composite(Image.new("RGB", SIZE, "#142829"),
                                          Image.new("RGB", SIZE, "#091516"), ramp)

    def page(self, label):
        image = self.background.copy()
        draw = ImageDraw.Draw(image)
        draw.text((LEFT, 65), "Yohaku", font=self.label, fill=MINT, anchor="lt")
        draw.text((RIGHT, 65), label, font=self.label, fill=SECONDARY, anchor="rt")
        draw.line((LEFT, 109, RIGHT, 109), fill=EDGE, width=2)
        draw.line((LEFT, 813, RIGHT, 813), fill=EDGE, width=2)
        draw.text((LEFT, 842), "0.1.0 preview", font=self.label, fill=MUTED, anchor="lt")
        draw.text((RIGHT, 842), "Ubuntu 24.04", font=self.label, fill=MUTED, anchor="rt")
        return image, draw

    def text(self, draw, x, y, content, face, color=INK, width=1390):
        for row in content.splitlines():
            assert draw.textlength(row, font=face) <= width, row
        draw.multiline_text((x, y), content, font=face, fill=color, spacing=12)

    def header(self, draw, title, caption):
        self.text(draw, LEFT, 169, title, self.title)
        self.text(draw, LEFT, 263, caption, self.body, SECONDARY)

    def panel(self, draw, box, label=None):
        draw.rounded_rectangle(box, radius=22, fill=SURFACE, outline=EDGE, width=2)
        if label:
            x, y, right, _ = box
            self.text(draw, x + 32, y + 20, label, self.label, SECONDARY, right - x - 64)
            draw.line((x + 1, y + 63, right - 1, y + 63), fill=EDGE, width=2)

    def encode(self, path):
        command = ['ffmpeg', '-nostdin', '-y', '-v', 'error', '-f', 'rawvideo',
                   '-pix_fmt', 'rgb24', '-s', '1600x900', '-r', str(FPS), '-i', '-',
                   '-an', '-pix_fmt', 'yuv420p', '-c:v', 'libx264', '-crf', '21',
                   '-movflags', '+faststart', str(path)]
        with subprocess.Popen(command, stdin=subprocess.PIPE) as process:
            previous = None
            for seconds, image in self.stages:
                frames = round(seconds * FPS)
                fade = min(5, frames) if previous is not None else 0
                for index in range(fade):
                    blend = (index + 1) / (fade + 1)
                    process.stdin.write(Image.blend(previous, image, blend).tobytes())
                raw = image.tobytes()
                for _ in range(frames - fade):
                    process.stdin.write(raw)
                previous = image
            process.stdin.close()
            if process.wait() != 0:
                raise RuntimeError('FFmpeg did not finish encoding the release demo')

    def telegram(self, pilot):
        pulls = json.loads((pilot / "github-pr.json").read_text())
        checks = json.loads((pilot / "github-checks.json").read_text())
        proof = (pilot / "restart-proof.log").read_text()
        if (len(pulls) != 1 or not pulls[0]["isDraft"] or
                not any(check["name"] == "decimal-square-root" and check["state"] == "SUCCESS" for check in checks)
                or "one matching recovered GitHub receipt" not in proof):
            raise ValueError("Provide the completed Telegram and GitHub recovery pilot")
        frames = (
            ("Give the agent a goal", "Telegram and GitHub pilot", "Private chat · replayed incoming command",
             "/fix The decimal square-root check fails.\nInvestigate, fix it, and run the check.", 5),
            ("Let the agent choose the fix", "The check and a clean checkout define success.", "Patch produced by the agent",
             "− number = int(number)\n+ number = float(number)\n\nPASS  Decimal square-root CI check", 5),
            ("Recover the same work", "Worker restarted. The run kept its ID.", "Draft PR delivered to the paired Telegram chat",
             "The relay restarted after GitHub accepted the PR.\nIt recovered the original draft.\n\n" + pulls[0]["url"], 7),
            ("Try it from Telegram", "Create a bot with @BotFather and pair it once.", "Ubuntu 24.04",
             "$ bash yohaku-linux.run\n$ ~/.local/bin/yohaku-telegram", 5),
        )
        for title, caption, label, body, seconds in frames:
            image, draw = self.page("Telegram demo")
            self.header(draw, title, caption)
            self.panel(draw, (LEFT, 350, RIGHT, 721), label)
            self.text(draw, LEFT + 32, 443, body, self.code, MINT, width=RIGHT - LEFT - 64)
            self.stages.append((seconds, image))
        return self.stages[0][1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--telegram-pilot', required=True, type=Path)
    parser.add_argument('--output-dir', required=True, type=Path)
    parser.add_argument('--font-dir', default=Path('/System/Library/Fonts'), type=Path)
    args = parser.parse_args()
    output = args.output_dir
    output.mkdir(parents=True, exist_ok=True)
    demo = Demo(args.font_dir)
    poster = demo.telegram(args.telegram_pilot)
    demo.encode(output / 'telegram-pilot-recap.mp4')
    poster.save(output / 'telegram-pilot-recap.webp', 'WEBP', quality=90, method=6)
    print(output / 'telegram-pilot-recap.mp4')


if __name__ == '__main__':
    main()
