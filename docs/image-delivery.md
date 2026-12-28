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

## Showing images to the user

`show_image({"paths":["/absolute/path/capture.png"],"caption":"Optional caption"})`
(or `borg.show_image(...)`) posts the images in the human's transcript and
attaches their pixels for the model, rather than returning pixels only to the
model.
