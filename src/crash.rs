//! A panic is appended to `crash.log` in the settings folder (with a backtrace), so a crash of
//! the windowed app, which has no console on Windows, leaves a trace to report.

use std::io::Write;
use std::path::PathBuf;

/// The log grows to about this size, then starts over.
const MAX_LOG: u64 = 1 << 20;

pub(crate) fn log_path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("edittr").join("crash.log"))
}

pub(crate) fn install() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = append(&entry(info));
        default(info);
    }));
}

fn entry(info: &std::panic::PanicHookInfo<'_>) -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let thread = std::thread::current();
    format!(
        "--- unix time {secs}, edittr {} on {} {}\nthread '{}' {info}\n{}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        thread.name().unwrap_or("unnamed"),
        std::backtrace::Backtrace::force_capture(),
    )
}

fn append(entry: &str) -> std::io::Result<()> {
    let path = log_path().ok_or(std::io::ErrorKind::NotFound)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let full = std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(!full)
        .write(true)
        .truncate(full)
        .open(path)?;
    file.write_all(entry.as_bytes())
}
