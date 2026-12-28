//! core/tags/write.rs
//!
//! Writes Sonora-managed metadata and artwork into an MP3 ID3 tag.
//!
//! - Apply only the fields requested by the inspector.
//! - Copy untouched ID3v2.3 and ID3v2.4 frames verbatim.
//! - Replace or remove only a uniquely identified front cover.
//! - Reject unsupported layouts before replacing the original file.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use id3::frame::{Comment, Content, Lyrics, Picture, PictureType, Popularimeter};
use id3::{Frame, Tag, TagLike, Version};

/// None leaves a field alone. Some(None) clears it. Some(Some(value)) sets it.
/// Counters stay textual so leading zeroes survive batch edits.
#[derive(Debug, Default, Clone)]
pub(crate) struct MetadataPatch {
    pub title: Option<Option<String>>,
    pub artist: Option<Option<String>>,
    pub album: Option<Option<String>>,
    pub album_artist: Option<Option<String>>,
    pub composer: Option<Option<String>>,

    pub track_no: Option<Option<String>>,
    pub track_total: Option<Option<String>>,
    pub disc_no: Option<Option<String>>,
    pub disc_total: Option<Option<String>>,

    pub release_date: Option<Option<String>>,
    pub genre: Option<Option<String>>,

    pub grouping: Option<Option<String>>,
    pub content_group: Option<Option<String>>,
    pub comment: Option<Option<String>>,
    pub lyrics: Option<Option<String>>,
    pub lyricist: Option<Option<String>>,

    pub conductor: Option<Option<String>>,
    pub remixer: Option<Option<String>>,
    pub publisher: Option<Option<String>>,
    pub subtitle: Option<Option<String>>,
    pub bpm: Option<Option<u32>>,

    /// None preserves the raw POPM frame. Some(0) clears only the rating.
    pub rating: Option<u8>,
    pub key: Option<Option<String>>,
    pub mood: Option<Option<String>>,
    pub language: Option<Option<String>>,
    pub isrc: Option<Option<String>>,
    pub encoder_settings: Option<Option<String>>,
    pub encoded_by: Option<Option<String>>,
    pub copyright: Option<Option<String>>,
}

/// Artwork edits target the front cover. A fallback preview is never a removal target.
pub(crate) enum ArtworkChange<'a> {
    Unchanged,
    Remove,
    Replace { bytes: &'a [u8], mime: &'a str },
}

fn message(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Only treat NoTag as an empty tag when the file starts with an MPEG Layer III header.
pub(super) fn starts_with_audio(path: &Path) -> bool {
    let mut h = [0; 4];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut h))
        .is_ok()
        && h[0] == 0xff
        && h[1] & 0xe6 == 0xe2
        && h[1] & 0x18 != 0x08
        && h[2] & 0xf0 != 0xf0
        && h[2] & 0x0c != 0x0c
}

/// Decode the four seven-bit bytes used for tag sizes and ID3v2.4 frame sizes.
fn synchsafe(bytes: &[u8]) -> Result<usize, String> {
    if bytes.len() != 4 || bytes.iter().any(|b| *b > 127) {
        return Err("Invalid ID3 size".into());
    }
    Ok(bytes.iter().fold(0usize, |n, b| (n << 7) | usize::from(*b)))
}

/// Wrap raw frames in a tag header without re-encoding their contents.
fn wrap(version: Version, body: &[u8]) -> Result<Vec<u8>, String> {
    let n = body.len();
    if n > 0x0fff_ffff {
        return Err("ID3 tag too large".into());
    }
    let mut out = b"ID3".to_vec();
    out.extend_from_slice(&[version.minor(), 0, 0]);
    for shift in [21, 14, 7, 0] {
        out.push(((n >> shift) & 127) as u8);
    }
    out.extend_from_slice(body);
    Ok(out)
}

/// Validate boundaries independently of the decoder, which can stop at padding.
fn split_frames(mut body: &[u8], version: Version) -> Result<Vec<Vec<u8>>, String> {
    let mut frames = Vec::new();
    while !body.is_empty() {
        if body[0] == 0 && body.iter().all(|b| *b == 0) {
            break;
        }
        if body.len() < 10
            || !body[..4]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return Err("Invalid ID3 frame header or padding".into());
        }
        let size = if version == Version::Id3v24 {
            synchsafe(&body[4..8])?
        } else {
            u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize
        };
        if size == 0 || size > body.len() - 10 {
            return Err("Invalid or truncated ID3 frame".into());
        }
        frames.push(body[..10 + size].to_vec());
        body = &body[10 + size..];
    }
    Ok(frames)
}

/// Keep the original decoded values alongside the raw frames being edited.
struct Editor {
    version: Version,
    frames: Vec<Vec<u8>>,
    tag: Tag,
}

impl Editor {
    fn parse(original: &[u8]) -> Result<Self, String> {
        if original.is_empty() {
            return Ok(Self {
                version: Version::Id3v24,
                frames: Vec::new(),
                tag: Tag::new(),
            });
        }
        if original.len() < 10 || &original[..3] != b"ID3" || original[4] != 0 || original[5] != 0 {
            return Err("Unsupported ID3 header, flags or extended layout".into());
        }
        let version = match original[3] {
            3 => Version::Id3v23,
            4 => Version::Id3v24,
            _ => return Err("Editing requires ID3v2.3 or ID3v2.4".into()),
        };
        if synchsafe(&original[6..10])? != original.len() - 10 {
            return Err("Truncated ID3 tag".into());
        }
        let frames = split_frames(&original[10..], version)?;
        let tag = Tag::read_from2(Cursor::new(original)).map_err(message)?;
        Ok(Self {
            version,
            frames,
            tag,
        })
    }

    /// Use the crate to encode just one replacement in the original version.
    fn encode(&self, frame: Frame) -> Result<Vec<u8>, String> {
        let mut tag = Tag::new();
        tag.add_frame(frame);
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, self.version).map_err(message)?;
        let mut frames = split_frames(&bytes[10..], self.version)?;
        if frames.len() != 1 {
            return Err("Could not encode replacement frame".into());
        }
        Ok(frames.remove(0))
    }

    fn replace(&mut self, id: &str, new: Option<Frame>, first_only: bool) -> Result<(), String> {
        let indices: Vec<_> = self
            .frames
            .iter()
            .enumerate()
            .filter(|(_, f)| &f[..4] == id.as_bytes())
            .map(|(i, _)| i)
            .collect();
        if indices.len() > 1 && !first_only {
            return Err(format!("Multiple {id} frames. Edit is ambiguous."));
        }
        if first_only && indices.len() != self.tag.frames().filter(|f| f.id() == id).count() {
            return Err(format!("Ambiguous {id} variants"));
        }
        let encoded = new.map(|f| self.encode(f)).transpose()?;
        if let Some(&index) = indices.first() {
            if self.frames[index][8..10] != [0, 0] {
                return Err(format!("Refusing to change flagged {id} frame"));
            }
            if let Some(bytes) = encoded {
                self.frames[index] = bytes;
            } else {
                self.frames.remove(index);
            }
        } else if let Some(bytes) = encoded {
            self.frames.push(bytes);
        }
        Ok(())
    }

    fn text(&mut self, id: &str, value: Option<&str>) -> Result<(), String> {
        self.replace(id, value.map(|s| Frame::text(id, s)), false)
    }

    /// Edit one or both parts of a track or disc counter without losing leading zeroes.
    fn counter(
        &mut self,
        id: &str,
        number: &Option<Option<String>>,
        total: &Option<Option<String>>,
    ) -> Result<(), String> {
        if number.is_none() && total.is_none() {
            return Ok(());
        }
        let old = match self.tag.get(id).map(|f| f.content()) {
            Some(Content::Text(s)) => s.as_str(),
            None => "",
            _ => return Err(format!("Unreadable {id} counter")),
        };
        let (n, t) = old.split_once('/').unwrap_or((old, ""));
        let n = number
            .as_ref()
            .map(|v| v.as_deref().unwrap_or(""))
            .unwrap_or(n);
        let t = total
            .as_ref()
            .map(|v| v.as_deref().unwrap_or(""))
            .unwrap_or(t);
        if n.is_empty() && !t.is_empty() {
            return Err(format!(
                "{id} needs a number. Set it or clear the total too."
            ));
        }
        // Preserve the original counter formatting and append the total when present.
        let mut value = n.to_owned();

        if !t.is_empty() {
            value.push('/');
            value.push_str(t);
        }
        self.text(id, (!value.is_empty()).then_some(value.as_str()))
    }

    /// Change only the POPM rating byte. The owner and variable-width play
    /// counter must survive, including leading zeroes and absent counters.
    fn apply_rating(&mut self, rating: u8) -> Result<(), String> {
        let mut frames = self.frames.iter_mut().filter(|raw| &raw[..4] == b"POPM");
        if let Some(raw) = frames.next() {
            if frames.next().is_some() {
                return Err(
                    "Multiple POPM frames. Sonora cannot safely choose a rating owner.".into(),
                );
            }
            if raw[8..10] != [0, 0] {
                return Err("Refusing to change a flagged POPM frame".into());
            }

            // A null-terminated Latin-1 owner precedes the single rating byte.
            let end = raw[10..]
                .iter()
                .position(|&byte| byte == 0)
                .ok_or_else(|| "Missing POPM owner terminator".to_string())?;
            let slot = raw
                .get_mut(11 + end)
                .ok_or_else(|| "Missing POPM rating byte".to_string())?;
            *slot = rating;
            return Ok(());
        }

        // Clearing an unrated track must not create a new frame.
        if rating == 0 {
            return Ok(());
        }

        // Sonora reads the POPM counter before PCNT. Carry over an existing
        // standalone count when introducing POPM so Plays stays consistent.
        let mut counts = self.frames.iter().filter(|raw| &raw[..4] == b"PCNT");
        let counter = if let Some(raw) = counts.next() {
            if counts.next().is_some() || raw[8..10] != [0, 0] || raw.len() > 18 {
                return Err("Cannot safely copy the existing PCNT play count".into());
            }
            raw[10..]
                .iter()
                .fold(0u64, |n, byte| (n << 8) | u64::from(*byte))
        } else {
            0
        };

        let popm = Popularimeter {
            user: "Sonora".to_owned(),
            rating,
            counter,
        };
        let frame = self.encode(Frame::with_content("POPM", Content::Popularimeter(popm)))?;
        self.frames.push(frame);
        Ok(())
    }

    fn apply(&mut self, p: &MetadataPatch, art: ArtworkChange<'_>) -> Result<(), String> {
        for (id, change) in [
            ("TIT2", &p.title),
            ("TPE1", &p.artist),
            ("TALB", &p.album),
            ("TPE2", &p.album_artist),
            ("TCOM", &p.composer),
            ("TCON", &p.genre),
            ("GRP1", &p.grouping),
            ("TIT1", &p.content_group),
            ("TEXT", &p.lyricist),
            ("TPE3", &p.conductor),
            ("TPE4", &p.remixer),
            ("TPUB", &p.publisher),
            ("TIT3", &p.subtitle),
            ("TKEY", &p.key),
            ("TMOO", &p.mood),
            ("TLAN", &p.language),
            ("TSRC", &p.isrc),
            ("TSSE", &p.encoder_settings),
            ("TENC", &p.encoded_by),
            ("TCOP", &p.copyright),
        ] {
            if let Some(value) = change {
                self.text(id, value.as_deref())?;
            }
        }
        self.counter("TRCK", &p.track_no, &p.track_total)?;
        self.counter("TPOS", &p.disc_no, &p.disc_total)?;
        if let Some(rating) = p.rating {
            self.apply_rating(rating)?;
        }
        if let Some(bpm) = p.bpm {
            self.text("TBPM", bpm.map(|n| n.to_string()).as_deref())?;
        }
        if let Some(date) = &p.release_date {
            self.text("TYER", None)?;
            self.text("TDRC", None)?;
            if let Some(value) = date {
                let legacy_year = self.version == Version::Id3v23 && value.len() == 4;
                self.text(if legacy_year { "TYER" } else { "TDRC" }, Some(value))?;
            }
        }
        // Match the first variant displayed by the reader, keeping its identity.
        if let Some(value) = &p.comment {
            let old = self.tag.comments().next();
            if self.tag.comments().count()
                != self.frames.iter().filter(|f| &f[..4] == b"COMM").count()
            {
                return Err("Cannot identify the displayed comment".into());
            }
            let frame = value.as_ref().map(|text| {
                Frame::from(Comment {
                    lang: old.map_or_else(|| "eng".into(), |c| c.lang.clone()),
                    description: old.map_or_else(String::new, |c| c.description.clone()),
                    text: text.clone(),
                })
            });
            self.replace("COMM", frame, true)?;
        }
        if let Some(value) = &p.lyrics {
            let old = self.tag.lyrics().next();
            if self.tag.lyrics().count()
                != self.frames.iter().filter(|f| &f[..4] == b"USLT").count()
            {
                return Err("Cannot identify the displayed lyrics".into());
            }
            let frame = value.as_ref().map(|text| {
                Frame::from(Lyrics {
                    lang: old.map_or_else(|| "eng".into(), |c| c.lang.clone()),
                    description: old.map_or_else(String::new, |c| c.description.clone()),
                    text: text.clone(),
                })
            });
            self.replace("USLT", frame, true)?;
        }
        self.apply_artwork(art)
    }

    /// Decode each APIC separately so duplicate pictures cannot disappear during
    /// tag decoding. The raw index identifies the exact frame to replace.
    fn front_cover(&self) -> Result<Option<(usize, String)>, String> {
        let mut front = None;

        for (index, raw) in self.frames.iter().enumerate() {
            if &raw[..4] != b"APIC" {
                continue;
            }

            let single = wrap(self.version, raw)?;
            let decoded = Tag::read_from2(Cursor::new(single)).map_err(message)?;
            let picture = decoded
                .pictures()
                .next()
                .ok_or_else(|| "Cannot identify embedded picture type".to_string())?;

            if picture.picture_type != PictureType::CoverFront {
                continue;
            }
            if raw[8..10] != [0, 0] {
                return Err("Refusing to change a flagged front cover".into());
            }
            if front.is_some() {
                return Err("Multiple front covers found. No changes saved to this file.".into());
            }
            front = Some((index, picture.description.clone()));
        }
        Ok(front)
    }

    /// Preserve back covers, booklets and other picture types byte for byte.
    /// A file without a front cover needs no change when removing artwork.
    fn apply_artwork(&mut self, art: ArtworkChange<'_>) -> Result<(), String> {
        let (bytes, mime) = match art {
            ArtworkChange::Unchanged => return Ok(()),
            ArtworkChange::Remove => {
                if let Some((index, _)) = self.front_cover()? {
                    self.frames.remove(index);
                }
                return Ok(());
            }
            ArtworkChange::Replace { bytes, mime } => (bytes, mime),
        };

        let mime = match mime.trim().to_ascii_lowercase().as_str() {
            "image/jpeg" | "image/jpg" => "image/jpeg",
            "image/png" => "image/png",
            _ => return Err("Choose a JPEG or PNG cover".into()),
        };
        if bytes.is_empty() {
            return Err("The selected cover is empty".into());
        }

        let (index, description) = match self.front_cover()? {
            Some((index, description)) => (Some(index), description),
            None => (None, String::new()),
        };
        let picture = Picture {
            mime_type: mime.to_owned(),
            picture_type: PictureType::CoverFront,
            description,
            data: bytes.to_vec(),
        };
        let frame = self.encode(Frame::with_content("APIC", Content::Picture(picture)))?;

        // Keep a replacement in its original position. New covers go before
        // other pictures for players that display the first embedded image.
        match index {
            Some(i) => self.frames[i] = frame,
            None => {
                let i = self
                    .frames
                    .iter()
                    .position(|f| &f[..4] == b"APIC")
                    .unwrap_or(self.frames.len());
                self.frames.insert(i, frame);
            }
        }
        Ok(())
    }
}

fn revised_tag(
    original: &[u8],
    patch: &MetadataPatch,
    art: ArtworkChange<'_>,
) -> Result<Vec<u8>, String> {
    let mut editor = Editor::parse(original)?;
    editor.apply(patch, art)?;
    let mut body = editor.frames.concat();
    if body.is_empty() && original.is_empty() {
        return Ok(Vec::new());
    }
    // Keep the original padding capacity where possible.
    body.resize(body.len().max(original.len().saturating_sub(10)), 0);
    let output = wrap(editor.version, &body)?;
    Tag::read_from2(Cursor::new(&output)).map_err(message)?;
    Ok(output)
}

/// Clean up an incomplete sibling file, including on early returns.
struct StagedFile(PathBuf);

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Stage a complete replacement beside the source and check for intervening changes.
pub(crate) fn write_patch(
    path: &Path,
    patch: &MetadataPatch,
    art: ArtworkChange<'_>,
) -> Result<(), String> {
    // Follow a symlink to its target instead of overwriting the link itself.
    let path = fs::canonicalize(path).map_err(message)?;
    let mut input = File::open(&path).map_err(message)?;
    let before = input.metadata().map_err(message)?;
    if !before.is_file() || before.permissions().readonly() {
        return Err("Expected a writable music file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.nlink() > 1 {
            return Err("Refusing to split hard-linked files".into());
        }
    }

    let mut header = [0u8; 10];
    input.read_exact(&mut header).map_err(message)?;
    let original = if &header[..3] == b"ID3" {
        let size = synchsafe(&header[6..])?;
        if 10 + size as u64 >= before.len() {
            return Err("Truncated ID3 tag or missing audio".into());
        }
        let mut bytes = header.to_vec();
        bytes.resize(size + 10, 0);
        input.read_exact(&mut bytes[10..]).map_err(message)?;
        bytes
    } else {
        match Tag::read_from_path(&path) {
            Err(e)
                if matches!(&e.kind, id3::ErrorKind::NoTag)
                    && e.partial_tag.is_none()
                    && starts_with_audio(&path) => {}
            Err(e) => return Err(format!("Cannot confirm an untagged MP3: {e}")),
            Ok(_) => return Err("Unsupported tag location".into()),
        }
        super::super::probe::probe_audio_properties(&path).map_err(message)?;
        input.seek(SeekFrom::Start(0)).map_err(message)?;
        Vec::new()
    };

    let output = revised_tag(&original, patch, art)?;
    if original == output {
        return Ok(());
    }

    // Never truncate the original. Write the new tag and stream the remaining
    // bytes (including trailing ID3v1 data) into a file on the same volume.
    let temp_path = path.with_file_name(format!(".sonora-{:016x}.tmp", rand::random::<u64>()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let temp = options.open(&temp_path).map_err(message)?;
    let staged = StagedFile(temp_path);
    let mut temp = temp;
    temp.write_all(&output).map_err(message)?;
    let copied = io::copy(&mut input, &mut temp).map_err(message)?;
    if copied + original.len() as u64 != before.len() {
        return Err("Source size changed while saving".into());
    }
    temp.set_permissions(before.permissions())
        .map_err(message)?;
    temp.sync_all().map_err(message)?;
    drop(temp);
    drop(input);

    let now = fs::metadata(&path).map_err(message)?;
    if before.len() != now.len()
        || before.modified().map_err(message)? != now.modified().map_err(message)?
    {
        return Err("File changed during save. Scan again before retrying.".into());
    }
    fs::rename(&staged.0, &path).map_err(message)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(version: Version) -> Vec<u8> {
        let mut tag = Tag::new();
        tag.set_text("TIT2", "Original");
        tag.set_text("TRCK", "001/09");
        tag.set_text("TPOS", "02/03");
        tag.set_text("TBPM", "0120");
        tag.set_text("GRP1", "Grouping");
        tag.set_text("TIT1", "Content group");
        tag.set_text("TDRC", "2001-12-11T10:30");
        for lang in ["fra", "eng"] {
            tag.add_frame(Comment {
                lang: lang.into(),
                description: lang.into(),
                text: format!("comment {lang}"),
            });
            tag.add_frame(Lyrics {
                lang: lang.into(),
                description: lang.into(),
                text: format!("lyrics {lang}"),
            });
        }
        let mut bytes = Vec::new();
        tag.write_to(&mut bytes, version).unwrap();
        bytes
    }

    #[test]
    fn only_the_edited_frame_changes() {
        for version in [Version::Id3v23, Version::Id3v24] {
            let bytes = fixture(version);
            let patch = MetadataPatch {
                title: Some(Some("New".into())),
                ..Default::default()
            };
            let after = revised_tag(&bytes, &patch, ArtworkChange::Unchanged).unwrap();
            let old = Editor::parse(&bytes).unwrap();
            let new = Editor::parse(&after).unwrap();
            assert_eq!(new.version, version);
            assert_eq!(new.tag.title(), Some("New"));
            assert_eq!(old.frames.len(), new.frames.len());
            for (a, b) in old.frames.iter().zip(&new.frames) {
                if &a[..4] != b"TIT2" {
                    assert_eq!(a, b);
                }
            }
        }
    }

    #[test]
    fn preserves_other_variants_and_counter_digits() {
        let patch = MetadataPatch {
            comment: Some(Some("revised".into())),
            lyrics: Some(None),
            track_total: Some(Some("012".into())),
            ..Default::default()
        };
        let bytes =
            revised_tag(&fixture(Version::Id3v24), &patch, ArtworkChange::Unchanged).unwrap();
        let tag = Editor::parse(&bytes).unwrap().tag;
        let comments: Vec<_> = tag.comments().collect();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[0].lang, "fra");
        assert_eq!(comments[0].description, "fra");
        assert_eq!(comments[0].text, "revised");
        assert_eq!(comments[1].text, "comment eng");
        assert_eq!(tag.lyrics().count(), 1);
        assert_eq!(tag.lyrics().next().unwrap().text, "lyrics eng");
        assert_eq!(tag.get("TRCK").unwrap().content().text(), Some("001/012"));
    }

    #[test]
    fn distinguishes_clear_from_unchanged() {
        let original = fixture(Version::Id3v24);
        let mut patch = MetadataPatch::default();
        assert_eq!(
            revised_tag(&original, &patch, ArtworkChange::Unchanged).unwrap(),
            original
        );
        patch.title = Some(None);
        let bytes = revised_tag(&original, &patch, ArtworkChange::Unchanged).unwrap();
        assert!(Editor::parse(&bytes).unwrap().tag.title().is_none());
    }

    #[test]
    fn rejects_truncated_tags_and_unsupported_headers() {
        let mut bytes = fixture(Version::Id3v24);
        let patch = MetadataPatch::default();
        assert!(revised_tag(&bytes[..bytes.len() - 1], &patch, ArtworkChange::Unchanged).is_err());
        bytes[5] = 0x40;
        assert!(revised_tag(&bytes, &patch, ArtworkChange::Remove).is_err());
    }

    #[test]
    fn creates_a_new_tag_from_an_empty_input() {
        let patch = MetadataPatch {
            artist: Some(Some("Artist".into())),
            ..Default::default()
        };
        let bytes = revised_tag(&[], &patch, ArtworkChange::Unchanged).unwrap();
        assert_eq!(Editor::parse(&bytes).unwrap().tag.artist(), Some("Artist"));
    }

    #[test]
    fn rejects_clearing_a_number_that_would_lose_the_total() {
        let patch = MetadataPatch {
            track_no: Some(None),
            ..Default::default()
        };
        assert!(revised_tag(&fixture(Version::Id3v23), &patch, ArtworkChange::Unchanged).is_err());
    }

    #[test]
    fn disk_save_keeps_trailing_bytes_and_failed_edit_keeps_original() {
        let path = std::env::temp_dir().join(format!("sonora-test-{}.mp3", rand::random::<u64>()));
        let mut file = File::create_new(&path).unwrap();
        let _cleanup = StagedFile(path.clone());
        let mut original = fixture(Version::Id3v24);
        let payload = [0xff, 0xfb, 0x90, 0x64, 0, 1, 2, 3, 4, 5];
        original.extend_from_slice(&payload);
        file.write_all(&original).unwrap();
        drop(file);
        let patch = MetadataPatch {
            title: Some(Some("New title".into())),
            ..Default::default()
        };
        write_patch(&path, &patch, ArtworkChange::Unchanged).unwrap();
        let saved = fs::read(&path).unwrap();
        let offset = 10 + synchsafe(&saved[6..10]).unwrap();
        assert_eq!(&saved[offset..], &payload[..]);
        assert_eq!(
            Tag::read_from_path(&path).unwrap().title(),
            Some("New title")
        );

        original[6] = 0xff;
        fs::write(&path, &original).unwrap();
        assert!(write_patch(&path, &patch, ArtworkChange::Remove).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    /// Build individual APIC frames so the fixture can include duplicate types.
    fn picture_frame(version: Version, kind: PictureType, label: &str) -> Vec<u8> {
        let picture = Picture {
            mime_type: "image/png".into(),
            picture_type: kind,
            description: label.into(),
            data: vec![1, 2, 3],
        };
        let mut editor = Editor::parse(&[]).unwrap();
        editor.version = version;
        editor
            .encode(Frame::with_content("APIC", Content::Picture(picture)))
            .unwrap()
    }

    fn replacement() -> ArtworkChange<'static> {
        ArtworkChange::Replace {
            bytes: &[4, 5, 6],
            mime: "image/jpeg",
        }
    }

    #[test]
    fn replaces_only_the_front_cover_and_keeps_its_description() {
        for version in [Version::Id3v23, Version::Id3v24] {
            let back = picture_frame(version, PictureType::CoverBack, "Back");
            let front = picture_frame(version, PictureType::CoverFront, "Original");
            let other = picture_frame(version, PictureType::Other, "Insert");
            let source = wrap(version, &[back.clone(), front, other.clone()].concat()).unwrap();
            let output = revised_tag(&source, &MetadataPatch::default(), replacement()).unwrap();
            let edited = Editor::parse(&output).unwrap();
            assert_eq!(edited.frames.len(), 3);
            assert_eq!(edited.frames[0], back);
            assert_eq!(edited.frames[2], other);
            let cover = edited
                .tag
                .pictures()
                .find(|p| p.picture_type == PictureType::CoverFront)
                .unwrap();
            assert_eq!(cover.description, "Original");
            assert_eq!(cover.mime_type, "image/jpeg");
            assert_eq!(cover.data, vec![4, 5, 6]);
        }
    }

    #[test]
    fn removing_the_front_cover_keeps_the_back_cover() {
        let v = Version::Id3v24;
        let back = picture_frame(v, PictureType::CoverBack, "Back");
        let front = picture_frame(v, PictureType::CoverFront, "Front");
        let source = wrap(v, &[front, back.clone()].concat()).unwrap();
        let output =
            revised_tag(&source, &MetadataPatch::default(), ArtworkChange::Remove).unwrap();
        assert_eq!(Editor::parse(&output).unwrap().frames, vec![back]);
    }

    #[test]
    fn fallback_picture_survives_removal_and_addition() {
        let v = Version::Id3v23;
        let back = picture_frame(v, PictureType::CoverBack, "Back");
        let source = wrap(v, &back).unwrap();
        let patch = MetadataPatch::default();
        assert_eq!(
            revised_tag(&source, &patch, ArtworkChange::Remove).unwrap(),
            source
        );
        let output = revised_tag(&source, &patch, replacement()).unwrap();
        let edited = Editor::parse(&output).unwrap();
        assert_eq!(edited.front_cover().unwrap().unwrap().0, 0);
        assert_eq!(edited.frames[1], back);
    }

    #[test]
    fn ambiguous_covers_block_artwork_edits_but_allow_text_edits() {
        let v = Version::Id3v24;
        let a = picture_frame(v, PictureType::CoverFront, "A");
        let b = picture_frame(v, PictureType::CoverFront, "B");
        let source = wrap(v, &[a.clone(), b.clone()].concat()).unwrap();
        let patch = MetadataPatch {
            title: Some(Some("Title".into())),
            ..Default::default()
        };
        assert!(revised_tag(&source, &patch, ArtworkChange::Remove).is_err());
        assert!(revised_tag(&source, &patch, replacement()).is_err());
        let output = revised_tag(&source, &patch, ArtworkChange::Unchanged).unwrap();
        let edited = Editor::parse(&output).unwrap();
        assert_eq!(edited.frames[0], a);
        assert_eq!(edited.frames[1], b);
    }

    fn rate(source: &[u8], rating: u8) -> Result<Vec<u8>, String> {
        let patch = MetadataPatch {
            rating: Some(rating),
            ..Default::default()
        };
        revised_tag(source, &patch, ArtworkChange::Unchanged)
    }

    #[test]
    fn writes_ratings_in_both_supported_versions() {
        for version in [Version::Id3v23, Version::Id3v24] {
            for value in [1, 64, 128, 196, 255] {
                let bytes = rate(&fixture(version), value).unwrap();
                let edited = Editor::parse(&bytes).unwrap();
                assert_eq!(edited.version, version);
                let Content::Popularimeter(popm) = edited.tag.get("POPM").unwrap().content() else {
                    panic!("Expected a POPM frame");
                };
                assert_eq!(popm.user, "Sonora");
                assert_eq!(popm.rating, value);
            }
        }
    }

    #[test]
    fn changing_and_clearing_rating_preserves_owner_and_count_bytes() {
        let raw = b"POPM\x00\x00\x00\x0b\x00\x00owner\x00\x40\x00\x00\x01\x23";
        let source = wrap(Version::Id3v24, raw).unwrap();
        for rating in [196, 0] {
            let mut expected = source.clone();
            expected[26] = rating;
            assert_eq!(rate(&source, rating).unwrap(), expected);
        }
    }

    #[test]
    fn clearing_an_absent_rating_leaves_tag_unchanged() {
        let source = fixture(Version::Id3v23);
        assert_eq!(rate(&source, 0).unwrap(), source);
        assert!(rate(&[], 0).unwrap().is_empty());
    }

    #[test]
    fn first_rating_preserves_standalone_play_count() {
        let raw = b"PCNT\x00\x00\x00\x04\x00\x00\x00\x00\x01\x23";
        let source = wrap(Version::Id3v24, raw).unwrap();
        let bytes = rate(&source, 255).unwrap();
        let edited = Editor::parse(&bytes).unwrap();
        assert_eq!(edited.frames[0].as_slice(), &raw[..]);
        let Content::Popularimeter(popm) = edited.tag.get("POPM").unwrap().content() else {
            panic!("Expected a POPM frame");
        };
        assert_eq!(popm.counter, 291);
    }

    #[test]
    fn multiple_owners_only_block_rating_edits() {
        let mut editor = Editor::parse(&[]).unwrap();
        for owner in ["A", "B"] {
            let data = Popularimeter {
                user: owner.into(),
                rating: 64,
                counter: 7,
            };
            let frame = editor
                .encode(Frame::with_content("POPM", Content::Popularimeter(data)))
                .unwrap();
            editor.frames.push(frame);
        }
        let source = wrap(editor.version, &editor.frames.concat()).unwrap();
        assert!(rate(&source, 128).is_err());
        let patch = MetadataPatch {
            title: Some(Some("Title".into())),
            ..Default::default()
        };
        let output = revised_tag(&source, &patch, ArtworkChange::Unchanged).unwrap();
        let updated = Editor::parse(&output).unwrap();
        assert_eq!(&updated.frames[..2], editor.frames.as_slice());
    }
}
