#!/usr/bin/env python3
"""Writes `heif-dec.tsv` into a folder with HEIC and AVIF samples: what `heif-dec` of libheif shows for each file.

The test it_med_020_samples compares vernicia with this table. A line has the name, the width, the height, `same` or
`other`, and the mean red, green and blue of 4 x 4 fields in sRGB. `other` is a picture whose `nclx` box names other
colours than sRGB: `heif-dec` does not convert these. It needs `heif-dec`, `heif-info` and Pillow.

    python3 -I tools/heif-samples.py <folder>
"""
import io, pathlib, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor
from PIL import Image, ImageCms, ImageStat

Image.MAX_IMAGE_PIXELS = None


def line(path):
    with tempfile.TemporaryDirectory() as t:
        out = pathlib.Path(t) / "o.png"
        args = ["heif-dec", "--quiet", "--auto-correct", "--png-compression-level", "0", "-o", out, path]
        subprocess.run(args, capture_output=True)
        # With more than one picture, the names have a number, and `heif-info` marks the primary one.
        info = subprocess.run(["heif-info", path], capture_output=True, text=True).stdout
        pictures = [l for l in info.splitlines() if l.startswith("image:")]
        first = next((n for n, l in enumerate(pictures, 1) if "primary" in l), 1)
        png = out if out.exists() else pathlib.Path(t) / f"o-{first}.png"
        if not png.exists():
            return f"{path.name}\t0\t0\tnone"
        img = Image.open(png)
        w, h = img.size
        icc = img.info.get("icc_profile")
        if img.mode.startswith("I"):
            img = img.point(lambda v: v / 257).convert("L")
        img = img.convert("RGB")
        if icc:
            try:
                src = ImageCms.ImageCmsProfile(io.BytesIO(icc))
                img = ImageCms.profileToProfile(img, src, ImageCms.createProfile("sRGB"))
            except ImageCms.PyCMSError:
                pass
        text = info.split("image:")[first] if pictures else ""
        other = any(f"characteristics: {n} " in text for n in (16, 18))
        other |= any(f"primaries: {n} " in text for n in (9, 11, 12))
        x, y = ([-(-i * n // 4) for i in range(5)] for n in (w, h))
        fields = [(x[i], y[j], x[i + 1], y[j + 1]) for j in range(4) for i in range(4)]
        px = [round(v, 1) for f in fields for v in ImageStat.Stat(img.crop(f)).mean]
        return "\t".join([path.name, str(w), str(h), "other" if other else "same", *map(str, px)])


def main():
    folder = pathlib.Path(sys.argv[1])
    files = sorted(p for p in folder.iterdir() if p.suffix.lower() in (".heic", ".heif", ".hif", ".avif"))
    with ThreadPoolExecutor(6) as pool:
        lines = list(pool.map(line, files))
    (folder / "heif-dec.tsv").write_text("\n".join(lines) + "\n")


main()
