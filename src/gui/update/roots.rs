//! gui/update/roots.rs
//!
//! Root-folder management.
//! Roots are DB-backed persistent library configuration.
//! The GUI keeps an in-memory copy in `state.roots`, but add/remove operations
//! write through to SQLite immediately.

use std::fs;
use std::path::{Path, PathBuf};

use iced::Task;
use rfd::FileDialog;

use crate::core;

use super::super::state::{Message, Sonora, ViewMode};
use super::playback;
use super::selection::{clear_selection_and_inspector, preload_album_covers};
use super::util::spawn_blocking;

pub(crate) fn root_input_changed(state: &mut Sonora, value: String) -> Task<Message> {
    state.root_input = value;
    Task::none()
}

pub(crate) fn browse_root_pressed(state: &mut Sonora) -> Task<Message> {
    if state.scanning || state.saving {
        return Task::none();
    }

    Task::perform(
        spawn_blocking(|| FileDialog::new().pick_folder()),
        Message::RootFolderChosen,
    )
}

pub(crate) fn root_folder_chosen(state: &mut Sonora, selected: Option<PathBuf>) -> Task<Message> {
    let Some(path) = selected else {
        // Dialog canceled: leave roots, input, and status unchanged.
        return Task::none();
    };

    add_root_path(state, path, false)
}

pub(crate) fn add_root_pressed(state: &mut Sonora) -> Task<Message> {
    if state.scanning || state.saving {
        return Task::none();
    }

    let input = state.root_input.trim().to_string();
    if input.is_empty() {
        return Task::none();
    }

    add_root_path(state, PathBuf::from(input), true)
}

fn add_root_path(
    state: &mut Sonora,
    requested_path: PathBuf,
    clear_manual_input: bool,
) -> Task<Message> {
    let path = match normalize_root_path(&requested_path) {
        Ok(path) => path,
        Err(error) => {
            state.status = error;
            return Task::none();
        }
    };

    if root_is_already_added(&state.roots, &path) {
        state.status = format!("Already added: {}", path.display());

        if clear_manual_input {
            state.root_input.clear();
        }

        return Task::none();
    }

    let result = (|| -> Result<Vec<PathBuf>, String> {
        let db_path = core::db::default_db_path()?;
        let db = core::db::Db::open(&db_path)?;

        db.add_root(&path)?;
        db.load_roots()
    })();

    match result {
        Ok(mut roots) => {
            roots.sort();
            state.roots = roots;

            if clear_manual_input {
                state.root_input.clear();
            }

            state.status = format!("Added folder: {}", path.display());
        }
        Err(error) => {
            state.status = format!("Could not add folder: {error}");
        }
    }

    Task::none()
}

fn normalize_root_path(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Err(format!("Not a folder: {}", path.display()));
    }

    std::path::absolute(path)
        .map_err(|error| format!("Could not resolve folder '{}': {error}", path.display()))
}

fn root_is_already_added(existing_roots: &[PathBuf], candidate: &Path) -> bool {
    existing_roots
        .iter()
        .any(|existing| paths_refer_to_same_root(existing, candidate))
}

fn paths_refer_to_same_root(left: &Path, right: &Path) -> bool {
    let left = comparison_path(left);
    let right = comparison_path(right);

    paths_equal_for_platform(&left, &right)
}

fn comparison_path(path: &Path) -> PathBuf {
    fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(windows)]
fn paths_equal_for_platform(left: &Path, right: &Path) -> bool {
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

#[cfg(not(windows))]
fn paths_equal_for_platform(left: &Path, right: &Path) -> bool {
    left == right
}

/// Remove one configured folder. The database decides which tracks still
/// belong to another root, even when the folder is currently offline.
pub(crate) fn remove_root(state: &mut Sonora, index: usize) -> Task<Message> {
    if state.scanning || state.saving {
        return Task::none();
    }

    let Some(removed) = state.roots.get(index).cloned() else {
        return Task::none();
    };

    // Removing a folder can invalidate the current editing targets.
    if state.inspector_dirty {
        state.status = "Save or discard inspector edits before removing a folder.".into();
        return Task::none();
    }

    // Leave all GUI state intact if the transaction fails.
    let result = core::db::default_db_path()
        .and_then(|path| core::db::Db::open(&path))
        .and_then(|db| db.remove_root(&removed));

    let (mut remaining, deleted) = match result {
        Ok(result) => result,
        Err(error) => {
            state.status = format!("Could not remove folder: {error}");
            return Task::none();
        }
    };

    remaining.sort();
    state.roots = remaining;
    let count = deleted.len();
    state.status = format!(
        "Removed folder: {} (removed {count} track record{})",
        removed.display(),
        if count == 1 { "" } else { "s" }
    );

    // A parent folder may still cover every track. Keep the current selection
    // and playback position if the dataset did not change.
    if deleted.is_empty() {
        return Task::none();
    }

    // The deleted ID set spans Library, Hidden and Missing. Filter the active
    // scope in memory and evict cached artwork even for other scopes.
    state.cover_cache.retain(|id, _| !deleted.contains(id));
    let old_len = state.tracks.len();
    state
        .tracks
        .retain(|row| !row.id.is_some_and(|id| deleted.contains(&id)));
    let rows_changed = old_len != state.tracks.len();

    if rows_changed {
        // Clear the inspector only if its selection lost a track.
        if state.selected_track.is_some_and(|id| deleted.contains(&id))
            || state.selected_tracks.iter().any(|id| deleted.contains(id))
        {
            clear_selection_and_inspector(state);
        }

        state.last_clicked_track = None;
        state.last_album_press = None;
        state.tracks_scroll_offset_y = 0.0;

        // Rebuild row indices, albums, shuffle order, normalized search rows,
        // sorted Track View IDs and the search-independent playback queue.
        state.rebuild_library_caches();
    }

    let transport = match state.now_playing {
        Some(id) if deleted.contains(&id) => playback::stop(state),
        Some(_) if rows_changed => {
            // Discard any preloaded successor that just left the library.
            playback::refresh_next_queue_hint(state);
            Task::none()
        }
        _ => Task::none(),
    };

    // A surviving album may now use a different representative track.
    if rows_changed && state.view_mode == ViewMode::Albums {
        return Task::batch([transport, preload_album_covers(state)]);
    }

    transport
}
