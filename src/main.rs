//! vtrim - cut the start/end off a video and optionally crop it.
//!
//! Usage: vtrim [--copy] INPUT OUTPUT
//!
//!   Space        play / pause (plays the selected range)
//!   Left/Right   step one frame (Shift: one second)
//!   I / O        set start / end point at the current position
//!   R            rotate 90 degrees clockwise (Shift: counter-clockwise)
//!   Ctrl+W       write the result to OUTPUT and exit
//!   Ctrl+C       exit without writing anything (in the window or the terminal);
//!                closing the window does the same
//!
//! Needs ffmpeg, ffprobe and (for sound) ffplay in $PATH: apt install ffmpeg

use eframe::egui;
use egui::{Color32, CursorIcon, Key, Modifiers, Pos2, Rect, Sense, Stroke, Vec2};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const L: u8 = 1;
const R: u8 = 2;
const T: u8 = 4;
const B: u8 = 8;
const MOVE: u8 = 16;
const MIN_CROP: f32 = 16.0;

struct Info {
    path: PathBuf,
    w: u32,
    h: u32,
    duration: f64,
    fps: f64,
    has_audio: bool,
}

/// What the user has chosen so far; refreshed on every frame.
#[derive(Clone, Copy)]
struct Outcome {
    start: f64,
    end: f64,
    rot: u8,                    // quarter turns clockwise
    crop: (u32, u32, u32, u32), // w, h, x, y in the rotated picture
}

/// A child process that is killed when dropped.
struct Proc(Child);
impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Leave immediately. `_exit` skips exit handlers, so nothing in the windowing
/// or GL libraries can keep the process alive once the file is written.
fn quit(code: i32) -> ! {
    use std::io::Write;
    extern "C" {
        fn _exit(code: i32) -> !;
    }
    signal(&DECODER, 9);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe { _exit(code) }
}

/// Process ids of the running preview decoder and of the ffmpeg writing the result.
static DECODER: AtomicI32 = AtomicI32::new(0);
static WRITER: AtomicI32 = AtomicI32::new(0);

fn signal(pid: &AtomicI32, sig: i32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let pid = pid.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe { kill(pid, sig) };
    }
}

fn die(msg: &str) -> ! {
    eprintln!("vtrim: {msg}");
    quit(1);
}

/// State shared between the window, the writer thread and the Ctrl+C handler.
struct Shared {
    info: Arc<Info>,
    out: PathBuf,
    copy: bool,
    outcome: Mutex<Outcome>,
    audio: Mutex<Option<Proc>>,
    writing: AtomicBool,
    aborted: AtomicBool,
}

/// Write the file and exit. Runs outside the UI thread, so it
/// does not depend on the window being visible or the event loop being awake.
fn finish(sh: &Shared) {
    if sh.writing.swap(true, Ordering::SeqCst) {
        return; // already writing
    }
    *sh.audio.lock().unwrap() = None;
    let o = *sh.outcome.lock().unwrap();
    export(&sh.info, &o, &sh.out, sh.copy, &sh.aborted);
    quit(0);
}

/// Exit without writing. If a write is already in progress, stop it; the
/// writer thread then removes the partial file and exits.
fn abort(sh: &Shared) {
    sh.aborted.store(true, Ordering::SeqCst);
    *sh.audio.lock().unwrap() = None;
    if sh.writing.load(Ordering::SeqCst) {
        signal(&WRITER, 15);
    } else {
        quit(1);
    }
}

fn probe(path: &Path) -> Info {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries"])
        .arg("stream=codec_type,width,height,avg_frame_rate:stream_tags=rotate:stream_side_data=rotation:format=duration")
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(path)
        .output()
        .unwrap_or_else(|e| die(&format!("cannot run ffprobe: {e}")));
    let text = String::from_utf8_lossy(&out.stdout);
    let (mut w, mut h, mut fps, mut rot, mut duration) = (0u32, 0u32, 25.0f64, 0i64, 0.0f64);
    let (mut kind, mut videos, mut has_audio) = ("", 0, false);
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "codec_type" => {
                kind = if v == "video" { "video" } else { "other" };
                videos += (v == "video") as i32;
                has_audio |= v == "audio";
            }
            "duration" => duration = v.parse().unwrap_or(0.0),
            _ if kind != "video" || videos != 1 => {}
            "width" => w = v.parse().unwrap_or(0),
            "height" => h = v.parse().unwrap_or(0),
            "avg_frame_rate" => {
                if let Some((n, d)) = v.split_once('/') {
                    let (n, d): (f64, f64) = (n.parse().unwrap_or(0.0), d.parse().unwrap_or(0.0));
                    if n > 0.0 && d > 0.0 {
                        fps = n / d;
                    }
                }
            }
            "TAG:rotate" | "rotation" => rot = v.parse::<f64>().unwrap_or(0.0) as i64,
            _ => {}
        }
    }
    if w == 0 || h == 0 {
        die(&format!("no video stream found in {}", path.display()));
    }
    if rot.abs() % 180 == 90 {
        std::mem::swap(&mut w, &mut h); // ffmpeg auto-rotates before filtering
    }
    Info { path: path.to_path_buf(), w, h, duration, fps, has_audio }
}

/// Video size after `rot` quarter turns.
fn turned(w: u32, h: u32, rot: u8) -> (u32, u32) {
    if rot % 2 == 1 { (h, w) } else { (w, h) }
}

/// ffmpeg filter for `rot` quarter turns clockwise.
fn turn_filter(rot: u8) -> &'static str {
    match rot % 4 {
        1 => "transpose=clock",
        2 => "hflip,vflip",
        3 => "transpose=cclock",
        _ => "",
    }
}

fn fmt(t: f64) -> String {
    let ms = (t.max(0.0) * 1000.0).round() as u64;
    format!("{}:{:02}.{:03}", ms / 60000, ms / 1000 % 60, ms % 1000)
}

// --- decoding thread -------------------------------------------------------

enum Cmd {
    Show(u64, f64, u8), // decode a single frame at this time (generation, time, rotation)
    Play(u64, f64, u8), // decode continuously from this time
    Stop,
}

enum Msg {
    /// `still` marks a single frame decoded for scrubbing rather than playback.
    Frame { gen: u64, t: f64, rot: u8, data: Vec<u8>, still: bool },
    Eof(u64),
}

fn decoder(info: &Info, dw: u32, dh: u32, t: f64, single: bool, rot: u8) -> Option<Proc> {
    let turn = if rot % 4 == 0 { String::new() } else { format!(",{}", turn_filter(rot)) };
    let mut c = Command::new("ffmpeg");
    c.args(["-nostdin", "-loglevel", "error", "-ss", &format!("{t:.3}"), "-i"])
        .arg(&info.path)
        .args(["-an", "-sn"]);
    if single {
        c.args(["-vf", &format!("scale={dw}:{dh}{turn}"), "-frames:v", "1"]);
    } else {
        c.args(["-vf", &format!("fps={},scale={dw}:{dh}{turn}", info.fps)]);
    }
    c.args(["-pix_fmt", "rgb24", "-f", "rawvideo", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    let p = c.spawn().ok().map(Proc);
    DECODER.store(p.as_ref().map_or(0, |p| p.0.id() as i32), Ordering::SeqCst);
    p
}

fn worker(info: Arc<Info>, dw: u32, dh: u32, rx: Receiver<Cmd>, tx: SyncSender<Msg>, ctx: egui::Context) {
    let size = (dw * dh * 3) as usize;
    let mut next: Option<Cmd> = None;
    // Hand a message to the UI; gives up (returning the command) if a new command arrives.
    let push = |mut msg: Msg, rx: &Receiver<Cmd>| -> Result<(), Option<Cmd>> {
        loop {
            match rx.try_recv() {
                Ok(c) => return Err(Some(c)),
                Err(TryRecvError::Disconnected) => return Err(None),
                Err(TryRecvError::Empty) => {}
            }
            match tx.try_send(msg) {
                Ok(()) => {
                    ctx.request_repaint();
                    return Ok(());
                }
                Err(TrySendError::Full(m)) => {
                    msg = m;
                    ctx.request_repaint();
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(TrySendError::Disconnected(_)) => return Err(None),
            }
        }
    };
    loop {
        let mut cmd = match next.take() {
            Some(c) => c,
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => return,
            },
        };
        while let Ok(c) = rx.try_recv() {
            cmd = c; // only the latest request matters
        }
        match cmd {
            Cmd::Stop => {}
            Cmd::Show(gen, t, rot) => {
                // Near the very end there may be no frame at or after t: back off.
                for back in [0.0, 2.0 / info.fps, 1.0] {
                    let t = (t - back).max(0.0);
                    let Some(mut p) = decoder(&info, dw, dh, t, true, rot) else { break };
                    let mut data = vec![0u8; size];
                    let mut out = p.0.stdout.take().unwrap();
                    let ok = out.read_exact(&mut data).is_ok();
                    DECODER.store(0, Ordering::SeqCst);
                    drop(p); // kill before closing the pipe, so ffmpeg does not complain
                    drop(out);
                    if ok {
                        // Deliver it even if a newer request is already waiting, so
                        // the picture keeps updating while the user is dragging.
                        let mut msg = Msg::Frame { gen, t, rot, data, still: true };
                        loop {
                            ctx.request_repaint();
                            match tx.try_send(msg) {
                                Ok(()) => break,
                                Err(TrySendError::Full(m)) => msg = m,
                                Err(TrySendError::Disconnected(_)) => return,
                            }
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        break;
                    }
                }
            }
            Cmd::Play(gen, t0, rot) => {
                let Some(mut p) = decoder(&info, dw, dh, t0, false, rot) else { continue };
                let mut out = p.0.stdout.take().unwrap();
                let mut i = 0u64;
                loop {
                    let mut data = vec![0u8; size];
                    let msg = if out.read_exact(&mut data).is_ok() {
                        Msg::Frame { gen, t: t0 + i as f64 / info.fps, rot, data, still: false }
                    } else {
                        Msg::Eof(gen)
                    };
                    let eof = matches!(msg, Msg::Eof(_));
                    i += 1;
                    match push(msg, &rx) {
                        Err(None) => return,
                        Err(c) => {
                            next = c;
                            break;
                        }
                        Ok(()) if eof => break,
                        Ok(()) => {}
                    }
                }
                DECODER.store(0, Ordering::SeqCst);
                drop(p); // kill before the pipe closes
            }
        }
    }
}

// --- user interface --------------------------------------------------------

struct App {
    info: Arc<Info>,
    dw: u32,
    dh: u32,
    cmd: Sender<Cmd>,
    frames: Receiver<Msg>,
    gen: u64,
    tex: Option<egui::TextureHandle>,
    pending: Option<(f64, Vec<u8>, bool)>, // time, pixels, is it for the current request
    pos: f64,
    start: f64,
    end: f64,
    playing: bool,
    clock: Option<(Instant, f64)>,
    rot: u8,        // quarter turns clockwise
    crop: [f32; 4], // x0, y0, x1, y1 in pixels of the rotated video
    crop_drag: u8,
    tl_drag: u8,
    shared: Arc<Shared>,
}

impl App {
    fn seek(&mut self, t: f64) {
        let t = t.clamp(0.0, self.info.duration);
        self.playing = false;
        self.clock = None;
        *self.shared.audio.lock().unwrap() = None;
        self.pending = None;
        self.gen += 1;
        self.pos = t;
        let _ = self.cmd.send(Cmd::Show(self.gen, t, self.rot));
    }

    fn pause(&mut self) {
        self.playing = false;
        self.clock = None;
        *self.shared.audio.lock().unwrap() = None;
        self.pending = None;
        self.gen += 1;
        let _ = self.cmd.send(Cmd::Stop);
    }

    fn play(&mut self) {
        if self.pos < self.start || self.pos >= self.end - 0.05 {
            self.pos = self.start;
        }
        self.gen += 1;
        self.pending = None;
        self.clock = None;
        self.playing = true;
        let _ = self.cmd.send(Cmd::Play(self.gen, self.pos, self.rot));
        *self.shared.audio.lock().unwrap() = None;
        if self.info.has_audio {
            *self.shared.audio.lock().unwrap() = Command::new("ffplay")
                .args(["-nodisp", "-autoexit", "-loglevel", "quiet", "-vn", "-sn"])
                .args(["-ss", &format!("{:.3}", self.pos)])
                .args(["-t", &format!("{:.3}", self.end - self.pos), "-i"])
                .arg(&self.info.path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok()
                .map(Proc);
        }
    }

    fn toggle(&mut self) {
        if self.playing {
            self.pause()
        } else {
            self.play()
        }
    }

    /// Turn the picture by `turns` quarter turns clockwise, keeping the crop
    /// rectangle on the same part of the picture.
    fn rotate(&mut self, turns: u8) {
        for _ in 0..turns {
            let (_, h) = turned(self.info.w, self.info.h, self.rot);
            let [x0, y0, x1, y1] = self.crop;
            self.crop = [h as f32 - y1, x0, h as f32 - y0, x1];
            self.rot = (self.rot + 1) % 4;
        }
        self.seek(self.pos);
    }

    fn crop_pixels(&self) -> (u32, u32, u32, u32) {
        let [x0, y0, x1, y1] = self.crop;
        let (x, y) = (x0.round() as u32, y0.round() as u32);
        let (vw, vh) = turned(self.info.w, self.info.h, self.rot);
        let mut w = ((x1 - x0).round() as u32).min(vw - x);
        let mut h = ((y1 - y0).round() as u32).min(vh - y);
        if (w, h) != (vw, vh) {
            w -= w % 2; // encoders want even sizes
            h -= h % 2;
        }
        (w, h, x, y)
    }

    fn publish(&self) {
        *self.shared.outcome.lock().unwrap() =
            Outcome { start: self.start, end: self.end, rot: self.rot, crop: self.crop_pixels() };
    }

    /// Take decoded frames from the worker and put the right one on screen.
    fn pump(&mut self, ctx: &egui::Context) {
        let mut latest: Option<Vec<u8>> = None;
        loop {
            if self.pending.is_none() {
                match self.frames.try_recv() {
                    // Stills from superseded scrub requests are shown too (live
                    // update while dragging) but do not move the position.
                    Ok(Msg::Frame { gen, t, rot, data, still })
                        if rot == self.rot && (gen == self.gen || (still && !self.playing)) =>
                    {
                        self.pending = Some((t, data, gen == self.gen))
                    }
                    Ok(Msg::Eof(gen)) if gen == self.gen && self.playing => {
                        self.pause();
                        break;
                    }
                    Ok(_) => continue, // stale
                    Err(_) => break,
                }
            }
            let (t, current) = self.pending.as_ref().map(|p| (p.0, p.2)).unwrap();
            if self.playing {
                let (since, from) = *self.clock.get_or_insert((Instant::now(), t));
                let now = from + since.elapsed().as_secs_f64();
                if t > now {
                    ctx.request_repaint_after(Duration::from_secs_f64(t - now));
                    break;
                }
            }
            latest = self.pending.take().map(|p| p.1);
            if current {
                self.pos = t;
            }
            if self.playing && t >= self.end {
                self.pause();
                break;
            }
        }
        if let Some(data) = latest {
            let (w, h) = turned(self.dw, self.dh, self.rot);
            let img = egui::ColorImage::from_rgb([w as usize, h as usize], &data);
            match &mut self.tex {
                Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
                None => self.tex = Some(ctx.load_texture("video", img, egui::TextureOptions::LINEAR)),
            }
        }
    }

    fn keys(&mut self, ctx: &egui::Context) {
        let key = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
        let frame = 1.0 / self.info.fps;
        if key(Modifiers::NONE, Key::Space) {
            self.toggle();
        }
        if key(Modifiers::SHIFT, Key::ArrowLeft) {
            self.seek(self.pos - 1.0);
        }
        if key(Modifiers::SHIFT, Key::ArrowRight) {
            self.seek(self.pos + 1.0);
        }
        if key(Modifiers::NONE, Key::ArrowLeft) {
            self.seek(self.pos - frame);
        }
        if key(Modifiers::NONE, Key::ArrowRight) {
            self.seek(self.pos + frame);
        }
        if key(Modifiers::SHIFT, Key::R) {
            self.rotate(3);
        }
        if key(Modifiers::NONE, Key::R) {
            self.rotate(1);
        }
        if key(Modifiers::NONE, Key::I) {
            self.start = self.pos.min(self.end - frame).max(0.0);
        }
        if key(Modifiers::NONE, Key::O) {
            self.end = self.pos.max(self.start + frame).min(self.info.duration);
        }
    }

    fn timeline(&mut self, ui: &mut egui::Ui) {
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 40.0), Sense::click_and_drag());
        let dur = self.info.duration.max(0.001);
        let m = 12.0;
        let span = (rect.width() - 2.0 * m).max(1.0);
        let x_of = |t: f64| rect.left() + m + (t / dur) as f32 * span;
        let (xs, xe, xp) = (x_of(self.start), x_of(self.end), x_of(self.pos));

        if let Some(p) = resp.interact_pointer_pos() {
            if self.tl_drag == 0 {
                let (ds, de) = ((p.x - (xs - 4.0)).abs(), (p.x - (xe + 4.0)).abs());
                self.tl_drag = if ds.min(de) > 8.0 { 3 } else if ds <= de { 1 } else { 2 };
            }
            let frame = 1.0 / self.info.fps;
            let mut t = ((p.x - rect.left() - m) / span).clamp(0.0, 1.0) as f64 * dur;
            match self.tl_drag {
                1 => {
                    t = t.min(self.end - frame).max(0.0);
                    self.start = t;
                }
                2 => {
                    t = t.max(self.start + frame).min(dur);
                    self.end = t;
                }
                _ => {}
            }
            if (t - self.pos).abs() > 1e-6 || self.playing {
                self.seek(t);
            }
        } else {
            self.tl_drag = 0;
        }

        let p = ui.painter();
        let bar = Rect::from_min_max(
            Pos2::new(rect.left() + m, rect.top() + 12.0),
            Pos2::new(rect.right() - m, rect.bottom() - 12.0),
        );
        p.rect_filled(bar, 0.0, Color32::from_gray(60));
        p.rect_filled(
            Rect::from_min_max(Pos2::new(xs, bar.top()), Pos2::new(xe, bar.bottom())),
            0.0,
            Color32::from_rgb(70, 130, 200),
        );
        let handle = Color32::from_rgb(255, 200, 0);
        let (ht, hb) = (bar.top() - 6.0, bar.bottom() + 6.0);
        p.rect_filled(Rect::from_min_max(Pos2::new(xs - 8.0, ht), Pos2::new(xs, hb)), 2.0, handle);
        p.rect_filled(Rect::from_min_max(Pos2::new(xe, ht), Pos2::new(xe + 8.0, hb)), 2.0, handle);
        p.line_segment(
            [Pos2::new(xp, rect.top() + 2.0), Pos2::new(xp, rect.bottom() - 2.0)],
            Stroke::new(2.0_f32, Color32::WHITE),
        );
    }

    fn video(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let avail = ui.available_rect_before_wrap();
        let resp = ui.allocate_rect(avail, Sense::click_and_drag());
        let inner = avail.shrink(14.0);
        let (vw, vh) = turned(self.info.w, self.info.h, self.rot);
        let (vw, vh) = (vw as f32, vh as f32);
        let scale = (inner.width() / vw).min(inner.height() / vh).max(0.01);
        let vid = Rect::from_center_size(inner.center(), Vec2::new(vw * scale, vh * scale));
        let to_screen = |x: f32, y: f32| Pos2::new(vid.left() + x * scale, vid.top() + y * scale);

        // --- crop interaction
        let hit = |p: Pos2, c: &[f32; 4]| -> u8 {
            let r = Rect::from_min_max(to_screen(c[0], c[1]), to_screen(c[2], c[3]));
            let tol = 12.0;
            if !r.expand(tol).contains(p) {
                return 0;
            }
            let (dl, dr) = ((p.x - r.left()).abs(), (p.x - r.right()).abs());
            let (dt, db) = ((p.y - r.top()).abs(), (p.y - r.bottom()).abs());
            let mut mask = 0;
            if dl.min(dr) < tol {
                mask |= if dl <= dr { L } else { R };
            }
            if dt.min(db) < tol {
                mask |= if dt <= db { T } else { B };
            }
            if mask == 0 { MOVE } else { mask }
        };
        if resp.drag_started() {
            let origin = ui.input(|i| i.pointer.press_origin());
            self.crop_drag = origin.map_or(0, |p| hit(p, &self.crop));
        }
        if resp.dragged() && self.crop_drag != 0 {
            if let Some(p) = resp.interact_pointer_pos() {
                let (px, py) = ((p.x - vid.left()) / scale, (p.y - vid.top()) / scale);
                let c = &mut self.crop;
                let d = self.crop_drag;
                if d == MOVE {
                    let delta = resp.drag_delta() / scale;
                    let dx = delta.x.clamp(-c[0], vw - c[2]);
                    let dy = delta.y.clamp(-c[1], vh - c[3]);
                    *c = [c[0] + dx, c[1] + dy, c[2] + dx, c[3] + dy];
                }
                if d & L != 0 {
                    c[0] = px.clamp(0.0, c[2] - MIN_CROP);
                }
                if d & R != 0 {
                    c[2] = px.clamp(c[0] + MIN_CROP, vw);
                }
                if d & T != 0 {
                    c[1] = py.clamp(0.0, c[3] - MIN_CROP);
                }
                if d & B != 0 {
                    c[3] = py.clamp(c[1] + MIN_CROP, vh);
                }
            }
        }
        if resp.drag_stopped() {
            self.crop_drag = 0;
        }
        let over = if self.crop_drag != 0 {
            self.crop_drag
        } else {
            resp.hover_pos().map_or(0, |p| hit(p, &self.crop))
        };
        let full = self.crop == [0.0, 0.0, vw, vh];
        let icon = match over {
            x if x == L | T || x == R | B => Some(CursorIcon::ResizeNwSe),
            x if x == R | T || x == L | B => Some(CursorIcon::ResizeNeSw),
            L | R => Some(CursorIcon::ResizeHorizontal),
            T | B => Some(CursorIcon::ResizeVertical),
            MOVE if !full => Some(CursorIcon::Move),
            _ => None,
        };
        if let Some(icon) = icon {
            ctx.set_cursor_icon(icon);
        }

        // --- painting
        let p = ui.painter();
        if let Some(tex) = &self.tex {
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            p.image(tex.id(), vid, uv, Color32::WHITE);
        }
        let c = self.crop;
        let r = Rect::from_min_max(to_screen(c[0], c[1]), to_screen(c[2], c[3]));
        let dim = Color32::from_black_alpha(160);
        p.rect_filled(Rect::from_min_max(vid.min, Pos2::new(vid.right(), r.top())), 0.0, dim);
        p.rect_filled(Rect::from_min_max(Pos2::new(vid.left(), r.bottom()), vid.max), 0.0, dim);
        p.rect_filled(Rect::from_min_max(Pos2::new(vid.left(), r.top()), r.left_bottom()), 0.0, dim);
        p.rect_filled(Rect::from_min_max(r.right_top(), Pos2::new(vid.right(), r.bottom())), 0.0, dim);
        let outline = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()];
        for w in outline.windows(2) {
            p.line_segment([w[0], w[1]], Stroke::new(3.0_f32, Color32::BLACK));
        }
        for w in outline.windows(2) {
            p.line_segment([w[0], w[1]], Stroke::new(1.0_f32, Color32::WHITE));
        }
        for (i, x) in [r.left(), r.center().x, r.right()].into_iter().enumerate() {
            for (j, y) in [r.top(), r.center().y, r.bottom()].into_iter().enumerate() {
                if (i, j) != (1, 1) {
                    let h = Rect::from_center_size(Pos2::new(x, y), Vec2::splat(10.0));
                    p.rect_filled(h.expand(1.0), 0.0, Color32::BLACK);
                    p.rect_filled(h, 0.0, Color32::WHITE);
                }
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let ctrl_c = ctx.input(|i| {
            i.events.iter().any(|e| matches!(e, egui::Event::Copy))
                || (i.modifiers.ctrl && i.key_pressed(Key::C))
        });
        if ctrl_c {
            abort(&self.shared);
        }
        let ctrl_w = ctx.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::W));
        if ctrl_w && !self.shared.writing.load(Ordering::SeqCst) {
            self.publish();
            let sh = self.shared.clone();
            std::thread::spawn(move || finish(&sh));
        }
        if self.shared.writing.load(Ordering::SeqCst) {
            if self.playing {
                self.pause();
            }
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.centered_and_justified(|ui| ui.heading("Writing file…"));
            });
            ctx.request_repaint_after(Duration::from_millis(200));
            return;
        }
        self.keys(ctx);
        self.pump(ctx);

        egui::TopBottomPanel::bottom("controls").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let label = if self.playing { "⏸" } else { "▶" };
                if ui.add(egui::Button::new(egui::RichText::new(label).size(22.0)).min_size(Vec2::splat(36.0))).clicked() {
                    self.toggle();
                }
                self.timeline(ui);
            });
            let (w, h, x, y) = self.crop_pixels();
            ui.label(format!(
                "{}    cut {} – {} ({})    crop {w}x{h}+{x}+{y}    rot {}°    Space: play   Left/Right: frame   I/O: mark   R: rotate   Ctrl+W: write and exit   Ctrl+C: quit",
                fmt(self.pos), fmt(self.start), fmt(self.end), fmt(self.end - self.start), self.rot as u32 * 90,
            ));
            ui.add_space(2.0);
        });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Color32::from_gray(20)))
            .show(ctx, |ui| self.video(ui, ctx));
        self.publish();
    }
}

// --- writing the result ----------------------------------------------------

fn ext_of(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn export(info: &Info, o: &Outcome, out: &Path, copy: bool, aborted: &AtomicBool) {
    let (w, h, x, y) = o.crop;
    let cropped = (w, h) != turned(info.w, info.h, o.rot);
    let changed = cropped || o.rot != 0; // the picture itself is modified
    let half_frame = 0.5 / info.fps;
    let (cut_start, cut_end) = (o.start > half_frame, o.end < info.duration - half_frame);
    let ext = ext_of(out);
    let same_container = ext == ext_of(&info.path);

    let mut c = Command::new("ffmpeg");
    c.args(["-hide_banner", "-loglevel", "error", "-stats", "-nostdin", "-y"]);
    if cut_start {
        c.args(["-ss", &format!("{:.3}", o.start)]);
    }
    if cut_end {
        c.args(["-to", &format!("{:.3}", o.end)]);
    }
    c.arg("-i").arg(&info.path).args(["-map", "0:v:0", "-map", "0:a?"]);
    let untouched = !cut_start && !cut_end && !changed;
    if (copy && !changed) || (untouched && same_container) {
        c.args(["-c", "copy"]);
    } else {
        let mut filters = Vec::new();
        if o.rot != 0 {
            filters.push(turn_filter(o.rot).to_string());
        }
        if cropped {
            filters.push(format!("crop={w}:{h}:{x}:{y}"));
        }
        if changed {
            c.args(["-vf", &filters.join(",")]);
        }
        // The output file's extension decides the format.
        match ext.as_str() {
            "webm" => {
                c.args(["-c:v", "libvpx-vp9", "-crf", "30", "-b:v", "0", "-c:a", "libopus"]);
            }
            "mp4" | "m4v" | "mov" | "mkv" => {
                c.args(["-c:v", "libx264", "-crf", "18", "-preset", "medium"]);
                // Keep the sound as it is unless the new container might not accept it.
                c.args(["-c:a", if same_container || ext == "mkv" { "copy" } else { "aac" }]);
                if ext != "mkv" {
                    c.args(["-movflags", "+faststart"]);
                }
            }
            _ => {} // leave the choice of codecs to ffmpeg
        }
    }
    // Write to a temporary file next to the target, so an existing file is
    // only replaced once the write has succeeded.
    let mut name = OsString::from(format!(".vtrim-{}-", std::process::id()));
    name.push(out.file_name().unwrap_or_default());
    let tmp = out.with_file_name(name);
    c.arg(&tmp).stdin(Stdio::null()).stdout(Stdio::null());
    let ok = match c.spawn() {
        Ok(mut child) => {
            WRITER.store(child.id() as i32, Ordering::SeqCst);
            if aborted.load(Ordering::SeqCst) {
                let _ = child.kill();
            }
            let status = child.wait();
            WRITER.store(0, Ordering::SeqCst);
            status.map(|s| s.success()).unwrap_or(false)
        }
        Err(e) => {
            eprintln!("vtrim: cannot run ffmpeg: {e}");
            false
        }
    };
    if !ok || aborted.load(Ordering::SeqCst) {
        let _ = std::fs::remove_file(&tmp);
        die("writing failed or was interrupted; nothing written");
    }
    if let Err(e) = std::fs::rename(&tmp, out) {
        let _ = std::fs::remove_file(&tmp);
        die(&format!("cannot write {}: {e}", out.display()));
    }
}

fn main() {
    let usage = "usage: vtrim [--copy] INPUT OUTPUT";
    let mut copy = false;
    let mut files = Vec::new();
    for a in std::env::args_os().skip(1) {
        match a.to_str() {
            Some("-c") | Some("--copy") => copy = true,
            Some("-h") | Some("--help") => {
                println!(
                    "Usage: vtrim [--copy] INPUT OUTPUT\n\n\
                     Space play/pause, Left/Right step a frame (Shift: 1 s), I/O set start/end,\n\
                     R rotate 90 degrees clockwise (Shift+R: counter-clockwise),\n\
                     Ctrl+W write the result to OUTPUT and exit, Ctrl+C exit without writing.\n\
                     The extension of OUTPUT decides the format.\n\n\
                     --copy   when not cropping, cut without re-encoding (fast and lossless,\n\
                     \x20        but the start snaps to a keyframe)"
                );
                return;
            }
            _ => files.push(PathBuf::from(a)),
        }
    }
    let [file, out] = <[PathBuf; 2]>::try_from(files).unwrap_or_else(|_| die(usage));
    if !file.is_file() {
        die(&format!("{}: no such file", file.display()));
    }
    if out.extension().is_none() {
        die(&format!("{}: the output name needs an extension such as .mp4", out.display()));
    }
    if out.is_dir() {
        die(&format!("{}: is a directory", out.display()));
    }
    if let (Ok(a), Ok(b)) = (file.canonicalize(), out.canonicalize()) {
        if a == b {
            die("input and output are the same file");
        }
    }
    let info = Arc::new(probe(&file));

    // Preview frames are scaled down to at most 1280 pixels on the long side.
    let k = (1280.0 / info.w.max(info.h) as f64).min(1.0);
    let dw = ((info.w as f64 * k / 2.0).round() as u32 * 2).max(2);
    let dh = ((info.h as f64 * k / 2.0).round() as u32 * 2).max(2);

    let shared = Arc::new(Shared {
        info: info.clone(),
        out,
        copy,
        outcome: Mutex::new(Outcome { start: 0.0, end: info.duration, rot: 0, crop: (info.w, info.h, 0, 0) }),
        audio: Mutex::new(None),
        writing: AtomicBool::new(false),
        aborted: AtomicBool::new(false),
    });
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (frame_tx, frame_rx) = mpsc::sync_channel(4);

    let win_k = (1280.0 / info.w as f32).min(720.0 / info.h as f32).min(1.0);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([info.w as f32 * win_k + 28.0, info.h as f32 * win_k + 28.0 + 76.0])
            .with_min_inner_size([420.0, 260.0]),
        ..Default::default()
    };
    let title = format!("vtrim: {}", file.file_name().unwrap_or_default().to_string_lossy());
    let (info2, shared2) = (info.clone(), shared.clone());
    let run = eframe::run_native(
        &title,
        options,
        Box::new(move |cc| {
            let sh = shared2.clone();
            // Ctrl+C in the terminal does the same as Ctrl+C in the window.
            let _ = ctrlc::set_handler(move || abort(&sh));
            let (i, ctx) = (info2.clone(), cc.egui_ctx.clone());
            std::thread::spawn(move || worker(i, dw, dh, cmd_rx, frame_tx, ctx));
            let mut app = App {
                dw,
                dh,
                cmd: cmd_tx,
                frames: frame_rx,
                gen: 0,
                tex: None,
                pending: None,
                pos: 0.0,
                start: 0.0,
                end: info2.duration,
                playing: false,
                clock: None,
                rot: 0,
                crop: [0.0, 0.0, info2.w as f32, info2.h as f32],
                crop_drag: 0,
                tl_drag: 0,
                shared: shared2,
                info: info2,
            };
            app.seek(0.0); // show the first frame
            Ok(Box::new(app))
        }),
    );
    if let Err(e) = run {
        die(&format!("cannot open window: {e}"));
    }
    if shared.writing.load(Ordering::SeqCst) {
        loop {
            std::thread::park(); // the writer thread exits the process when done
        }
    }
    die("window closed, nothing written");
}
