//! Best-effort recovery helpers for state files and directories.

use std::fs;
use std::path::{Path, PathBuf};

pub fn backup_corrupt(path: &Path) -> Option<PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let backup = path.with_file_name(format!("{name}.corrupt.{stamp}"));
    if fs::rename(path, &backup).is_ok() { Some(backup) } else { None }
}

pub fn clean_tmp_siblings(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".tmp") || name.contains(".tmp-") {
            let _ = fs::remove_file(entry.path());
        }
    }
}
