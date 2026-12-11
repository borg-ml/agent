# Images through code mode

For an existing PNG, JPEG, WebP or GIF, call `borg.image(path)` from
`runtime_exec`. The image pixels reach the model through the tool result,
separately from truncated shell output; on a top-level session the image is also
shown to the human (`show=False` keeps it private). `computer_use` screenshots
are returned the same way; desktop permissions and screenshot scope still apply.
Do not print base64 and assume the model saw it.

## Showing images to the user

`show_image({"paths":["/absolute/path/capture.png"],"caption":"Optional caption"})`
(or `borg.show_image(...)`) posts the images in the human's transcript and
attaches their pixels for the model, rather than returning pixels only to the
model.
