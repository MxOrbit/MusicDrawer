//! Verified read-back of provider resources from published library files.

use std::{fmt::Write as _, fs::File, io::Read as _, path::Path};

use anyhow::{Context, Result};
use lofty::{
    file::{TaggedFile, TaggedFileExt},
    id3::v2::{
        Frame, FrameId, Id3v2Tag, SyncTextContentType, SynchronizedTextFrame, TimestampFormat,
    },
    picture::PictureType,
    tag::{ItemKey, TagType},
};
use serde::{Deserialize, Serialize};

use crate::{
    domain::{
        inventory::FileVersion,
        source_cache::AssetKeys,
        tagging::{Artwork, TagField, TagValues, lyrics_have_body},
    },
    infrastructure::{
        discovery::{self, ReadChanged, ScanReadBusy},
        filesystem::{
            FileIdentity,
            activity::{self, GuardResult},
            image_quality,
        },
    },
};

use super::tagging::{COVER_BYTES, change_time, parse, timed_lyrics};

const LYRICS_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum ExpectedAsset<'a> {
    Artwork(&'a Artwork),
    Lyrics(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Asset {
    Artwork(Artwork),
    Lyrics(String),
}

impl Asset {
    fn digest(&self) -> String {
        let bytes = match self {
            Self::Artwork(artwork) => artwork.data.as_slice(),
            Self::Lyrics(lyrics) => lyrics.as_bytes(),
        };
        digest(bytes)
    }
}

fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EmbeddedKind {
    FrontCover,
    PlainLyrics,
    SynchronizedLyrics,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EmbeddedReference {
    pub file_id: String,
    kind: EmbeddedKind,
    digest: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExternalKind {
    Cover,
    Lyrics,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExternalReference {
    pub path: String,
    kind: ExternalKind,
    physical: String,
    // Without a birth timestamp, also require the exact file stamp.
    birthless: Option<BirthlessStamp>,
    digest: String,
}

/// The writer drops its raw provider payload as soon as staging succeeds.
/// Carry just the expected resource digest and type through that checkpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AssetProof {
    pub key: String,
    kind: EmbeddedKind,
    digest: String,
}

impl AssetProof {
    fn new(key: &str, expected: ExpectedAsset<'_>, tag: TagType) -> Option<Self> {
        let (kind, digest) = expected_embedded(expected, tag)?;
        Some(Self {
            key: key.into(),
            kind,
            digest,
        })
    }

    pub(super) fn planned(keys: &AssetKeys, values: &TagValues, tag: TagType) -> Vec<Self> {
        let cover = keys
            .artwork
            .as_deref()
            .zip(values.artwork.as_ref())
            .and_then(|(key, value)| Self::new(key, ExpectedAsset::Artwork(value), tag));
        let lyrics = keys
            .lyrics
            .as_deref()
            .zip(values.lyrics.as_deref())
            .and_then(|(key, value)| Self::new(key, ExpectedAsset::Lyrics(value), tag));
        cover.into_iter().chain(lyrics).collect()
    }

    pub(crate) fn field(&self) -> TagField {
        match self.kind {
            EmbeddedKind::FrontCover => TagField::Artwork,
            EmbeddedKind::PlainLyrics | EmbeddedKind::SynchronizedLyrics => TagField::Lyrics,
        }
    }

    pub(crate) fn capture(
        &self,
        root: &Path,
        path: &str,
        file_id: &str,
        published: &FileIdentity,
    ) -> Result<Option<EmbeddedReference>> {
        guarded(root, path, Some(published), |file| {
            let tagged = parse(file, path).context("read published provider tags")?;
            Ok(embedded_asset(tagged, self.kind)
                .filter(|read| read.digest() == self.digest)
                .map(|_| EmbeddedReference {
                    file_id: file_id.to_owned(),
                    kind: self.kind,
                    digest: self.digest.clone(),
                }))
        })
    }
}

#[cfg(test)]
fn capture_embedded(
    root: &Path,
    path: &str,
    file_id: &str,
    published: &FileIdentity,
    expected: ExpectedAsset<'_>,
) -> Result<Option<EmbeddedReference>> {
    let tag = guarded(root, path, Some(published), |file| {
        Ok(Some(parse(file, path)?.primary_tag_type()))
    })?;
    let Some(proof) = tag.and_then(|tag| AssetProof::new("test", expected, tag)) else {
        return Ok(None);
    };
    proof.capture(root, path, file_id, published)
}

/// Resolve the reference's file ID to its active inventory path and version
/// before calling. A verified move or tag edit may have updated either.
pub(crate) fn read_embedded(
    root: &Path,
    path: &str,
    current: &FileVersion,
    reference: &EmbeddedReference,
) -> Result<Option<Asset>> {
    if current.id != reference.file_id {
        return Ok(None);
    }
    guarded(root, path, None, |file| {
        let identity = FileIdentity::from_file(file)?;
        let physical = discovery::physical_identity(file, &identity)?;
        if physical != current.identity {
            return Ok(None);
        }
        if physical.ends_with(":-") {
            let observed = discovery::observe_file(root, path, &identity);
            match observed {
                Ok(observed)
                    if observed.identity == physical && observed.version == current.version => {}
                Ok(_) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        let tagged = parse(file, path).context("read embedded provider asset")?;
        Ok(embedded_asset(tagged, reference.kind).filter(|read| read.digest() == reference.digest))
    })
}

// Current provider writers only publish embedded assets. Exercise the external
// read contract with a confirmed fixture output instead of adopting library sidecars.
#[cfg(test)]
pub(crate) fn capture_external(
    root: &Path,
    path: &str,
    published: &FileIdentity,
    expected: ExpectedAsset<'_>,
) -> Result<Option<ExternalReference>> {
    let (kind, expected_digest) = match expected {
        ExpectedAsset::Artwork(artwork) => (ExternalKind::Cover, verified_cover_digest(artwork)),
        ExpectedAsset::Lyrics(lyrics) => (
            ExternalKind::Lyrics,
            canonical_text(lyrics).map(|text| digest(text.as_bytes())),
        ),
    };
    let Some(digest) = expected_digest else {
        return Ok(None);
    };
    guarded(root, path, Some(published), |file| {
        let physical = discovery::physical_identity(file, published)?;
        let birthless = birthless_stamp(file, &physical, published)?;
        Ok(external_asset(file, kind)?
            .filter(|read| read.digest() == digest)
            .map(|_| ExternalReference {
                path: path.to_owned(),
                kind,
                physical,
                birthless,
                digest,
            }))
    })
}

pub(crate) fn read_external(root: &Path, reference: &ExternalReference) -> Result<Option<Asset>> {
    guarded(root, &reference.path, None, |file| {
        let identity = FileIdentity::from_file(file)?;
        let physical = discovery::physical_identity(file, &identity)?;
        if physical != reference.physical
            || birthless_stamp(file, &physical, &identity)? != reference.birthless
        {
            return Ok(None);
        }
        Ok(external_asset(file, reference.kind)?.filter(|read| read.digest() == reference.digest))
    })
}

type BirthlessStamp = (FileIdentity, (i64, i64));

fn birthless_stamp(
    file: &File,
    physical: &str,
    identity: &FileIdentity,
) -> Result<Option<BirthlessStamp>> {
    physical
        .ends_with(":-")
        .then(|| Ok((identity.clone(), change_time(file)?)))
        .transpose()
}

fn guarded<T>(
    root: &Path,
    path: &str,
    expected: Option<&FileIdentity>,
    read: impl FnOnce(&File) -> Result<Option<T>>,
) -> Result<Option<T>> {
    if !path.split('/').all(discovery::valid_segment) {
        return Ok(None);
    }
    let guard = match activity::try_guard(root, path, expected)
        .with_context(|| format!("open provider asset at {path:?}"))?
    {
        GuardResult::Ready(guard) => guard,
        GuardResult::Busy => return Err(ScanReadBusy.into()),
        GuardResult::Changed => return Ok(None),
    };
    let result = read(guard.file());
    if !guard.recheck()? {
        return Err(ReadChanged.into());
    }
    result
}

fn expected_embedded(expected: ExpectedAsset<'_>, tag: TagType) -> Option<(EmbeddedKind, String)> {
    match expected {
        ExpectedAsset::Artwork(artwork) => {
            Some((EmbeddedKind::FrontCover, verified_cover_digest(artwork)?))
        }
        ExpectedAsset::Lyrics(lyrics) => {
            let text = canonical_text(lyrics)?;
            if tag == TagType::Id3v2 {
                // Bound the multiple-timestamp expansion before using the writer's parser.
                lyrics.lines().try_fold(0_usize, |total, line| {
                    let count = line.bytes().filter(|&byte| byte == b'[').count().max(1);
                    let expanded = total.saturating_add(count.saturating_mul(line.len() + 18));
                    (expanded <= LYRICS_BYTES).then_some(expanded)
                })?;
                if let Some(entries) = timed_lyrics(lyrics) {
                    return Some((
                        EmbeddedKind::SynchronizedLyrics,
                        digest(render_timed(entries)?.as_bytes()),
                    ));
                }
            }
            Some((EmbeddedKind::PlainLyrics, digest(text.as_bytes())))
        }
    }
}

fn embedded_asset(mut tagged: TaggedFile, kind: EmbeddedKind) -> Option<Asset> {
    let tag = tagged.primary_tag()?;
    match kind {
        EmbeddedKind::FrontCover => {
            let mut pictures = tag.pictures().iter().filter(|picture| {
                picture.pic_type() == PictureType::CoverFront
                    || tag.tag_type() == TagType::Mp4Ilst
                        && picture.pic_type() == PictureType::Other
            });
            let bytes = pictures.next()?.data();
            if pictures.any(|picture| picture.data() != bytes) {
                return None;
            }
            let mime = cover_mime(bytes)?;
            Some(Asset::Artwork(Artwork {
                mime: mime.to_owned(),
                data: bytes.to_vec(),
            }))
        }
        EmbeddedKind::PlainLyrics => {
            let mut entries = tag
                .get_strings(ItemKey::Lyrics)
                .chain(tag.get_strings(ItemKey::UnsyncLyrics));
            let text = canonical_text(entries.next()?)?;
            if entries.any(|other| canonical_text(other).as_ref() != Some(&text)) {
                return None;
            }
            Some(Asset::Lyrics(text))
        }
        EmbeddedKind::SynchronizedLyrics => {
            let id3 = Id3v2Tag::from(tagged.remove(TagType::Id3v2)?);
            let id = FrameId::Valid("SYLT".into());
            let mut frames = id3.into_iter().filter(|frame| frame.id() == &id);
            let Frame::Binary(frame) = frames.next()? else {
                return None;
            };
            if frames.next().is_some() {
                return None;
            }
            let timed = SynchronizedTextFrame::parse(&frame.data, frame.flags()).ok()?;
            if timed.timestamp_format != TimestampFormat::MS
                || timed.content_type != SyncTextContentType::Lyrics
            {
                return None;
            }
            render_timed(timed.content).map(Asset::Lyrics)
        }
    }
}

fn render_timed(mut entries: Vec<(u32, String)>) -> Option<String> {
    entries.sort_by_key(|(millis, _)| *millis);
    let mut result = String::new();
    for (millis, line) in entries {
        if result.len() + line.len() + 18 > LYRICS_BYTES || line.contains(['\r', '\n', '\0']) {
            return None;
        }
        if !result.is_empty() {
            result.push('\n');
        }
        write!(
            result,
            "[{:02}:{:02}.{:03}]{}",
            millis / 60_000,
            millis / 1000 % 60,
            millis % 1000,
            line
        )
        .ok()?;
    }
    lyrics_have_body(&result).then_some(result)
}

fn canonical_text(text: &str) -> Option<String> {
    if text.len() > LYRICS_BYTES || text.contains('\0') || !lyrics_have_body(text) {
        return None;
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    Some(text.replace("\r\n", "\n").replace('\r', "\n"))
}

fn verified_cover_digest(artwork: &Artwork) -> Option<String> {
    let mime = cover_mime(&artwork.data)?;
    if mime != artwork.mime {
        return None;
    }
    let extension = mime.strip_prefix("image/")?;
    image_quality::pixels(&artwork.data, extension).ok()??;
    Some(digest(&artwork.data))
}

fn cover_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() > COVER_BYTES {
        None
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else {
        None
    }
}

fn external_asset(file: &File, kind: ExternalKind) -> Result<Option<Asset>> {
    let limit = match kind {
        ExternalKind::Cover => COVER_BYTES,
        ExternalKind::Lyrics => LYRICS_BYTES * 2 + 2,
    };
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Ok(None);
    }
    Ok(match kind {
        ExternalKind::Cover => cover_mime(&bytes).map(|mime| {
            Asset::Artwork(Artwork {
                mime: mime.to_owned(),
                data: bytes,
            })
        }),
        ExternalKind::Lyrics => decode_text(&bytes).map(Asset::Lyrics),
    })
}

fn decode_text(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        let little_endian = bytes[0] == 0xff;
        let (units, remainder) = bytes[2..].as_chunks::<2>();
        if !remainder.is_empty() {
            return None;
        }
        let text = char::decode_utf16(units.iter().map(|&unit| {
            if little_endian {
                u16::from_le_bytes(unit)
            } else {
                u16::from_be_bytes(unit)
            }
        }))
        .collect::<std::result::Result<String, _>>()
        .ok()?;
        canonical_text(&text)
    } else {
        canonical_text(std::str::from_utf8(bytes).ok()?)
    }
}

#[cfg(test)]
mod tests;
