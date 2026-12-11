# vtrim

A small video tool that does two things: cut off the start and end of a video,
and optionally crop the picture.

```
vtrim [--copy] VIDEO
```

A window opens with the video on top and a timeline below. Pick the range and
the crop, press Ctrl+W, and the result is written to a new file whose name is
printed on stdout.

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
| Ctrl+W             | Write the result, print its name, exit              |
| Ctrl+C             | Exit without writing (also works from the terminal) |

Closing the window also exits without writing. Pressing Ctrl+C while the file
is being written cancels the write and removes the partial file.

The line under the timeline shows the current position, the selected range
and its length, and the crop as `WIDTHxHEIGHT+X+Y` in video pixels.

## Output

The result is written next to the original as `NAME-cut.EXT`. If that exists,
`NAME-cut-2.EXT`, `NAME-cut-3.EXT` and so on are used; nothing is ever
overwritten.

Only the file name goes to stdout, so the program can be used in scripts:

```
mpv "$(vtrim holiday.mp4)"
```

Exit status is 0 if a file was written and 1 otherwise. ffmpeg's progress and
any error messages go to stderr.

By default the video is re-encoded so that the cuts land exactly on the chosen
frames:

| Input                             | Output                                   |
| --------------------------------- | ---------------------------------------- |
| `.mp4`, `.m4v`, `.mov`, `.mkv`    | same container, H.264 (CRF 18), audio copied |
| `.webm`                           | `.webm`, VP9 (CRF 30) and Opus           |
| anything else                     | `.mkv`, H.264 (CRF 18), audio copied     |

With `--copy`, and only when the picture is not cropped, the streams are
copied instead of re-encoded. That is fast and lossless, but the start of the
result snaps to the nearest keyframe, so it can be off by a second or more.
If nothing was trimmed or cropped, the file is always just copied.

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
  ffmpeg -ss START -to END -i VIDEO -vf crop=W:H:X:Y -c:v libx264 -crf 18 -c:a copy OUT
  ```

  with the parts that do not apply left out. The crop width and height are
  rounded down to even numbers, as the encoders require.

## Limitations

- Variable-frame-rate video is previewed at its average frame rate, so frame
  stepping is approximate for such files.
- Videos with non-square pixels are previewed with square pixels and look
  stretched; the written file is correct.
- There is no undo, and settings are not remembered between runs.

## Author

This programme was written by Claude Fable 5.2, an AI model made by Anthropic.
