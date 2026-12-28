//! core/tags/art.rs
//!
//! Embedded album-art IO for MP3 files using the id3 crate.
//! - Prefer front cover art when reading
//! - Fall back to the first embedded picture
//! - Only write JPEG / PNG
//! - Artwork is stored in the file tags, not in SQLite

use std::path::Path;

use id3::Tag;
use id3::frame::PictureType;

#[derive(Debug, Clone)]
pub struct EmbeddedArt {
    pub data: Vec<u8>,
    pub mime: String,
}

pub fn read_embedded_art(path: &Path) -> Result<Option<EmbeddedArt>, String> {
    let tag = match Tag::read_from_path(path) {
        Ok(t) => t,
        Err(e) if matches!(&e.kind, id3::ErrorKind::NoTag) => return Ok(None),
        Err(e) => return Err(format!("Artwork read failed: {e}")),
    };

    let chosen = tag
        .pictures()
        .find(|p| p.picture_type == PictureType::CoverFront)
        .or_else(|| tag.pictures().next());

    Ok(chosen.map(|p| EmbeddedArt {
        data: p.data.clone(),
        mime: p.mime_type.clone(),
    }))
}
