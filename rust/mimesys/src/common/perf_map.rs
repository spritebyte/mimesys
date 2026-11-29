//! Debugging: MIMESYS_PERF_MAP=1 lists JIT-translated blocks in /tmp/perf-<pid>.map, so
//! `perf report` names them (EE / VU blocks by guest address) instead of showing bare
//! addresses. Lines are "start size name" in hex, as perf expects.

use std::io::Write;
use std::sync::Mutex;

fn file() -> Option<&'static Mutex<std::fs::File>> {
    static F: std::sync::OnceLock<Option<Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        if std::env::var("MIMESYS_PERF_MAP").map_or(true, |v| v == "0") { return None; }
        let path = format!("/tmp/perf-{}.map", std::process::id());
        std::fs::OpenOptions::new().create(true).append(true).open(path).ok().map(Mutex::new)
    }).as_ref()
}

/// Whether blocks are being listed
pub fn on() -> bool { file().is_some() }

/// List one translated block
pub fn note(code: *const u8, size: usize, name: std::fmt::Arguments) {
    if let Some(f) = file() {
        let line = format!("{:x} {:x} {}\n", code as usize, size.max(1), name);
        if let Ok(mut f) = f.lock() { let _ = f.write_all(line.as_bytes()); }
    }
}
