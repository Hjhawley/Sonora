//! core/tags/mod.rs
//!
//! Metadata IO boundary (tag reading, patch writing and artwork helpers).
//! - 'read_track_row(path)' returns a 'TrackRow' and a read failure flag.
//! - 'read_embedded_art(path)' prefers the front cover for display.
//! - 'write_patch(path, patch, art)' stages metadata and front-cover edits together.
//! - Release-date helpers share normalization rules with higher layers.
//!
//! Current implementation is ID3-only.
//! The rest of the app should treat this module as the metadata backend so
//! future formats can be added without changing higher layers.

mod art;
mod read;
mod util;
mod write;

pub use art::read_embedded_art;
pub use read::read_track_row;
pub(crate) use util::{extract_year_from_release_date, normalize_release_date};
pub(crate) use write::{ArtworkChange, MetadataPatch, write_patch};
