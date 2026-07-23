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

use super::super::state::{LibraryScope, Message, Sonora};
use super::selection::clear_selection_and_inspector;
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

pub(crate) fn remove_root(state: &mut Sonora, index: usize) -> Task<Message> {
    if state.scanning || state.saving {
        return Task::none();
    }

    if index >= state.roots.len() {
        return Task::none();
    }

    let removed = state.roots[index].clone();

    let result = (|| -> Result<usize, String> {
        let db_path = core::db::default_db_path()?;
        let db = core::db::Db::open(&db_path)?;

        db.remove_root(&removed)?;
        let remaining_roots = db.load_roots()?;
        let deleted = db.delete_uncovered_tracks_under_root(&removed, &remaining_roots)?;

        Ok(deleted)
    })();

    match result {
        Ok(deleted_count) => {
            state.roots.remove(index);

            let reload = match state.library_scope {
                LibraryScope::Library => core::load_visible_tracks_from_db(),
                LibraryScope::Hidden => core::load_hidden_tracks_from_db(),
                LibraryScope::Missing => core::load_missing_tracks_from_db(),
            };

            match reload {
                Ok((rows, failures)) => {
                    state.tracks = rows;
                    state.rebuild_library_derived_state();
                    clear_selection_and_inspector(state);

                    state.status = if failures == 0 {
                        format!(
                            "Removed folder: {} (removed {} uncovered track record{})",
                            removed.display(),
                            deleted_count,
                            if deleted_count == 1 { "" } else { "s" }
                        )
                    } else {
                        format!(
                            "Removed folder: {} (removed {} uncovered track record{}, reloaded with {} tag read failures)",
                            removed.display(),
                            deleted_count,
                            if deleted_count == 1 { "" } else { "s" },
                            failures
                        )
                    };
                }
                Err(error) => {
                    clear_selection_and_inspector(state);
                    state.status = format!(
                        "Removed folder: {} (removed {} uncovered track record{}), but reload failed: {error}",
                        removed.display(),
                        deleted_count,
                        if deleted_count == 1 { "" } else { "s" }
                    );
                }
            }
        }
        Err(error) => {
            state.status = format!("Could not remove folder: {error}");
        }
    }

    Task::none()
}
