"""python -I -S borg_preview.py KIND [/absolute/path/to/borg-html]

Stdin and stdout are bounded to 16 MiB. Export text, first-sheet TSV (2,000
rows × 128 columns) or BPF1: up to 10 PDF pages or 4 seconds of PNGs at 8 fps.
Office archives: 1,024 entries, 32 MiB expanded. The private renderer accepts
48 KiB including the SVG data-image wrapper; larger SVGs are static only.
"""

import base64
import csv
import io
from itertools import islice
import os
import re
import select
import struct
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
import zipfile
import zlib


LIMIT = 16 * 1024 * 1024
ROWS, COLS = 2000, 128
FRAMES = 32
HTML_LIMIT = 48 * 1024
SVG_PREFIX = (b'<style>body{margin:0}img{width:100%;height:100%;object-fit:contain}</style>'
              b'<img src="data:image/svg+xml;base64,')
SVG_LIMIT = (HTML_LIMIT - len(SVG_PREFIX) - 2) // 4 * 3
WIDTH, HEIGHT = 640, 480
FRAME_BYTES = WIDTH * HEIGHT * 4
PNG = b"\x89PNG\r\n\x1a\n"


class PreviewError(Exception):
    pass


class Document(ET.TreeBuilder):
    # Reject declarations in the parser, including UTF-16 encoded DTDs.
    def doctype(self, name, pubid, system):
        raise PreviewError("XML document types are not supported")

    count = depth = 0

    def start(self, tag, attrs):
        self.count += 1
        self.depth += 1
        if self.count > 250_000 or self.depth > 128:
            raise PreviewError("Too many or too deeply nested XML elements")
        return super().start(tag.rpartition("}")[2], attrs)

    def end(self, tag):
        self.depth -= 1
        return super().end(tag.rpartition("}")[2])


def xml(data):
    return ET.fromstring(data, parser=ET.XMLParser(target=Document()))


def text_lines(lines):
    out = bytearray()
    for line in lines:
        raw = line.encode("utf-8")
        if len(out) + len(raw) + 1 > LIMIT:
            raise PreviewError("Text preview exceeds 16 MiB")
        out.extend(raw)
        out.append(10)
    return out


def table(rows):
    spaces = dict.fromkeys([*range(32), 127], " ")

    def lines():
        for row in islice(rows, ROWS):
            fields = row[:COLS]
            # Repeated cells and shared strings can far exceed the input size.
            if sum(map(len, fields)) > LIMIT:
                raise PreviewError("Table row exceeds 16 MiB")
            yield "\t".join(value.translate(spaces) for value in fields)

    return text_lines(lines())


def runs(node):
    breaks = {"tab": "\t", "br": "\n", "cr": "\n"}
    return "".join((t.text or "") if t.tag == "t" else breaks.get(t.tag, "") for t in node.iter())


def xlsx(book, read):
    strings = "xl/sharedStrings.xml"
    shared = [runs(s) for s in read(strings).findall("si")] if strings in book.namelist() else []
    sheet = min(n for n in book.namelist() if re.fullmatch(r"xl/worksheets/sheet\d+\.xml", n))
    for row in read(sheet).iter("row"):
        fields = []
        for c in row.findall("c"):
            # Missing cells are common; preserve the column of the next value.
            col = 0
            for letter in c.get("r", ""):
                if not "A" <= letter <= "Z" or col > COLS:
                    break
                col = col * 26 + ord(letter) - 64
            if col > COLS or len(fields) == COLS:
                break
            fields.extend([""] * (col - 1 - len(fields)))
            value = c.findtext("v", "")  # Cached value only, never the formula.
            if c.get("t") == "s":
                value = shared[int(value)]
            elif c.get("t") == "inlineStr":
                value = runs(c)
            fields.append(value)
        yield fields


def ods(root):
    ns = "{urn:oasis:names:tc:opendocument:xmlns:table:1.0}number-"
    for row in next(root.iter("table")).iter("table-row"):
        fields = []
        for cell in row:
            if cell.tag not in ("table-cell", "covered-table-cell"):
                continue
            value = " ".join("".join(p.itertext()) for p in cell.findall("p"))
            count = int(cell.get(ns + "columns-repeated", "1"))
            fields.extend([value] * min(COLS - len(fields), count))
            if len(fields) == COLS:
                break
        while fields and not fields[-1]:
            fields.pop()
        for _ in range(min(ROWS, int(row.get(ns + "rows-repeated", "1")))):
            yield fields


def office(kind, data):
    with zipfile.ZipFile(io.BytesIO(data)) as book:
        files = book.infolist()
        if len(files) > 1024 or sum(f.file_size for f in files) > 2 * LIMIT:
            raise PreviewError("Office archive exceeds 1,024 entries or 32 MiB expanded")

        def read(name):
            entry = book.getinfo(name)
            if entry.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
                raise PreviewError("Unsupported office archive compression")
            with book.open(entry) as part:
                return xml(part.read(entry.file_size + 1))

        if kind == "xlsx":
            return table(xlsx(book, read))
        if kind == "docx":
            root = read("word/document.xml")
            return text_lines(runs(p) for p in root.iter("p"))
        root = read("content.xml")
        # OpenDocument represents tabs, manual breaks and spaces as empty nodes.
        whitespace = {"tab": "\t", "line-break": "\n", "s": " "}
        for node in root.iter():
            if node.tag in whitespace:
                node.text = whitespace[node.tag]
        if kind == "ods":
            return table(ods(root))
        return text_lines("".join(p.itertext()) for p in root.iter() if p.tag in ("p", "h"))


def pack(frames):
    out = bytearray(b"BPF1")
    for png in islice(frames, FRAMES):
        if len(out) + 4 + len(png) > LIMIT:
            break
        out.extend(struct.pack("<I", len(png)))
        out.extend(png)
    if len(out) == 4:
        raise PreviewError("No complete frame within 16 MiB")
    return out


def pngs(stream):
    # Both pdftoppm and ffmpeg emit concatenated PNGs. Follow chunk lengths;
    # the IEND byte sequence can occur inside compressed pixel data.
    start = 0
    while stream.startswith(PNG, start):
        pos = start + len(PNG)
        while pos + 12 <= len(stream):
            size, tag = struct.unpack_from(">I4s", stream, pos)
            pos += 12 + size
            if pos > len(stream):
                return
            if tag == b"IEND":
                yield stream[start:pos]
                start = pos
                break
        else:
            return


def screenshot(rgba):
    def chunk(tag, body):
        return struct.pack(">I", len(body)) + tag + body + struct.pack(">I", zlib.crc32(tag + body))

    header = struct.pack(">IIBBBBB", WIDTH, HEIGHT, 8, 6, 0, 0, 0)
    stride = WIDTH * 4
    rows = b"".join(b"\0" + rgba[i:i + stride] for i in range(0, len(rgba), stride))
    return PNG + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows, 3)) + chunk(b"IEND", b"")


def render(argv, data, live=False, animate=True):
    # Pump both pipes: even a stalled reader or a partial frame has a deadline.
    env = {"PATH": "/usr/bin:/bin", "SDL_AUDIODRIVER": "dummy"}
    if live and "TMPDIR" in os.environ:
        env["TMPDIR"] = os.environ["TMPDIR"]
    raw = bytearray()
    frames = []
    pending = memoryview(data)
    end = time.monotonic() + 10
    with subprocess.Popen(argv, cwd="/", env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as proc:
        try:
            while time.monotonic() < end:
                reads, writes, _ = select.select([proc.stdout], [proc.stdin] if pending else [],
                                                 [], max(0, end - time.monotonic()))
                if writes:
                    try:
                        n = os.write(proc.stdin.fileno(), pending[:select.PIPE_BUF])
                        pending = pending[n:]
                    except BrokenPipeError:
                        # A decoder at its frame limit may stop consuming input early.
                        pending = pending[:0]
                    if not pending:
                        proc.stdin.close()
                if not reads:
                    continue
                chunk = os.read(proc.stdout.fileno(), 65536)
                if not chunk:
                    if proc.wait(timeout=1):
                        raise PreviewError("Renderer could not decode preview")
                    break
                raw.extend(chunk)
                if not live and len(raw) >= LIMIT:
                    break
                if live and len(raw) >= FRAME_BYTES:
                    now = time.monotonic()
                    if not frames:
                        start = now
                        end = min(end, start + FRAMES / 8)
                    # --live sends changes only; hold the previous image during pauses.
                    tick = round((now - start) * 8)
                    if frames:
                        frames.extend([frames[-1]] * (tick - len(frames)))
                    frames.append(screenshot(raw[:FRAME_BYTES]))
                    del raw[:FRAME_BYTES]
                    if not animate or len(frames) >= FRAMES:
                        break
            else:
                if not frames:
                    raise PreviewError("Renderer timed out")
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    proc.kill()
    if not live:
        return pack(pngs(raw))
    if len(frames) > 1:
        frames.extend([frames[-1]] * (FRAMES - len(frames)))
    return pack(frames)


def raster(data, tool, *args):
    exe = "/usr/bin/" + tool
    if not os.access(exe, os.X_OK):
        raise PreviewError(f"Preview requires {tool}")
    argv = [exe, *args]
    if os.access("/usr/bin/bwrap", os.X_OK):
        argv = ["/usr/bin/bwrap", "--unshare-all", "--die-with-parent", "--new-session",
                "--ro-bind", "/usr", "/usr", "--symlink", "usr/lib", "/lib",
                "--symlink", "usr/lib64", "/lib64", "--ro-bind", "/etc/fonts", "/etc/fonts",
                "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--chdir", "/tmp", *argv]
    elif tool in ("rsvg-convert", "convert"):
        raise PreviewError(f"Isolated {tool} preview requires bwrap")
    return render(argv, data)


def convert(kind, data, helper=None):
    if kind in ("csv", "tsv"):
        csv.field_size_limit(LIMIT)
        text = io.TextIOWrapper(io.BytesIO(data), encoding="utf-8-sig", newline="")
        return table(csv.reader(text, delimiter="," if kind == "csv" else "\t"))
    if kind in ("xlsx", "ods", "docx", "odt"):
        return office(kind, data)
    if kind == "pdf":
        return raster(data, "pdftoppm", "-png", "-l", "10", "-scale-to", "1280", "-")
    if kind in ("gif", "apng", "webp"):
        if not os.access("/usr/bin/ffmpeg", os.X_OK):
            # Only built-in image formats, never ImageMagick's APNG video delegate.
            fmt = "png" if kind == "apng" else kind
            return raster(data, "convert", "-limit", "disk", "0", "-limit", "thread", "1",
                          f"{fmt}:-[0-{FRAMES - 1}]", "-coalesce", "-resize", "640x640>",
                          "-depth", "8", "-strip", "png:-")
        demux = kind
        if kind == "webp":
            demux = "webp_anim" if data[12:16] == b"VP8X" and data[20] & 2 else "webp_pipe"
        return raster(data, "ffmpeg", "-v", "error", "-protocol_whitelist", "pipe", "-f", demux,
                      "-threads", "1", "-max_pixels", "16777216", "-i", "pipe:0", "-filter_threads", "1", "-vf",
                      r"fps=8:eof_action=pass,scale=min(640\,iw):min(640\,ih):force_original_aspect_ratio=decrease",
                      "-frames:v", str(FRAMES), "-threads", "1", "-c:v", "png", "-f", "image2pipe", "pipe:1")
    if kind in ("svg", "html"):
        if helper and (not os.path.isabs(helper) or os.path.basename(helper) != "borg-html"):
            raise PreviewError("Expected an absolute borg-html path")
        animate = True
        if kind == "svg":
            if xml(data).tag != "svg":
                raise PreviewError("Expected SVG image")
            # Never insert SVG as active markup, even inside the private renderer.
            if not helper or len(data) > SVG_LIMIT:
                return raster(data, "rsvg-convert", "-a", "-w", "1280", "-h", "1280")
            animate = re.search(rb"<animate|<set\b|@keyframes", data, re.I) is not None
            data = SVG_PREFIX + base64.b64encode(data) + b'">'
        if not helper:
            raise PreviewError("HTML preview requires isolated borg-html")
        if len(data) > HTML_LIMIT:
            raise PreviewError("HTML preview exceeds 48 KiB")
        return render([helper, "--live"], data, live=True, animate=animate)
    raise PreviewError("Unsupported preview kind")


def main():
    if len(sys.argv) != 2 and not (len(sys.argv) == 3 and sys.argv[1] in ("html", "svg")):
        raise PreviewError("Expected kind and optional borg-html path")
    data = sys.stdin.buffer.read(LIMIT + 1)
    if not data or len(data) > LIMIT:
        raise PreviewError("Preview input must be nonempty and at most 16 MiB")
    # Bound zip/XML object overhead and rasterizer allocations as well as bytes.
    # WebKit reserves its own large virtual address range inside borg-html.
    browser = len(sys.argv) == 3 and (sys.argv[1] == "html" or len(data) <= SVG_LIMIT)
    if sys.platform == "linux" and not browser:
        import resource
        soft, hard = resource.getrlimit(resource.RLIMIT_AS)
        limit = 768 * 1024 * 1024
        if soft == resource.RLIM_INFINITY or soft > limit:
            resource.setrlimit(resource.RLIMIT_AS, (limit, hard))
    result = convert(sys.argv[1], data, *sys.argv[2:])
    if not result.strip():
        raise PreviewError("Empty preview")
    sys.stdout.buffer.write(result)


if __name__ == "__main__":
    try:
        main()
    except PreviewError as exc:
        sys.exit(str(exc))
    except Exception:
        # Never pass parser diagnostics, document data or host paths to the UI.
        sys.exit("Invalid or unsupported preview data")
