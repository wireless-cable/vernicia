#!/usr/bin/env python3
"""Makes the HEIC and AVIF files of the tests in crates/vernicia-testkit/fixtures/heif.txt.

Each line has a name and the bytes of the file as hexadecimal text.

vernicia has no HEVC or AV1 encoder, so the tests cannot make these files. Run this script only to change a fixture.
It needs `heif-enc` of libheif, ImageMagick and Pillow. These versions made the present files: libheif 1.23.7 with
x265 4.3+1-e9b8812 and aom 3.14.1, ImageMagick 7.1.2-38, Pillow 13.0.0.

    python3 -I tools/heif-fixtures.py
"""
import pathlib, struct, subprocess, tempfile
from PIL import Image

OUT = pathlib.Path(__file__).resolve().parent.parent / "crates/vernicia-testkit/fixtures/heif.txt"
SRGB = ["--colour_primaries", "1", "--transfer_characteristic", "13", "--matrix_coefficients", "6"]


def quadrants(w, h, alpha=False):
    """Red, green, blue and yellow, softer than full. With `alpha`, the lower half is clear by a half."""
    img = Image.new("RGBA" if alpha else "RGB", (w, h))
    colours = [(200, 40, 40), (40, 160, 40), (40, 40, 200), (200, 200, 40)]
    for y in range(h):
        for x in range(w):
            low = y >= h // 2
            c = colours[(x >= w // 2) + 2 * low]
            img.putpixel((x, y), c + ((128 if low else 255),) if alpha else c)
    return img


def scene(w, h):
    """Smooth gradients with a dark and a bright part, different in each tile."""
    img = Image.new("RGB", (w, h))
    for y in range(h):
        for x in range(w):
            img.putpixel((x, y), (x * 255 // w, y * 255 // h, (x * 3 + y * 5) % 256))
    return img


def ramp(w, h):
    """Dark at the top and bright at the bottom, so that each row of tiles has another brightest pixel."""
    img = Image.new("RGB", (w, h))
    for y in range(h):
        v = 20 + y * 200 // h
        img.paste((v, v, v // 2), (0, y, w, y + 1))
    return img


def exif():
    e = Image.Exif()
    e[0x010F], e[0x0110], e[0x0112] = "Example", "Phone 1", 6
    sub = e.get_ifd(0x8769)
    sub[0x9003], sub[0x9011] = "2024:05:01 12:30:00", "+02:00"
    gps = e.get_ifd(0x8825)
    gps[1], gps[2], gps[3], gps[4] = "N", (48.0, 30.0, 0.0), "E", (9.0, 15.0, 0.0)
    return e.tobytes()


def display_p3():
    """A matrix profile with the primaries of Display P3 and a power of 2.2."""
    def xyz(v):
        return b"XYZ \0\0\0\0" + struct.pack(">3i", *(round(x * 65536) for x in v))

    curve = b"curv\0\0\0\0" + struct.pack(">IH", 1, round(2.2 * 256)) + b"\0\0"
    parts = {
        b"desc": b"desc\0\0\0\0" + struct.pack(">I", 3) + b"P3\0" + b"\0" * 79,
        b"cprt": b"text\0\0\0\0CC0\0",
        b"wtpt": xyz((0.9642, 1.0, 0.8249)),
        b"rXYZ": xyz((0.5151, 0.2412, -0.0011)),
        b"gXYZ": xyz((0.2920, 0.6922, 0.0419)),
        b"bXYZ": xyz((0.1571, 0.0666, 0.7841)),
        b"rTRC": curve, b"gTRC": curve, b"bTRC": curve,
    }
    at, table, data = 128 + 4 + 12 * len(parts), b"", b""
    for tag, d in parts.items():
        table += tag + struct.pack(">II", at + len(data), len(d))
        data += d + b"\0" * (-len(d) % 4)
    head = struct.pack(">I4sI4s4s4s", at + len(data), b"\0" * 4, 0x02100000, b"mntr", b"RGB ", b"XYZ ")
    head += struct.pack(">6H4s", 2024, 1, 1, 0, 0, 0, b"acsp") + b"\0" * 28
    head += struct.pack(">3i", 63190, 65536, 54061)
    return head + b"\0" * (128 - len(head)) + struct.pack(">I", len(parts)) + table + data


def box(kind, *parts):
    data = b"".join(parts)
    return struct.pack(">I", len(data) + 8) + kind + data


def full(kind, version, *parts):
    return box(kind, bytes([version, 0, 0, 0]), *parts)


def coded(path):
    """The configuration box and the picture data of a file with one picture."""
    b = path.read_bytes()
    at = b.index(b"av1C" if path.suffix == ".avif" else b"hvcC") - 4
    data = b.index(b"mdat")
    return b[at:at + int.from_bytes(b[at:at + 4])], b[data + 4:data - 4 + int.from_bytes(b[data - 4:data])]


def container(items, properties, references, skip=0):
    """A file that heif-enc cannot make. An item is (type, data, indexes of its properties), and the first one is the
    primary one. A reference is (type, from, to). The data of the first item starts after `skip` bytes of its bytes."""
    ids = range(1, len(items) + 1)
    ftyp = box(b"ftyp", b"heic\0\0\0\0heicmif1")
    infe = [full(b"infe", 2, struct.pack(">HH", i, 0), item[0], b"\0") for i, item in zip(ids, items)]
    ipma = [struct.pack(">HB", i, len(item[2])) + bytes(0x80 | p for p in item[2]) for i, item in zip(ids, items)]
    iref = [box(t, struct.pack(f">HH{len(to)}H", of, len(to), *to)) for t, of, to in references]

    def meta(at):
        iloc = b""
        for i, (_, data, _) in zip(ids, items):
            cut = skip if i == 1 else 0
            iloc += struct.pack(">HHHII", i, 0, 1, at + cut, len(data) - cut)
            at += len(data)
        return full(
            b"meta", 0, full(b"hdlr", 0, b"\0\0\0\0pict", b"\0" * 13), full(b"pitm", 0, b"\0\1"),
            full(b"iinf", 0, struct.pack(">H", len(items)), *infe),
            full(b"iloc", 0, b"\x44\0", struct.pack(">H", len(items)), iloc), full(b"iref", 0, *iref),
            box(b"iprp", box(b"ipco", *properties), full(b"ipma", 0, struct.pack(">I", len(items)), *ipma)))

    data = box(b"mdat", *(item[1] for item in items))
    return ftyp + meta(len(ftyp) + len(meta(0)) + 8) + data


def crafted(t):
    """The files that heif-enc does not make. Each coded picture has 64 x 64 pixels."""
    (hevc, h), (av1, a) = coded(t / "tile.heic"), coded(t / "tile.avif")
    size = full(b"ispe", 0, struct.pack(">II", 64, 64))
    alpha = full(b"auxC", 0, b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha\0")
    nclx = box(b"colr", b"nclx", struct.pack(">HHHB", 1, 13, 6, 0x80))
    common = [av1, hevc, size, nclx, alpha]
    # A grid with an AV1 tile and an HEVC tile.
    (t / "mixed.heic").write_bytes(container(
        [(b"grid", bytes([0, 0, 0, 1, 0, 128, 0, 64]), []), (b"av01", a, [1, 3, 4]), (b"hvc1", h, [2, 3, 4])],
        common, [(b"dimg", 1, [2, 3])]))
    # An AV1 picture with an HEVC alpha.
    (t / "mixed-alpha.heic").write_bytes(container(
        [(b"av01", a, [1, 3, 4]), (b"hvc1", h, [2, 3, 5])], common, [(b"auxl", 2, [1])]))
    # The colour box says limited range for data of the full range. Its numbers are the start of a grid of 1 x 4 tiles
    # with 64 x 200 pixels, and the data of the grid follows the name of such a box.
    numbers = bytes([0, 0, 3, 0, 0, 64, 0])
    (t / "stale-size.heic").write_bytes(container(
        [(b"grid", b"colrnclx" + numbers + bytes([200]), [3]), (b"hvc1", h, [1, 2, 3])],
        [hevc, size, box(b"colr", b"nclx", numbers)], [(b"dimg", 1, [2] * 4)], skip=8))


def main():
    with tempfile.TemporaryDirectory() as t:
        t = pathlib.Path(t)
        quadrants(96, 64).save(t / "small.png")
        quadrants(96, 64).save(t / "exif.png", exif=exif())
        quadrants(96, 64, True).save(t / "alpha.png")
        quadrants(96, 64).save(t / "p3.png", icc_profile=display_p3())
        scene(300, 200).save(t / "scene.png")
        ramp(300, 200).save(t / "ramp.png")
        quadrants(64, 64).save(t / "tile.png")
        for name in ["small", "ramp"]:
            deep = f"PNG48:{t / name}-16.png"
            subprocess.run(["magick", t / f"{name}.png", "-depth", "16", deep], check=True)
        grid = ["--cut-tiles", "64", *SRGB]
        pq = ["--colour_primaries", "9", "--transfer_characteristic", "16", "--matrix_coefficients", "9"]
        for name, source, args in [
            ("photo.heic", "exif.png", ["--rotate-cw", "90", *SRGB]),
            ("photo.avif", "exif.png", ["-A", "--rotate-cw", "90", *SRGB]),
            ("ten-bit.heic", "small-16.png", ["-b", "10", *SRGB]),
            ("alpha.heic", "alpha.png", SRGB),
            ("alpha.avif", "alpha.png", ["-A", *SRGB]),
            ("p3.heic", "p3.png", SRGB),
            ("limited.heic", "small.png", ["--full_range_flag", "0", *SRGB]),
            ("flipped.heic", "small.png", ["--flip-h", *SRGB]),
            ("grid.heic", "scene.png", grid),
            ("grid-90.heic", "scene.png", ["--rotate-cw", "90", *grid]),
            ("grid-180.heic", "scene.png", ["--rotate-cw", "180", *grid]),
            ("grid-270.heic", "scene.png", ["--rotate-cw", "270", *grid]),
            ("mirror-grid.heic", "scene.png", ["--flip-v", *grid]),
            ("grid.avif", "scene.png", ["-A", *grid]),
            ("grid-pq.heic", "ramp-16.png", ["-b", "10", "--cut-tiles", "64", *pq]),
            ("tile.heic", "tile.png", SRGB),
            ("tile.avif", "tile.png", ["-A", *SRGB]),
        ]:
            subprocess.run(["heif-enc", "-q", "70", *args, "-o", t / name, t / source], check=True, stdout=subprocess.DEVNULL)
        # Two pictures: the second one is not the primary one.
        both = [t / "small.png", t / "scene.png"]
        subprocess.run(["heif-enc", "-q", "70", *SRGB, "-o", t / "two.heic", *both], check=True)
        crafted(t)
        files = sorted(p for p in t.iterdir() if p.suffix in (".heic", ".avif") and p.stem != "tile")
        OUT.write_text("".join(f"{p.name} {p.read_bytes().hex()}\n" for p in files))


main()
