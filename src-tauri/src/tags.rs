//! Genre, comment and star rating from music files, for the Details view's optional columns.
//! Files are only ever opened for reading.

use lofty::config::{ParseOptions, ParsingMode};
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::id3::v2::{Frame, Id3v2Tag};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};
use serde::Serialize;
use std::fs::File;
use std::io::{BufReader, Seek};
use std::os::windows::fs::MetadataExt;
use std::path::Path;

#[derive(Serialize, Default, Debug, PartialEq)]
pub struct Tags {
    genre: String,
    comment: String,
    /// 1–5 stars, 0 when the file has no rating.
    stars: u8,
}

// OneDrive and similar "online only" files: reading them would download them.
const ONLINE_ONLY: u32 = 0x1000 | 0x4_0000 | 0x40_0000;

/// ID3's 0–255 rating byte, on Windows' scale (1, 64, 128, 196, 255).
fn popm_stars(v: u8) -> u8 {
    match v {
        0 => 0,
        1..=31 => 1,
        32..=95 => 2,
        96..=159 => 3,
        160..=223 => 4,
        _ => 5,
    }
}

/// Rating byte and comment straight from the ID3v2 frames of an MP3, AIFF or WAV. The generic
/// reader turns "unrated" (0) into one star, and can pick a program's private comment (iTunNORM).
fn read_id3(file: &mut BufReader<File>, kind: FileType, opts: ParseOptions) -> Option<(Option<u8>, Option<String>)> {
    let pick = |tag: Option<&Id3v2Tag>| {
        let (mut stars, mut comment) = (None, None);
        for frame in tag? {
            match frame {
                Frame::Popularimeter(p) => stars = stars.or(Some(popm_stars(p.rating))),
                Frame::Comment(c) => {
                    // Only the plain comment counts: the others are labelled with what wrote them.
                    let text = comment.get_or_insert_with(String::new);
                    if c.description.is_empty() && text.is_empty() {
                        *text = c.content.trim_end_matches('\0').trim().to_string();
                    }
                }
                _ => {}
            }
        }
        Some((stars, comment))
    };
    file.rewind().ok()?;
    match kind {
        FileType::Mpeg => pick(lofty::mpeg::MpegFile::read_from(file, opts).ok()?.id3v2()),
        FileType::Aiff => pick(lofty::iff::aiff::AiffFile::read_from(file, opts).ok()?.id3v2()),
        FileType::Wav => pick(lofty::iff::wav::WavFile::read_from(file, opts).ok()?.id3v2()),
        _ => None,
    }
}

fn read_one(path: &Path) -> Option<Tags> {
    if std::fs::metadata(path).ok()?.file_attributes() & ONLINE_ONLY != 0 {
        return None;
    }
    // Relaxed: one odd frame (common in real music files) mustn't hide the rest of the tag.
    let opts = ParseOptions::new().parsing_mode(ParsingMode::Relaxed).read_properties(false).read_cover_art(false);
    let mut file = BufReader::new(File::open(path).ok()?);
    let probe = Probe::new(&mut file).options(opts).guess_file_type().ok()?;
    let kind = probe.file_type();
    // A file with a misleading extension is still read by its contents.
    let tagged = probe.read().ok()?;
    let mut out = Tags::default();
    // The main tag first, then any others (e.g. an old ID3v1) to fill the gaps.
    for tag in tagged.primary_tag().into_iter().chain(tagged.tags()) {
        if out.genre.is_empty() {
            out.genre = tag.genre().unwrap_or_default().trim().to_string();
        }
        if out.comment.is_empty() {
            out.comment = tag.get_string(ItemKey::Comment).unwrap_or_default().trim().to_string();
        }
        if out.stars == 0 {
            out.stars = tag.ratings().next().map_or(0, |r| r.rating as u8);
        }
    }
    if let Some((stars, comment)) = kind.and_then(|k| read_id3(&mut file, k, opts)) {
        out.stars = stars.unwrap_or(out.stars);
        out.comment = comment.unwrap_or(out.comment);
    }
    // Some programs keep a FLAC or Ogg comment under DESCRIPTION.
    if out.comment.is_empty() && matches!(kind, Some(FileType::Flac | FileType::Vorbis | FileType::Opus)) {
        let desc = tagged.tags().iter().find_map(|t| t.get_string(ItemKey::Description));
        out.comment = desc.unwrap_or_default().trim().to_string();
    }
    Some(out)
}

/// One result per path, in order; `null` for files that can't be read (or are online only).
#[tauri::command]
pub async fn read_tags(paths: Vec<String>) -> Vec<Option<Tags>> {
    tauri::async_runtime::spawn_blocking(move || {
        paths
            .iter()
            // A damaged file must not take the rest of the folder down with it.
            .map(|p| std::panic::catch_unwind(|| read_one(Path::new(p))).ok().flatten())
            .collect()
    })
    .await
    .unwrap_or_default()
}
