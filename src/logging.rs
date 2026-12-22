//! Recent activity for the in-app Logs page and an append-only file for diagnostics.

use std::collections::VecDeque;
#[cfg(not(test))]
use std::fs::{File, OpenOptions};
#[cfg(not(test))]
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LINES: usize = 600;

static LINES: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();
static VERSION: AtomicU64 = AtomicU64::new(0);

fn lines() -> &'static Mutex<VecDeque<String>> {
    LINES.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// Adds a timestamped line to the Logs page and the log file.
pub fn push(message: impl AsRef<str>) {
    let line = format!("{} {}", timestamp(), message.as_ref().trim_end());
    if let Ok(mut lines) = lines().lock() {
        if lines.len() >= MAX_LINES {
            lines.pop_front();
        }
        lines.push_back(line.clone());
    }
    VERSION.fetch_add(1, Ordering::Relaxed);
    append_file(&line);
}

pub fn version() -> u64 {
    VERSION.load(Ordering::Relaxed)
}

pub fn snapshot() -> Vec<String> {
    lines()
        .lock()
        .map(|lines| lines.iter().cloned().collect())
        .unwrap_or_default()
}

pub fn clear() {
    if let Ok(mut lines) = lines().lock() {
        lines.clear();
    }
    VERSION.fetch_add(1, Ordering::Relaxed);
}

/// Where the persistent log file lives (`%LOCALAPPDATA%\Rustonos\rustonos.log` on Windows).
pub fn file_path() -> Option<PathBuf> {
    let base = dirs::data_local_dir().or_else(dirs::cache_dir)?;
    Some(base.join("Rustonos").join("rustonos.log"))
}

fn timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    format!("{h:02}:{m:02}:{s:02} UTC")
}

#[cfg(not(test))]
fn append_file(line: &str) {
    static FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();
    let slot = FILE.get_or_init(|| {
        let file = file_path().and_then(|path| {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            OpenOptions::new().create(true).append(true).open(&path).ok()
        });
        Mutex::new(file)
    });
    if let Ok(mut guard) = slot.lock() {
        if let Some(file) = guard.as_mut() {
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
    }
}

#[cfg(test)]
fn append_file(_line: &str) {}
