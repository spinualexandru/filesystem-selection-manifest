//! File name comparison that follows the platform: ignoring case on Windows,
//! and exact elsewhere.

use std::{
    ffi::{OsStr, OsString},
    fs,
    path::{Component, Path, PathBuf},
};

pub(crate) fn same_name(left: &OsStr, right: &OsStr) -> bool {
    left == right || (cfg!(windows) && name_key(left) == name_key(right))
}

/// Return a form of `path` that is equal for paths the platform treats as equal.
pub(crate) fn path_key(path: &Path) -> PathBuf {
    if !cfg!(windows) {
        return path.to_path_buf();
    }
    path.components()
        .map(|component| name_key(component.as_os_str()))
        .collect()
}

/// Replace each name in `relative` with its spelling on disk.
///
/// Windows finds `Folder` when asked for `folder`, so without this the same
/// entry could be selected under two names. Names that cannot be looked up are
/// kept as written.
pub(crate) fn on_disk_path(directory: &Path, relative: &Path) -> PathBuf {
    if !cfg!(windows) {
        return relative.to_path_buf();
    }
    let mut resolved = PathBuf::new();
    for component in relative.components() {
        let name = component.as_os_str();
        let found = match component {
            Component::Normal(_) => on_disk_name(&directory.join(&resolved), name),
            _ => None,
        };
        resolved.push(found.as_deref().unwrap_or(name));
    }
    resolved
}

fn on_disk_name(directory: &Path, name: &OsStr) -> Option<OsString> {
    let mut found = None;
    for child in fs::read_dir(directory).ok()?.flatten() {
        let child = child.file_name();
        // Directories can opt in to case sensitivity, so prefer an exact match.
        if child == name {
            return Some(child);
        }
        if found.is_none() && same_name(&child, name) {
            found = Some(child);
        }
    }
    found
}

fn name_key(name: &OsStr) -> OsString {
    match name.to_str() {
        Some(name) => name
            .chars()
            .map(simple_uppercase)
            .collect::<String>()
            .into(),
        None => name.to_os_string(),
    }
}

/// Uppercase a character unless that would expand it. Windows compares names
/// character by character, so `ß` and `SS` are different names.
fn simple_uppercase(character: char) -> char {
    let mut uppercase = character.to_uppercase();
    match (uppercase.next(), uppercase.next()) {
        (Some(single), None) => single,
        _ => character,
    }
}
