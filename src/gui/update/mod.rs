//! gui/update/mod.rs
//!
//! Update logic (router).
//! Route by TrackId, never by Vec index.

use iced::Task;

use super::state::{Message, Sonora};

mod actions;
mod art;
mod columns;
mod inspector;
mod keyboard;
mod playback;
mod query;
mod roots;
mod save;
mod scan;
mod scope;
pub(crate) mod selection;
mod util;

pub(crate) fn update(state: &mut Sonora, message: Message) -> Task<Message> {
    match message {
        Message::Noop => Task::none(),

        Message::TickPlayback => playback::drain_events(state),

        // Global keyboard
        Message::KeyboardEvent(event) => keyboard::handle_event(state, event),

        // Roots
        Message::RootInputChanged(value) => roots::root_input_changed(state, value),
        Message::BrowseRootPressed => roots::browse_root_pressed(state),
        Message::RootFolderChosen(selected) => roots::root_folder_chosen(state, selected),
        Message::AddRootPressed => roots::add_root_pressed(state),
        Message::RemoveRoot(index) => roots::remove_root(state, index),

        // Scan
        Message::ScanLibrary => scan::scan_library(state),
        Message::ScanFinished(result) => scan::scan_finished(state, result),

        // Scope / library dataset
        Message::SetLibraryScope(scope_value) => scope::set_library_scope(state, scope_value),
        Message::ScopeLoaded(result) => scope::scope_loaded(state, result),

        // Track View query / sorting
        Message::TrackSearchChanged(value) => query::track_search_changed(state, value),
        Message::ClearTrackSearch => query::clear_track_search(state),
        Message::SetTrackSortField(field) => query::set_track_sort_field(state, field),

        // Track View column resize
        Message::StartTrackColumnResize(column) => {
            columns::start_track_column_resize(state, column)
        }
        Message::UpdateTrackColumnResize { cursor_x } => {
            columns::update_track_column_resize(state, cursor_x)
        }
        Message::EndTrackColumnResize => columns::end_track_column_resize(state),

        Message::TracksScrolled {
            offset_y,
            viewport_height,
        } => {
            state.tracks_scroll_offset_y = offset_y.max(0.0);
            state.tracks_viewport_height = viewport_height.max(0.0);
            Task::none()
        }

        // View + selection
        Message::SetViewMode(mode) => scope::set_view_mode(state, mode),
        Message::TrackPressed(id) => selection::track_pressed(state, id),

        // Album-view click handling
        Message::AlbumTilePressed(key) => selection::album_tile_pressed(state, key),
        Message::AlbumCoverPressed(key) => selection::album_cover_pressed(state, key),
        Message::AlbumTrackPressed(key, id) => selection::album_track_pressed(state, key, id),
        Message::BackToAlbumsGrid => selection::back_to_albums_grid(state),

        // Cover
        Message::CoverLoaded(id, handle) => selection::cover_loaded(state, id, handle),

        // Inspector artwork
        Message::ChooseInspectorArtwork => art::choose_inspector_artwork(state),
        Message::InspectorArtworkChosen(result) => art::inspector_artwork_chosen(state, result),
        Message::RemoveInspectorArtwork => art::remove_inspector_artwork(state),
        Message::ExtractInspectorArtwork => art::extract_inspector_artwork(state),
        Message::InspectorArtworkExtracted(result) => {
            art::inspector_artwork_extracted(state, result)
        }

        // Playback
        Message::PlayAlbum(key) => playback::play_album(state, key),
        Message::TogglePlayPause => playback::toggle_play_pause(state),
        Message::ToggleShuffle => playback::toggle_shuffle(state),
        Message::CycleRepeatMode => playback::cycle_repeat_mode(state),
        Message::Next => playback::next(state),
        Message::Prev => playback::prev(state),

        Message::SeekTo(ratio) => playback::seek_preview(state, ratio),
        Message::SeekCommit => playback::seek_commit(state),
        Message::SetVolume(volume) => playback::set_volume(state, volume),

        // Inspector
        Message::InspectorChanged(field, value) => {
            inspector::inspector_changed(state, field, value)
        }
        Message::CloseInspector => inspector::close_inspector(state),

        // Save
        Message::SaveInspectorToFile => save::save_inspector_to_file(state),
        Message::SaveCompleted(report) => save::save_completed(state, report),

        // Sonora-only visibility / DB record actions
        Message::HideSelected => actions::hide_selected(state),
        Message::UnhideSelected => actions::unhide_selected(state),
        Message::DeleteSelectedFromSonora => actions::delete_selected_from_sonora(state),
    }
}
