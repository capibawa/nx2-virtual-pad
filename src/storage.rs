//! Files the app keeps in `%LOCALAPPDATA%\nx2-virtual-pad`.

use anyhow::{Context, Result};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

pub fn data_dir() -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA isn't set")?;
    let dir = PathBuf::from(base).join("nx2-virtual-pad");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

pub fn settings_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("settings.ini"))
}

/// The settings file's text, or `None` before the first save.
pub fn read_settings(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Replaces the file in one step, so a crash mid-write can't leave it half written.
pub fn write_settings(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

/// Starts this run's log, keeping the previous run's next to it.
pub fn open_log() -> Result<(File, PathBuf)> {
    let dir = data_dir()?;
    let path = dir.join("nx2-virtual-pad.log");
    match fs::rename(&path, dir.join("nx2-virtual-pad.previous.log")) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("keeping the previous log {}", path.display()));
        }
        _ => {}
    }
    let file = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
    Ok((file, path))
}
