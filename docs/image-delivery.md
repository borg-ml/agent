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

## Showing images to the user

`show_image({"paths":["/absolute/path/capture.png"],"caption":"Optional caption"})`
(or `borg.show_image(...)`) posts the images in the human's transcript and
attaches their pixels for the model, rather than returning pixels only to the
model.
