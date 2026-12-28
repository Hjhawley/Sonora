//! gui/update/playback.rs
//!
//! GUI-playback engine bridge
//! - 'now_playing' and selection are 'TrackId', not Vec indices.
//! - 'PlayTrack' accepts a 'TrackId' and looks up the current row by id.
//!
//! - GUI never touches rodio/symphonia directly.
//! - All IO / timing is driven by the engine + TickPlayback polling.
//! - Engine owns continuous playback; GUI provides queue policy.
//!
//! - Track View display order = sort + search
//! - Library playback order = sort only (search does NOT exclude tracks)
//! - Album playback order = album order

use iced::Task;
use rand::seq::SliceRandom;
use std::collections::BTreeSet;
use std::path::Path;

use super::super::query;
use super::super::state::{AlbumKey, Message, PlayOrder, PlaybackContext, RepeatMode, Sonora};
use super::art;
use crate::core::playback::{PlayerCommand, PlayerEvent, start_playback};
use crate::core::types::TrackId;

const PREV_RESTART_THRESHOLD_MS: u64 = 3_000;

fn ensure_engine(state: &mut Sonora) {
    if state.playback.is_some() && state.playback_events.is_some() {
        return;
    }

    let (controller, events) = start_playback();
    controller.send(PlayerCommand::SetVolume(state.volume));

    state.playback = Some(controller);
    state.playback_events = Some(std::cell::RefCell::new(events));
}

fn clear_playback_ui(state: &mut Sonora) {
    state.active_playback_id = None;
    state.awaiting_started = false;
    state.now_playing = None;
    state.is_playing = false;
    state.position_ms = 0;
    state.duration_ms = None;
    state.seek_preview_ratio = None;
}

fn persist_volume(volume: f32) {
    if let Ok(db_path) = crate::core::db::default_db_path() {
        if let Ok(db) = crate::core::db::Db::open(&db_path) {
            let _ = db.save_volume(volume);
        }
    }
}

fn visible_track_ids(state: &Sonora) -> Vec<TrackId> {
    query::track_ids_for_playback_queue(state)
}

fn ordered_album_track_ids(state: &Sonora, key: &AlbumKey) -> Vec<TrackId> {
    let Some(ids) = state.album_groups.get(key) else {
        return Vec::new();
    };

    let mut ids = ids.clone();

    ids.sort_by(|a, b| {
        let ta = state.track_by_id(*a);
        let tb = state.track_by_id(*b);

        match (ta, tb) {
            (Some(ta), Some(tb)) => (
                ta.disc_no.unwrap_or(0),
                ta.track_no.unwrap_or(0),
                ta.title.clone().unwrap_or_default(),
                *a,
            )
                .cmp(&(
                    tb.disc_no.unwrap_or(0),
                    tb.track_no.unwrap_or(0),
                    tb.title.clone().unwrap_or_default(),
                    *b,
                )),
            _ => a.cmp(b),
        }
    });

    ids
}

fn context_track_ids(state: &Sonora) -> Vec<TrackId> {
    match &state.playback_context {
        PlaybackContext::Library => visible_track_ids(state),
        PlaybackContext::Album(key) => {
            let ids = ordered_album_track_ids(state, key);
            if ids.is_empty() {
                visible_track_ids(state)
            } else {
                ids
            }
        }
    }
}

fn sync_shuffled_ids(state: &mut Sonora) {
    let context_ids = context_track_ids(state);
    if context_ids.is_empty() {
        state.shuffled_ids.clear();
        return;
    }

    let valid_set: BTreeSet<TrackId> = context_ids.iter().copied().collect();

    let mut seen: BTreeSet<TrackId> = BTreeSet::new();
    state
        .shuffled_ids
        .retain(|id| valid_set.contains(id) && seen.insert(*id));

    let mut queued: BTreeSet<TrackId> = state.shuffled_ids.iter().copied().collect();
    for id in context_ids {
        if queued.insert(id) {
            state.shuffled_ids.push(id);
        }
    }
}

/// Rebuild the shuffle order from scratch for the current playback context,
/// forcing 'anchor' to be first if it exists in the context.
///
/// This is intentionally aggressive: when the queue source changes, we prefer
/// a fresh, correct shuffle order over trying to preserve a stale one.
fn rebuild_shuffle_order_with_anchor(state: &mut Sonora, anchor: Option<TrackId>) {
    let mut ids = context_track_ids(state);
    if ids.is_empty() {
        state.shuffled_ids.clear();
        return;
    }

    if let Some(anchor_id) = anchor {
        if let Some(anchor_idx) = ids.iter().position(|&id| id == anchor_id) {
            ids.remove(anchor_idx);
            ids.shuffle(&mut rand::thread_rng());
            ids.insert(0, anchor_id);
            state.shuffled_ids = ids;
            return;
        }
    }

    ids.shuffle(&mut rand::thread_rng());
    state.shuffled_ids = ids;
}

fn rebuild_shuffle_order(state: &mut Sonora) {
    let anchor = state.now_playing.or(state.selected_track);
    rebuild_shuffle_order_with_anchor(state, anchor);
}

fn playback_ids(state: &mut Sonora) -> Vec<TrackId> {
    match state.play_order {
        PlayOrder::Normal => context_track_ids(state),
        PlayOrder::Shuffle => {
            sync_shuffled_ids(state);
            if state.shuffled_ids.is_empty() {
                context_track_ids(state)
            } else {
                state.shuffled_ids.clone()
            }
        }
    }
}

fn preferred_start_track_id(state: &mut Sonora) -> Option<TrackId> {
    let ids = playback_ids(state);
    if ids.is_empty() {
        return None;
    }

    if let Some(selected_id) = state.selected_track {
        if ids.contains(&selected_id) {
            return Some(selected_id);
        }
    }

    ids.first().copied()
}

/// Pick the successor in the active playback order. A repeated track gets a
/// fresh engine playback ID even when the file path stays the same.
fn queue_successor(
    ids: &[TrackId],
    anchor: Option<TrackId>,
    repeat: RepeatMode,
) -> Option<TrackId> {
    let first = ids.first().copied()?;
    let Some(index) = anchor.and_then(|id| ids.iter().position(|&item| item == id)) else {
        return Some(first);
    };

    match repeat {
        RepeatMode::One => Some(ids[index]),
        RepeatMode::All => Some(ids.get(index + 1).copied().unwrap_or(first)),
        RepeatMode::Off => ids.get(index + 1).copied(),
    }
}

fn next_track_id(state: &mut Sonora) -> Option<TrackId> {
    let ids = playback_ids(state);
    let anchor = state.now_playing.or(state.selected_track);
    queue_successor(&ids, anchor, state.repeat_mode)
}

fn prev_track_id(state: &mut Sonora) -> Option<TrackId> {
    let ids = playback_ids(state);
    if ids.is_empty() {
        return None;
    }

    let anchor_id = state
        .now_playing
        .or(state.selected_track)
        .or_else(|| ids.first().copied())?;

    if state.now_playing == Some(anchor_id) && state.position_ms > PREV_RESTART_THRESHOLD_MS {
        return Some(anchor_id);
    }

    if state.repeat_mode == RepeatMode::One {
        return Some(anchor_id);
    }

    let Some(cur_idx) = ids.iter().position(|&id| id == anchor_id) else {
        return ids.first().copied();
    };

    if cur_idx > 0 {
        Some(ids[cur_idx - 1])
    } else if state.repeat_mode == RepeatMode::All {
        ids.last().copied()
    } else {
        Some(anchor_id)
    }
}

fn event_matches_active(state: &Sonora, playback_id: u64) -> bool {
    state.active_playback_id == Some(playback_id)
}

/// Switch to library queue context.
/// If shuffle is enabled and 'anchor' is provided, rebuild the shuffle queue immediately.
fn set_context_library(state: &mut Sonora, anchor: Option<TrackId>) {
    state.playback_context = PlaybackContext::Library;

    if state.play_order == PlayOrder::Shuffle {
        rebuild_shuffle_order_with_anchor(state, anchor);
    } else {
        sync_shuffled_ids(state);
    }
}

/// Switch to album queue context.
/// If shuffle is enabled and 'anchor' is provided, rebuild the shuffle queue immediately.
fn set_context_album(state: &mut Sonora, key: AlbumKey, anchor: Option<TrackId>) {
    state.playback_context = PlaybackContext::Album(key);

    if state.play_order == PlayOrder::Shuffle {
        rebuild_shuffle_order_with_anchor(state, anchor);
    } else {
        sync_shuffled_ids(state);
    }
}

fn track_id_by_path(state: &Sonora, path: &Path) -> Option<TrackId> {
    state
        .tracks
        .iter()
        .find(|t| t.path == path)
        .and_then(|t| t.id)
}

pub(super) fn refresh_next_queue_hint(state: &mut Sonora) {
    if state.now_playing.is_none() {
        // Do not prime the engine when nothing is actively loaded.
        // Queue hints are only valid once playback has been seeded through a real play path.
        if let Some(controller) = &state.playback {
            controller.send(PlayerCommand::ClearQueue);
        }
        return;
    }

    // Repeat One and a one-track Repeat All queue both need the current file again.
    let next_path = next_track_id(state)
        .and_then(|next_id| state.track_by_id(next_id))
        .map(|row| row.path.clone());

    if let Some(controller) = &state.playback {
        controller.send(PlayerCommand::ClearQueue);

        if let Some(path) = next_path {
            controller.send(PlayerCommand::QueueFile(path));
        }
    }
}

fn maybe_load_now_playing_cover(state: &Sonora, id: TrackId) -> Task<Message> {
    let Some(row) = state.track_by_id(id) else {
        return Task::none();
    };

    if row.artwork_count == 0 || state.cover_cache.contains_key(&id) {
        return Task::none();
    }

    art::load_cover_for_track(id, row.path.clone())
}

fn play_track_internal(state: &mut Sonora, id: TrackId) -> Task<Message> {
    ensure_engine(state);

    let Some(row) = state.track_by_id(id) else {
        state.status = "Play failed: selected track not found (rescan?).".into();
        return Task::none();
    };

    let path = row.path.clone();

    #[cfg(debug_assertions)]
    eprintln!("[GUI] PlayTrack id={} path={}", id, path.display());

    let Some(controller) = &state.playback else {
        state.status = "Playback engine failed to initialize.".into();
        return Task::none();
    };

    controller.send(PlayerCommand::PlayFile(path.clone()));

    state.awaiting_started = true;
    state.now_playing = Some(id);
    state.is_playing = true;
    state.position_ms = 0;
    state.duration_ms = None;
    state.seek_preview_ratio = None;
    state.status = format!("Playing: {}", path.display());

    refresh_next_queue_hint(state);

    maybe_load_now_playing_cover(state, id)
}

fn start_from_current_context(state: &mut Sonora) -> Task<Message> {
    let Some(id) = preferred_start_track_id(state) else {
        state.status = "No playable track found.".to_string();
        return Task::none();
    };

    play_track_internal(state, id)
}

pub(crate) fn drain_events(state: &mut Sonora) -> Task<Message> {
    let Some(rx_cell) = state.playback_events.as_ref() else {
        return Task::none();
    };

    let mut drained: Vec<PlayerEvent> = Vec::new();
    {
        let rx = rx_cell.borrow();
        while let Ok(ev) = rx.try_recv() {
            drained.push(ev);
        }
    }

    // Apply events in arrival order, then let Iced run their follow-up tasks.
    // A Started event can request artwork for the next gapless track.
    let mut tasks = Vec::new();
    for ev in drained {
        tasks.push(handle_event(state, ev));
    }

    Task::batch(tasks)
}

pub(crate) fn play_track(state: &mut Sonora, id: TrackId) -> Task<Message> {
    set_context_library(state, Some(id));
    play_track_internal(state, id)
}

pub(crate) fn play_album(state: &mut Sonora, key: AlbumKey) -> Task<Message> {
    let ids = ordered_album_track_ids(state, &key);
    let Some(first_id) = ids.first().copied() else {
        state.status = "Album has no playable tracks.".to_string();
        return Task::none();
    };

    set_context_album(state, key, Some(first_id));
    play_track_internal(state, first_id)
}

pub(crate) fn play_album_from_track(
    state: &mut Sonora,
    key: AlbumKey,
    id: TrackId,
) -> Task<Message> {
    let ids = ordered_album_track_ids(state, &key);
    if !ids.contains(&id) {
        state.status = "Track is not part of that album.".to_string();
        return Task::none();
    }

    set_context_album(state, key, Some(id));
    play_track_internal(state, id)
}

pub(crate) fn toggle_play_pause(state: &mut Sonora) -> Task<Message> {
    if state.is_playing {
        return pause(state);
    }

    if state.now_playing.is_some() {
        resume(state)
    } else {
        start_from_current_context(state)
    }
}

pub(crate) fn toggle_shuffle(state: &mut Sonora) -> Task<Message> {
    let was_empty = state.now_playing.is_none();

    state.play_order = match state.play_order {
        PlayOrder::Normal => {
            rebuild_shuffle_order(state);
            state.status = "Shuffle enabled.".to_string();
            PlayOrder::Shuffle
        }
        PlayOrder::Shuffle => {
            state.status = "Shuffle disabled.".to_string();
            PlayOrder::Normal
        }
    };

    if was_empty {
        return start_from_current_context(state);
    }

    refresh_next_queue_hint(state);
    Task::none()
}

pub(crate) fn cycle_repeat_mode(state: &mut Sonora) -> Task<Message> {
    state.repeat_mode = match state.repeat_mode {
        RepeatMode::Off => RepeatMode::All,
        RepeatMode::All => RepeatMode::One,
        RepeatMode::One => RepeatMode::Off,
    };

    state.status = match state.repeat_mode {
        RepeatMode::Off => "Repeat off.".to_string(),
        RepeatMode::All => "Repeat all.".to_string(),
        RepeatMode::One => "Repeat one.".to_string(),
    };

    refresh_next_queue_hint(state);
    Task::none()
}

pub(crate) fn pause(state: &mut Sonora) -> Task<Message> {
    ensure_engine(state);

    let Some(controller) = &state.playback else {
        state.status = "Pause failed: playback engine failed to initialize.".into();
        return Task::none();
    };

    controller.send(PlayerCommand::Pause);
    state.is_playing = false;

    Task::none()
}

pub(crate) fn resume(state: &mut Sonora) -> Task<Message> {
    if state.now_playing.is_none() {
        return start_from_current_context(state);
    }

    ensure_engine(state);

    let Some(controller) = &state.playback else {
        state.status = "Resume failed: playback engine failed to initialize.".into();
        return Task::none();
    };

    controller.send(PlayerCommand::Resume);
    state.is_playing = true;

    Task::none()
}

pub(crate) fn stop(state: &mut Sonora) -> Task<Message> {
    ensure_engine(state);

    if let Some(controller) = &state.playback {
        controller.send(PlayerCommand::ClearQueue);
        controller.send(PlayerCommand::Stop);
    }

    clear_playback_ui(state);
    Task::none()
}

pub(crate) fn next(state: &mut Sonora) -> Task<Message> {
    if state.tracks.is_empty() {
        return Task::none();
    }

    if state.now_playing.is_none() {
        return start_from_current_context(state);
    }

    let Some(next_id) = next_track_id(state) else {
        state.status = "End of queue.".to_string();
        return stop(state);
    };

    play_track_internal(state, next_id)
}

pub(crate) fn prev(state: &mut Sonora) -> Task<Message> {
    if state.tracks.is_empty() {
        return Task::none();
    }

    if state.now_playing.is_none() {
        return start_from_current_context(state);
    }

    let Some(prev_id) = prev_track_id(state) else {
        state.status = "No playable track found.".to_string();
        return Task::none();
    };

    play_track_internal(state, prev_id)
}

pub(crate) fn seek_preview(state: &mut Sonora, ratio: f32) -> Task<Message> {
    let Some(dur_ms) = state.duration_ms else {
        return Task::none();
    };

    let ratio = ratio.clamp(0.0, 1.0);
    state.seek_preview_ratio = Some(ratio);

    let target_ms = ((ratio as f64) * (dur_ms as f64)).round() as u64;
    state.position_ms = target_ms.min(dur_ms);

    #[cfg(debug_assertions)]
    eprintln!(
        "[GUI] SeekPreview ratio={} dur_ms={} => preview_ms={}",
        ratio, dur_ms, state.position_ms
    );

    Task::none()
}

/// Seek slider released: commit the last preview to the engine.
pub(crate) fn seek_commit(state: &mut Sonora) -> Task<Message> {
    let Some(dur_ms) = state.duration_ms else {
        state.seek_preview_ratio = None;
        return Task::none();
    };

    let Some(ratio) = state.seek_preview_ratio.take() else {
        return Task::none();
    };

    ensure_engine(state);

    let Some(controller) = &state.playback else {
        return Task::none();
    };

    let mut target_ms = ((ratio as f64) * (dur_ms as f64)).round() as u64;

    if target_ms >= dur_ms {
        target_ms = dur_ms.saturating_sub(1);
    }

    #[cfg(debug_assertions)]
    eprintln!(
        "[GUI] SeekCommit ratio={} dur_ms={} => target_ms={}",
        ratio, dur_ms, target_ms
    );

    state.awaiting_started = true;
    controller.send(PlayerCommand::ClearQueue);
    controller.send(PlayerCommand::Seek(target_ms));
    state.position_ms = target_ms;

    refresh_next_queue_hint(state);

    Task::none()
}

pub(crate) fn set_volume(state: &mut Sonora, volume: f32) -> Task<Message> {
    let volume = volume.clamp(0.0, 1.0);
    state.volume = volume;

    if let Some(controller) = &state.playback {
        controller.send(PlayerCommand::SetVolume(volume));
    }

    persist_volume(volume);

    Task::none()
}

pub(crate) fn handle_event(state: &mut Sonora, event: PlayerEvent) -> Task<Message> {
    #[cfg(debug_assertions)]
    match &event {
        PlayerEvent::Started {
            playback_id,
            path,
            duration_ms,
            start_ms,
        } => {
            eprintln!(
                "[GUI] Event Started playback_id={} path={} duration_ms={:?} start_ms={}",
                playback_id,
                path.display(),
                duration_ms,
                start_ms
            );
        }
        PlayerEvent::Paused { playback_id } => {
            eprintln!("[GUI] Event Paused playback_id={}", playback_id);
        }
        PlayerEvent::Resumed { playback_id } => {
            eprintln!("[GUI] Event Resumed playback_id={}", playback_id);
        }
        PlayerEvent::Stopped { playback_id } => {
            eprintln!("[GUI] Event Stopped playback_id={}", playback_id);
        }
        PlayerEvent::TrackEnded { playback_id } => {
            eprintln!("[GUI] Event TrackEnded playback_id={}", playback_id);
        }
        PlayerEvent::Error(e) => eprintln!("[GUI] Event Error {}", e),
        PlayerEvent::Position { .. } => {}
    }

    match event {
        PlayerEvent::Started {
            playback_id,
            path,
            duration_ms,
            start_ms,
        } => {
            state.active_playback_id = Some(playback_id);
            state.awaiting_started = false;
            state.is_playing = true;
            state.duration_ms = duration_ms;
            state.position_ms = start_ms;
            state.seek_preview_ratio = None;

            let mut task = Task::none();

            if let Some(id) = track_id_by_path(state, &path) {
                state.now_playing = Some(id);
                task = maybe_load_now_playing_cover(state, id);
            }

            state.status = format!("Now playing: {}", path.display());
            refresh_next_queue_hint(state);
            return task;
        }

        PlayerEvent::Paused { playback_id } => {
            if state.awaiting_started || !event_matches_active(state, playback_id) {
                return Task::none();
            }
            state.is_playing = false;
        }

        PlayerEvent::Resumed { playback_id } => {
            if state.awaiting_started || !event_matches_active(state, playback_id) {
                return Task::none();
            }
            state.is_playing = true;
        }

        PlayerEvent::Stopped { playback_id } => {
            if state.awaiting_started || !event_matches_active(state, playback_id) {
                return Task::none();
            }

            clear_playback_ui(state);
        }

        PlayerEvent::Position {
            playback_id,
            position_ms,
        } => {
            if state.awaiting_started || !event_matches_active(state, playback_id) {
                return Task::none();
            }

            if state.seek_preview_ratio.is_none() {
                if state.position_ms == position_ms {
                    return Task::none();
                }

                state.position_ms = position_ms;
            }
        }

        PlayerEvent::TrackEnded { playback_id } => {
            if state.awaiting_started || !event_matches_active(state, playback_id) {
                return Task::none();
            }

            clear_playback_ui(state);
            state.status = "Reached end of queue.".to_string();
        }

        PlayerEvent::Error(err) => {
            state.awaiting_started = false;
            state.status = format!("Playback error: {err}");
        }
    }

    Task::none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_one_queues_the_current_track() {
        let ids = [TrackId(1), TrackId(2)];
        assert_eq!(
            queue_successor(&ids, Some(ids[0]), RepeatMode::One),
            Some(ids[0])
        );
    }

    #[test]
    fn repeat_all_wraps_single_and_multi_track_queues() {
        let ids = [TrackId(2), TrackId(1)];
        assert_eq!(
            queue_successor(&ids[..1], Some(ids[0]), RepeatMode::All),
            Some(ids[0])
        );
        assert_eq!(
            queue_successor(&ids, Some(ids[1]), RepeatMode::All),
            Some(ids[0])
        );
    }

    #[test]
    fn repeat_off_advances_then_stops() {
        let ids = [TrackId(7), TrackId(3)];
        assert_eq!(
            queue_successor(&ids, Some(ids[0]), RepeatMode::Off),
            Some(ids[1])
        );
        assert_eq!(queue_successor(&ids, Some(ids[1]), RepeatMode::Off), None);
    }

    #[test]
    fn empty_queue_stops_and_missing_anchor_uses_first_track() {
        for mode in [RepeatMode::Off, RepeatMode::All, RepeatMode::One] {
            assert_eq!(queue_successor(&[], None, mode), None);
            assert_eq!(
                queue_successor(&[TrackId(7)], Some(TrackId(8)), mode),
                Some(TrackId(7))
            );
        }
    }
}
