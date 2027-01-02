# Images through code mode

For an existing PNG, JPEG, WebP or GIF, call `borg.image(path)` from
`runtime_exec`. The image pixels reach the model through the tool result,
separately from truncated shell output; on a top-level session the image is also
shown to the human (`show=False` keeps it private). `computer_use` screenshots
are returned the same way; desktop permissions and screenshot scope still apply.
Do not print base64 and assume the model saw it.

## Publishing source instead of pixels

`borg.show_code("print(2 + 2)")` in Python or
`await borg.show_code("console.log(2 + 2)")` in Bun publishes the source
without evaluating it. The second argument selects `python`, `javascript`
or `typescript`; the defaults are `python` and `javascript` respectively.
`borg.show_html("<p>Example</p>")` publishes a self-contained document as
source, not a screenshot. Each accepts up to 48 KiB of UTF-8 without control
characters other than tabs and line breaks. Source is part of shared session
history. Do not publish credentials. This does not turn Markdown into live code.
The embedded HTML viewer disables media and Web Audio, including inline data
URLs. For playable sound or video, publish the media file directly with
`borg.show_preview(path)`; the viewer starts playback only on **Play**.

## Previewing self-contained HTML (optional Linux helper)

`borg.preview_html(html)` (Bun: `await borg.preview_html(html)`) returns
`height` (document pixels, at least the viewport height) and up to 24 console
lines as untrusted metadata. The model receives the visible 1024 × 768 PNG
separately. This samples once about 400 ms after load. It does not publish an
artifact. Use `borg.show_html(html)` separately for a durable user-facing copy.
Both accept up to 48 KiB. Keep inline scripts and styles self-contained.

For clients without an HTML viewer, request a **public snapshot**:
`borg.show_html(html, snapshot=True)` in Python or
`await borg.show_html(html, {snapshot: true})` in Bun. This renders the
supplied document once with the isolated helper and publishes source plus a
separate PNG in the session. It returns the image `blob_id`, not console
output or a model attachment. It never promotes an earlier private preview.
If rendering fails, retry without the option to publish just the source.
Opening the interactive view remains a separate user action.

On a Linux system with merged `/usr`, WebKitGTK 4.1 ≥ 2.42 development files,
`pkg-config`, `cc`, Bubblewrap with nested user namespaces and `--perms`,
`xvfb-run`, Xvfb and `xauth`, build both helper files together:

```sh
borg/ui/html/build.sh borg/build
```

Install `borg-html` and `borg-html-gtk` next to `borgd`. Preview uses a private
X server and network namespace, temporary storage, an ephemeral WebKit session
and a sandboxed opaque iframe with no host bridge. The helper cannot use
remote resources or workspace paths. Missing isolation support is an error,
not permission to open HTML in a normal browser. Preview has a timeout but no
separate memory quota. No GTK or WebKit dependency is linked into the CLI,
terminal or daemon.

The Linux desktop UI runs one visible inline HTML card at a time in this
private sandbox. The helper sends changed 640 × 480 frames at up to 8 fps;
backgrounding the app, leaving the chat or opening the isolated window stops
the stream. Reduced motion keeps a single frame. Inline pixels receive no
input, clipboard access, or sound. The expanded document starts fresh.

For interactive viewing install the same pair beside `borg` or `borg-ui` on
the **client**. `/html` opens the latest published HTML in the terminal
session; in the graphical client click the document heading. Neither replay
nor reconnect opens a viewer. A client supports one viewer at a time. Closing
it discards any local interaction state. The document source remains readable
without the helper or display, including over SSH. Interactive viewing shares
the local Wayland socket or local X11 display (not forwarded X11); unlike
private preview, this depends on the desktop's own isolation. Prefer Wayland
where available. Do not enter secrets into untrusted documents.

## Publishing a file preview

Use `borg.show_preview("vase.glb", caption="Handle study")` in Python or
`await borg.show_preview("parts.xlsx", {caption: "Parts"})` in Bun. Use an
ordinary file readable by the current session, not a URL, directory, symlink
or device. `caption` defaults to the filename. The publication shares a copy
with conversation readers; it does not ask a phone to open a server path.
Only the kind, caption, blob ID and byte count come back to the model. The
session holds up to eight image/preview publications per cell.

| File | Shared content and limits |
| --- | --- |
| OBJ, STL, GLB 2.0 | Original file up to 8 MiB. Triangle geometry only, up to 100,000 vertices and 100,000 faces. No external resources, textures, animation or scripts. |
| MP4, MOV, WebM, MKV, MP3, M4A, AAC, Ogg, FLAC, WAV | Original file up to 32 MiB. Playback depends on the viewer's codecs. |
| DOCX, ODT | Plain document text, not original formatting. |
| CSV, TSV, XLSX, ODS | First table as literal text. The first row supplies column labels; up to 2,000 rows and 128 columns. No macros or formula execution. |
| PDF | Up to 10 page images via `pdftoppm`. |
| GIF, animated WebP, APNG | Up to 32 frames at 8 fps via `ffmpeg` or isolated ImageMagick. Use the `.apng` extension for animated PNG. |
| SVG, HTML | Inert frames for phone and desktop. HTML is limited to 48 KiB. Small animated SVGs and HTML use the Linux `borg-html` helper. Larger SVGs fall back to a still via isolated `rsvg-convert`. |

Converted inputs and outputs are bounded at 16 MiB each (a page or frame
sequence can stop early). The publisher needs Python 3 for conversion and
the listed optional rasterizers on the **daemon** machine, not on the phone.
The raster helpers use system locations under `/usr/bin`; SVG and ImageMagick
fallbacks require bubblewrap. If a helper is missing, publish a PNG or text
excerpt instead. Use `borg.show_html` for live Linux interaction rather than
a portable frame sequence.

In the app, drag an inline model to turn it. On touchscreens start the drag
sideways; a vertical swipe scrolls the conversation. Use **−**, **+**,
**Wire** and **Reset** under the view. Use the page arrows and **Zoom** for
PDFs. **Read** opens a searchable text view or sortable, filterable table;
shared previews never edit or save to a local file.

Audio and video download on **Play**, not when scrolled into view. Android
and iOS use native controls. On Linux install `mpv` at `/usr/bin/mpv` on the
viewing machine; macOS and Windows use the associated player. As with other
file attachments, preview content is cached in the viewer’s local blob cache.
A terminal displays the caption instead of trying to open a player.

## Showing images to the user

`show_image({"paths":["/absolute/path/capture.png"],"caption":"Optional caption"})`
(or `borg.show_image(...)`) posts the images in the human's transcript and
attaches their pixels for the model, rather than returning pixels only to the
model.

For animated GIFs within the display limits, `borg.image` and `borg.show_image`
share the original compressed file with conversation readers. The model still
receives only a PNG of the first frame. The native viewer uses the GIF's timing
and loop count and offers **Play** and **Pause** in full screen. Reduced motion
disables autoplay. Files over 16 MiB, 4096 pixels per side or 8 megapixels of
canvas fall back to a still. For a short sampled preview instead of sharing the
original GIF, use `borg.show_preview`.
