//! A tiny file + stderr logger.
//!
//! Release builds have no console, so everything also goes to
//! `%LOCALAPPDATA%\hyprwin\hyprwin.log` (truncated on every start).

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static FILE: Mutex<Option<File>> = Mutex::new(None);
static STDERR: AtomicBool = AtomicBool::new(true);

/// Stops echoing to stderr. Must be called after detaching from the
/// console: the stale stderr handle value can be reused by the log file.
pub fn disable_stderr() {
    STDERR.store(false, Ordering::Relaxed);
}

/// `%LOCALAPPDATA%\hyprwin`, where runtime state and logs live.
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("TEMP")).unwrap_or_else(|| ".".into());
    PathBuf::from(base).join("hyprwin")
}

/// What hyprwin was called before, newest first. Their config and data are
/// carried over, and the previous version is not run alongside this one.
pub const FORMER_NAMES: [&str; 2] = ["gromak", "tessera"];

/// Moves what the previous name left in its data folder into ours. Only call
/// this while no other instance runs, whatever its name.
///
/// `snap.txt` and `shadows.txt` matter most: after a crash they are the only
/// record of the user's own Windows settings. `hidden.txt` is not moved;
/// [`crate::wm::recover_hidden`] reads the old lists where they are.
pub fn migrate_legacy_data() {
    migrate_data(&data_dir());
}

fn migrate_data(dir: &Path) {
    let Some(base) = dir.parent() else { return };
    for name in FORMER_NAMES {
        for item in ["snap.txt", "shadows.txt", "launcher_history.txt", "orc"] {
            let (from, to) = (base.join(name).join(item), dir.join(item));
            if from.exists() && !to.exists() {
                let _ = std::fs::create_dir_all(dir);
                let _ = std::fs::rename(from, to);
            }
        }
    }
}

pub fn init(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(file) = File::create(path) {
        *FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
    }
}

pub fn write(level: &str, args: std::fmt::Arguments) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    let line = format!("{h:02}:{m:02}:{s:02}Z {level:<5} {args}\n");
    if STDERR.load(Ordering::Relaxed) {
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
    if let Some(file) = FILE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = file.write_all(line.as_bytes());
    }
}

#[macro_export]
macro_rules! info {
    ($($t:tt)*) => { $crate::log::write("INFO", format_args!($($t)*)) };
}

#[macro_export]
macro_rules! warn {
    ($($t:tt)*) => { $crate::log::write("WARN", format_args!($($t)*)) };
}

#[macro_export]
macro_rules! error {
    ($($t:tt)*) => { $crate::log::write("ERROR", format_args!($($t)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carries_data_over_from_the_newest_former_name() {
        let base = std::env::temp_dir().join(format!("hyprwin-data-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let write = |path: &str, text: &str| {
            let path = base.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let read = |path: &str| std::fs::read_to_string(base.join(path)).ok();
        write("tessera/snap.txt", "0");
        write("gromak/snap.txt", "1");
        write("gromak/orc/a.gif", "gif");
        write("gromak/launcher_history.txt", "old");
        write("hyprwin/launcher_history.txt", "new");

        migrate_data(&base.join("hyprwin"));

        assert_eq!(read("hyprwin/snap.txt").as_deref(), Some("1"));
        assert_eq!(read("hyprwin/orc/a.gif").as_deref(), Some("gif"));
        assert_eq!(read("hyprwin/launcher_history.txt").as_deref(), Some("new"));
        assert_eq!(read("gromak/snap.txt"), None);
        let _ = std::fs::remove_dir_all(&base);
    }
}
