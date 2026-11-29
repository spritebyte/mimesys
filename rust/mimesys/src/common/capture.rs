//! Debugging: record a run as video + sound, and record / replay its input, to compare
//! one version of a core with another.
//!
//! - `MIMESYS_CAPTURE=/path/name`: from the first frame on, each emulated frame goes to
//!   `ffmpeg` (lossless RGB H.264, `name.video.mkv`), the sound it made to `name.audio.f32`
//!   (raw stereo f32), and a line `frame video-hash audio-hash` to `name.hashes.txt`.
//!   When capturing ends (the game is closed, or after `MIMESYS_CAPTURE_FRAMES` frames)
//!   the two are muxed into `name.mkv` (sound as FLAC); `name.mux.sh` does it by hand if
//!   that never happened. Timing is the emulated one: a game running at 20 fps on the
//!   host still gives a full-speed video with the sound in sync.
//! - `MIMESYS_CAPTURE_CRF=n`: H.264 quality (default 0 = lossless, big; 18 looks the
//!   same and is far smaller). The hashes are always of the exact frames.
//! - `MIMESYS_CAPTURE_SIZE=WxH`: the video's size (default: the first frame's, or 640x480
//!   when that's a placeholder under 64 pixels); every
//!   frame is scaled to it (nearest pixel), as a core may change resolution.
//! - `MIMESYS_INPUT_REC=file`: write each frame's input (buttons, extra word, analog
//!   sticks, pointer) to `file`; `MIMESYS_INPUT_PLAY=file`: play it back instead of the
//!   live input (live input again once the file ends).
//!
//! Comparing two versions: same game, `MIMESYS_INPUT_PLAY` from one recording, and
//! `tools/compare_captures.py a b` (or `diff a.hashes.txt b.hashes.txt`) shows the first
//! frame whose picture or sound differs. (Threaded parts
//! of a core can make runs differ by themselves: PS2 `PS2_MTVU=0` keeps VU1 in step.)

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

/// One frame's input, as the frontend gave it
#[derive(Clone, Copy, Default, PartialEq)]
pub struct FrameInput {
    pub buttons: u32,
    pub ext: u32,
    pub analog: [[u8; 4]; 4],
    pub pointer: (i32, i32, u32),
}

impl FrameInput {
    fn line(&self, frame: u64) -> String {
        let a: Vec<String> = self.analog.iter().map(|p| format!("{},{},{},{}", p[0], p[1], p[2], p[3])).collect();
        format!("{frame} {:X} {:X} {} {},{},{}\n", self.buttons, self.ext, a.join(" "), self.pointer.0, self.pointer.1, self.pointer.2)
    }
    fn parse(l: &str) -> Option<(u64, FrameInput)> {
        let mut it = l.split_whitespace();
        let frame = it.next()?.parse().ok()?;
        let buttons = u32::from_str_radix(it.next()?, 16).ok()?;
        let ext = u32::from_str_radix(it.next()?, 16).ok()?;
        let mut analog = [[128u8; 4]; 4];
        for p in analog.iter_mut() {
            let v: Vec<u8> = it.next()?.split(',').filter_map(|x| x.parse().ok()).collect();
            if v.len() != 4 { return None; }
            p.copy_from_slice(&v);
        }
        let v: Vec<i64> = it.next()?.split(',').filter_map(|x| x.parse().ok()).collect();
        if v.len() != 3 { return None; }
        Some((frame, FrameInput { buttons, ext, analog, pointer: (v[0] as i32, v[1] as i32, v[2] as u32) }))
    }
}

/// ffmpeg's video encoder settings: lossless RGB H.264 when this ffmpeg has it (Fedora's
/// ffmpeg-free doesn't), else FFV1 (lossless, in every ffmpeg)
fn encoder() -> Vec<String> {
    let list = Command::new("ffmpeg").args(["-hide_banner", "-encoders"]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let has = |n: &str| list.lines().any(|l| l.split_whitespace().nth(1) == Some(n));
    let v: &[&str] = if has("libx264rgb") {
        &["-c:v", "libx264rgb", "-preset", "ultrafast", "-crf", "CRF"]
    } else if has("libx264") {
        &["-c:v", "libx264", "-preset", "ultrafast", "-crf", "CRF", "-pix_fmt", "yuv444p"]
    } else {
        &["-c:v", "ffv1", "-level", "3", "-slices", "4", "-threads", "4"]
    };
    v.iter().map(|s| if *s == "CRF" { crf() } else { s.to_string() }).collect()
}

fn crf() -> String {
    std::env::var("MIMESYS_CAPTURE_CRF").ok().filter(|v| v.parse::<u32>().is_ok()).unwrap_or_else(|| "0".into())
}

fn hash(b: &[u8]) -> u64 {
    // FNV-1a, 8 bytes at a time (only ever compared with itself)
    let mut h: u64 = 0xCBF2_9CE4_8422_2325;
    let mut c = b.chunks_exact(8);
    for w in &mut c { h = (h ^ u64::from_le_bytes(w.try_into().unwrap())).wrapping_mul(0x100_0000_01B3); }
    for &x in c.remainder() { h = (h ^ x as u64).wrapping_mul(0x100_0000_01B3); }
    h
}

struct Video {
    child: Child,
    pipe: Option<BufWriter<ChildStdin>>,
    size: (usize, usize),
    buf: Vec<u8>,
}

pub struct Capture {
    base: String,
    video: Option<Video>,
    audio: Option<BufWriter<File>>,
    hashes: Option<BufWriter<File>>,
    fps: f64,
    rate: u32,
    want: Option<(usize, usize)>,
    frames: u64,
    stop_at: Option<u64>,
    done: bool,
    // input
    frame: u64,
    rec: Option<BufWriter<File>>,
    play: Option<std::iter::Peekable<std::vec::IntoIter<(u64, FrameInput)>>>,
    /// the live input (what the frontend set)
    pub live: FrameInput,
}

impl Capture {
    /// From the environment; None when nothing is asked for
    pub fn from_env(frame_usec: i64, rate: u32) -> Option<Self> {
        let base = std::env::var("MIMESYS_CAPTURE").ok().filter(|s| !s.is_empty());
        let rec = std::env::var("MIMESYS_INPUT_REC").ok().filter(|s| !s.is_empty());
        let play = std::env::var("MIMESYS_INPUT_PLAY").ok().filter(|s| !s.is_empty());
        if base.is_none() && rec.is_none() && play.is_none() { return None; }
        let fps = if frame_usec > 0 { 1e6 / frame_usec as f64 } else { 60.0 };
        let want = std::env::var("MIMESYS_CAPTURE_SIZE").ok().and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        });
        let stop_at = std::env::var("MIMESYS_CAPTURE_FRAMES").ok().and_then(|s| s.parse().ok());
        let mut c = Capture {
            base: base.clone().unwrap_or_default(), video: None, audio: None, hashes: None, fps, rate, want, frames: 0, stop_at,
            done: base.is_none(), frame: 0, rec: None, play: None, live: FrameInput { analog: [[128; 4]; 4], pointer: (-1, -1, 0), ..Default::default() },
        };
        if let Some(b) = &base {
            c.audio = File::create(format!("{b}.audio.f32")).ok().map(BufWriter::new);
            c.hashes = File::create(format!("{b}.hashes.txt")).ok().map(BufWriter::new);
            crate::dlog!("Capture: {b}.mkv ({fps:.3} fps, sound {rate} Hz; {b}.hashes.txt per frame)");
        }
        if let Some(r) = rec {
            c.rec = File::create(&r).ok().map(BufWriter::new);
            crate::dlog!("Capture: recording input to {r}");
        }
        if let Some(p) = play {
            match File::open(&p) {
                Ok(f) => {
                    let v: Vec<(u64, FrameInput)> = BufReader::new(f).lines().map_while(Result::ok).filter_map(|l| FrameInput::parse(&l)).collect();
                    crate::dlog!("Capture: playing back input from {p} ({} frames)", v.len());
                    c.play = Some(v.into_iter().peekable());
                }
                Err(e) => crate::dlog!("Capture: can't read {p}: {e}"),
            }
        }
        Some(c)
    }

    /// The input for the frame about to run (recorded / played back)
    pub fn input(&mut self) -> FrameInput {
        let mut i = self.live;
        if let Some(p) = &mut self.play {
            while p.peek().is_some_and(|x| x.0 < self.frame) { p.next(); }
            match p.peek() {
                Some(&(f, v)) if f == self.frame => { i = v; p.next(); }
                Some(_) => {}
                None => { crate::dlog!("Capture: input playback ended at frame {}", self.frame); self.play = None; }
            }
        }
        if let Some(r) = &mut self.rec { let _ = r.write_all(i.line(self.frame).as_bytes()); }
        i
    }

    /// Still capturing pictures and sound (else `frame` only counts)
    pub fn capturing(&self) -> bool { !self.done }

    /// After a frame ran: its picture (RGBA, w × h) and the sound it made
    pub fn frame(&mut self, rgba: &[u8], w: usize, h: usize, audio: &[f32]) {
        self.frame += 1;
        if self.done { return; }
        if w == 0 || h == 0 || rgba.len() < w * h * 4 { return; }
        if self.video.is_none() {
            // (a core may start with a placeholder picture, the PS2 a 1-pixel one: use
            // 640x480 then; sizes even, as the encoders want)
            let size = self.want.unwrap_or(if w < 64 || h < 64 { (640, 480) } else { (w, h) });
            let size = ((size.0.max(2) + 1) & !1, (size.1.max(2) + 1) & !1);
            self.video = self.start_video(size);
            if self.video.is_none() { self.done = true; return; }
        }
        let vh = hash(&rgba[..w * h * 4]);
        let ab: Vec<u8> = audio.iter().flat_map(|s| s.to_le_bytes()).collect();
        let ah = hash(&ab);
        if let Some(a) = &mut self.audio { let _ = a.write_all(&ab); }
        if let Some(hs) = &mut self.hashes { let _ = writeln!(hs, "{} {vh:016X} {ah:016X} {w}x{h} {}", self.frames, audio.len() / 2); }
        if let Some(v) = &mut self.video {
            let (ow, oh) = v.size;
            v.buf.resize(ow * oh * 4, 0);
            for y in 0..oh {
                let sy = y * h / oh;
                for x in 0..ow {
                    let sx = x * w / ow;
                    let s = (sy * w + sx) * 4;
                    let d = (y * ow + x) * 4;
                    v.buf[d..d + 4].copy_from_slice(&rgba[s..s + 4]);
                }
            }
            if let Some(p) = &mut v.pipe {
                if p.write_all(&v.buf).is_err() {
                    crate::dlog!("Capture: ffmpeg stopped taking frames");
                    v.pipe = None;
                }
            }
        }
        self.frames += 1;
        if self.stop_at.is_some_and(|n| self.frames >= n) {
            crate::dlog!("Capture: {} frames done", self.frames);
            self.finish();
        }
    }

    fn start_video(&self, (w, h): (usize, usize)) -> Option<Video> {
        let b = &self.base;
        let out = format!("{b}.video.mkv");
        let enc = encoder();
        // (ffmpeg's own messages: name.ffmpeg.log)
        let log = File::create(format!("{b}.ffmpeg.log")).map(Stdio::from).unwrap_or_else(|_| Stdio::inherit());
        let mut args: Vec<String> = ["-y", "-loglevel", "warning", "-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{w}x{h}"), "-r", &format!("{}", self.fps), "-i", "-"]
            .iter().map(|s| s.to_string()).collect();
        args.extend(enc.iter().cloned());
        args.push(out.clone());
        let child = Command::new("ffmpeg").args(&args).stdin(Stdio::piped()).stderr(log).spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => { crate::dlog!("Capture: can't start ffmpeg ({e}): no video, sound and hashes only"); return None; }
        };
        let pipe = child.stdin.take().map(|p| BufWriter::with_capacity(1 << 20, p));
        let mux = self.mux_cmd();
        if let Ok(mut f) = File::create(format!("{b}.mux.sh")) { let _ = writeln!(f, "#!/bin/sh\n{mux}"); }
        crate::dlog!("Capture: video {w}x{h} via ffmpeg ({})", enc[1]);
        Some(Video { child, pipe, size: (w, h), buf: Vec::new() })
    }

    fn mux_cmd(&self) -> String {
        let b = &self.base;
        format!("ffmpeg -y -loglevel error -i '{b}.video.mkv' -f f32le -ar {} -ac 2 -i '{b}.audio.f32' -c:v copy -c:a flac '{b}.mkv'", self.rate)
    }

    /// Stop capturing: close the files, let ffmpeg finish, mux video and sound
    pub fn finish(&mut self) {
        if self.done { return; }
        self.done = true;
        if let Some(a) = &mut self.audio { let _ = a.flush(); }
        if let Some(h) = &mut self.hashes { let _ = h.flush(); }
        self.audio = None;
        self.hashes = None;
        if let Some(mut v) = self.video.take() {
            if let Some(mut p) = v.pipe.take() { let _ = p.flush(); }
            let _ = v.child.wait();
            let b = &self.base;
            if std::fs::metadata(format!("{b}.video.mkv")).map_or(true, |m| m.len() == 0) {
                // (no video came out: keep the sound at least)
                let cmd = format!("ffmpeg -y -loglevel error -f f32le -ar {} -ac 2 -i '{b}.audio.f32' -c:a flac '{b}.flac'", self.rate);
                let ok = Command::new("sh").arg("-c").arg(&cmd).status().is_ok_and(|s| s.success());
                if ok {
                    let _ = std::fs::remove_file(format!("{b}.audio.f32"));
                    let _ = std::fs::remove_file(format!("{b}.mux.sh"));
                }
                crate::dlog!("Capture: ffmpeg made no video (see {b}.ffmpeg.log){}", if ok { format!("; sound in {b}.flac") } else { String::new() });
                return;
            }
            let ok = Command::new("sh").arg("-c").arg(self.mux_cmd()).status().is_ok_and(|s| s.success());
            if ok {
                let _ = std::fs::remove_file(format!("{b}.video.mkv"));
                let _ = std::fs::remove_file(format!("{b}.audio.f32"));
                let _ = std::fs::remove_file(format!("{b}.mux.sh"));
                if std::fs::metadata(format!("{b}.ffmpeg.log")).is_ok_and(|m| m.len() == 0) { let _ = std::fs::remove_file(format!("{b}.ffmpeg.log")); }
                crate::dlog!("Capture: wrote {b}.mkv ({} frames)", self.frames);
            } else {
                crate::dlog!("Capture: muxing failed; run {b}.mux.sh");
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(r) = &mut self.rec { let _ = r.flush(); }
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_lines_round_trip() {
        let i = FrameInput { buttons: 0x1234, ext: 0xAB, analog: [[1, 2, 3, 4], [128; 4], [0, 255, 7, 9], [128; 4]], pointer: (-1, 200, 3) };
        let (f, j) = FrameInput::parse(&i.line(77)).unwrap();
        assert_eq!(f, 77);
        assert!(i == j);
    }

    fn bare() -> Capture {
        Capture { base: String::new(), video: None, audio: None, hashes: None, fps: 60.0, rate: 48_000, want: None, frames: 0, stop_at: None,
            done: true, frame: 0, rec: None, play: None, live: FrameInput { analog: [[128; 4]; 4], pointer: (-1, -1, 0), ..Default::default() } }
    }

    #[test]
    fn recorded_input_plays_back() {
        let path = std::env::temp_dir().join(format!("mimesys_input_{}.txt", std::process::id()));
        let mut c = bare();
        c.rec = Some(BufWriter::new(File::create(&path).unwrap()));
        let mut seen = Vec::new();
        for f in 0..20u32 {
            c.live.buttons = f * 3;
            c.live.analog[1] = [f as u8, 0, 255, 9];
            seen.push(c.input());
            c.frame(&[], 0, 0, &[]);
        }
        drop(c);
        let mut p = bare();
        let v: Vec<(u64, FrameInput)> = BufReader::new(File::open(&path).unwrap()).lines().map_while(Result::ok).filter_map(|l| FrameInput::parse(&l)).collect();
        p.play = Some(v.into_iter().peekable());
        for want in &seen {
            p.live.buttons = 0xFFFF;          // (live input ignored while playing back)
            assert!(p.input() == *want);
            p.frame(&[], 0, 0, &[]);
        }
        p.live.buttons = 0xFFFF;
        assert_eq!(p.input().buttons, 0xFFFF);  // (the file ended: live again)
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod capture_tests {
    /// Debugging: MIMESYS_CAPTURE=/tmp/x cargo test capture_writes_a_video -- --ignored
    #[test]
    #[ignore]
    fn capture_writes_a_video() {
        let mut c = super::Capture::from_env(16_683, 48_000).expect("MIMESYS_CAPTURE");
        for f in 0..120usize {
            // (a 1-pixel placeholder first, as the PS2 before its display is set up; an
            // odd size)
            let (w, h) = if f < 3 { (1, 1) } else if f < 60 { (321, 241) } else { (640, 448) };
            let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % w + f) as u8, (i / w) as u8, (f * 2) as u8, 255]).collect();
            let audio: Vec<f32> = (0..800).flat_map(|i| { let t = (f * 800 + i) as f32 / 48_000.0; let s = (t * 440.0 * std::f32::consts::TAU).sin() * 0.3; [s, s] }).collect();
            c.frame(&px, w, h, &audio);
        }
        c.finish();
    }
}
