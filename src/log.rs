//! %LOCALAPPDATA%\Roomtone\logs にテキストで残す最小のロガー.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use windows::Win32::System::SystemInformation::GetLocalTime;

const MAX_BYTES: u64 = 1024 * 1024;
const KEEP: u32 = 3;

static GATE: Mutex<()> = Mutex::new(());

pub fn dir() -> PathBuf {
    crate::util::local_dir().join("logs")
}

pub fn file_path() -> PathBuf {
    dir().join("Roomtone.log")
}

pub fn write(level: &str, message: &str) {
    let t = unsafe { GetLocalTime() };
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [{level}] {message}\r\n",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    let _guard = GATE.lock().unwrap_or_else(|e| e.into_inner());
    // ログが書けなくても本体は止めない
    let _ = (|| -> std::io::Result<()> {
        fs::create_dir_all(dir())?;
        rotate()?;
        OpenOptions::new().create(true).append(true).open(file_path())?.write_all(line.as_bytes())
    })();
}

fn rotate() -> std::io::Result<()> {
    let path = file_path();
    match fs::metadata(&path) {
        Ok(m) if m.len() >= MAX_BYTES => {}
        _ => return Ok(()),
    }
    for i in (1..KEEP).rev() {
        let src = PathBuf::from(format!("{}.{i}", path.display()));
        if src.exists() {
            fs::rename(&src, format!("{}.{}", path.display(), i + 1))?;
        }
    }
    fs::rename(&path, format!("{}.1", path.display()))
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::log::write("INFO", &format!($($arg)*)) };
}

#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => { $crate::log::write("WARN", &format!($($arg)*)) };
}

#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => { $crate::log::write("ERROR", &format!($($arg)*)) };
}
