# vtrim

A small video tool that cuts off the start and end of a video, and optionally
crops and rotates the picture.

```
vtrim [--copy] INPUT OUTPUT
```

A window opens with the video on top and a timeline below. Pick the range and
the crop, press Ctrl+W, and the result is written to OUTPUT.

## Building

Needs Rust 1.85 or newer (Debian 13 "trixie" has it; use rustup on older
releases) and ffmpeg, which also provides ffprobe and ffplay.

```
sudo apt install ffmpeg cargo
make
sudo make install        # optional; installs to /usr/local/bin
```

`make install PREFIX=$HOME/.local` installs somewhere else. `make clean`
removes everything that was built.

## Using it

**Crop.** The crop rectangle starts out covering the whole picture. Drag a
corner or an edge to resize it, or drag inside it to move it. The area that
will be cut away is darkened.

**Rotate.** R turns the picture a quarter turn clockwise, Shift+R the other
way. The crop rectangle turns with the picture.

**Timeline.** The two yellow handles are the start and end points; drag them
to trim. Click or drag anywhere else on the timeline to scrub. The blue part
is what will be kept, and the white line is the current position.

**Keys.**

| Key                | Action                                              |
| ------------------ | --------------------------------------------------- |
| Space              | Play / pause (plays the selected range)             |
| Left / Right       | Step one frame back / forward                       |
| Shift + Left/Right | Step one second                                     |
| I / O              | Set the start / end point at the current position   |
| R                  | Rotate 90° clockwise (Shift+R: counter-clockwise)   |
| Ctrl+W             | Write the result to OUTPUT and exit                 |
| Ctrl+C             | Exit without writing (also works from the terminal) |

Closing the window also exits without writing. Pressing Ctrl+C while the file
is being written cancels the write and removes the partial file.

The line under the timeline shows the current position, the selected range
and its length, the crop as `WIDTHxHEIGHT+X+Y` in video pixels, and the
rotation.

## Output

The result is written to the output file given on the command line. If that
file already exists it is replaced, but only once the write has succeeded: the
data first goes to a temporary file in the same directory. Input and output
must be different files.

Nothing is printed on stdout. Exit status is 0 if the file was written and 1
otherwise, so the program can be used in scripts:

```
vtrim holiday.mp4 short.mp4 && mpv short.mp4
```

ffmpeg's progress and any error messages go to stderr.

The extension of the output name decides the format. By default the video is
re-encoded so that the cuts land exactly on the chosen frames:

| Output name                    | Video         | Audio                                   |
| ------------------------------ | ------------- | --------------------------------------- |
| `.mp4`, `.m4v`, `.mov`         | H.264, CRF 18 | copied if the input has the same extension, otherwise AAC |
| `.mkv`                         | H.264, CRF 18 | copied                                  |
| `.webm`                        | VP9, CRF 30   | Opus                                    |
| anything else                  | ffmpeg's default for that format | ffmpeg's default     |

With `--copy`, and only when the picture is neither cropped nor rotated, the streams are
copied instead of re-encoded. That is fast and lossless, but the start of the
result snaps to the nearest keyframe, so it can be off by a second or more,
and the output format has to be able to hold the input's codecs. If nothing
was trimmed, cropped or rotated and input and output have the same extension, the file
is always just copied.

Only the first video stream is kept, together with all audio streams.
Subtitles are dropped.

## How it works

vtrim does no video decoding or encoding itself; it is a front end to the
ffmpeg command-line tools. The window is drawn with
[egui](https://github.com/emilk/egui).

- **Probing.** `ffprobe` supplies the size, duration, frame rate and rotation
  of the video.
- **Preview.** A background thread runs `ffmpeg` and reads raw RGB frames from
  its stdout. Scrubbing and stepping start a short-lived ffmpeg that decodes a
  single frame; if several requests pile up while dragging, only the latest is
  decoded. Playing starts one ffmpeg that streams frames at the video's frame
  rate, and the window shows each frame when its time comes. Preview frames
  are scaled down to at most 1280 pixels on the long side; the crop is still
  measured in full-resolution pixels.
- **Sound.** During playback a separate `ffplay -nodisp` plays the audio for
  the same range. It is started together with the picture rather than
  synchronised to it, so sound and picture can be slightly apart. This only
  affects the preview, not the written file.
- **Writing.** Ctrl+W runs one ffmpeg command, roughly

  ```
  ffmpeg -ss START -to END -i INPUT -vf crop=W:H:X:Y -c:v libx264 -crf 18 -c:a copy OUTPUT
  ```

  with the parts that do not apply left out, and a `transpose` filter before
  the crop if the picture was rotated. The crop width and height are
  rounded down to even numbers, as the encoders require.

## Limitations

- Variable-frame-rate video is previewed at its average frame rate, so frame
  stepping is approximate for such files.
- Videos with non-square pixels are previewed with square pixels and look
  stretched; the written file is correct.
- There is no undo, and settings are not remembered between runs.

## Author

This programme was written by Claude Fable 5.2, an AI model made by Anthropic.
