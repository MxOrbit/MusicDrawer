use std::borrow::Cow;

use lofty::id3::v2::{TextInformationFrame, UnsynchronizedTextFrame};
use lofty::mp4::{Atom, AtomData, AtomIdent, Ilst};
use lofty::ogg::{OggPictureStorage, VorbisComments};

use super::*;
use crate::domain::{
    lyrics::{LyricAnalysis, LyricCarrier, LyricGroup, LyricKind, analyze},
    quality::AttachmentQuality,
    refinement::{EditableTags, TagPatch},
    tagging::Artwork,
};
use crate::infrastructure::{discovery::ReadChanged, filesystem::image_quality};

mod metadata;
pub(crate) use metadata::{DescriptiveField, LinkMetadata};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Patch {
    pub tags: TagPatch,
    #[serde(default, skip_serializing_if = "metadata::DescriptiveTags::is_empty")]
    pub descriptive: metadata::DescriptiveTags,
    pub cover: Option<Artwork>,
    pub lyrics: Vec<LyricChange>,
}

impl Patch {
    pub(crate) fn is_empty(&self) -> bool {
        self.tags == TagPatch::default()
            && self.descriptive.is_empty()
            && self.cover.is_none()
            && self.lyrics.is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct LyricChange {
    pub selected: EmbeddedLyric,
    pub replaced: Vec<EmbeddedLyric>,
    pub language: Option<String>,
    pub kind: LyricKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EmbeddedLyric {
    text: String,
    language: [u8; 3],
    description: String,
    synchronized: Option<Vec<u8>>,
}

impl EmbeddedLyric {
    fn text(text: String, language: [u8; 3], description: String) -> Self {
        Self {
            text,
            language,
            description,
            synchronized: None,
        }
    }

    fn synchronized(frame: &BinaryFrame<'_>) -> Option<Self> {
        let (_, timed) = lyrics::parse_sync(frame)?;
        // A frame count alone cannot be converted to elapsed time.
        if timed.timestamp_format != TimestampFormat::MS {
            return None;
        }
        Some(Self {
            text: lyrics::render(&timed),
            language: timed.language,
            description: timed.description.as_deref().unwrap_or_default().to_owned(),
            synchronized: Some(frame.data.to_vec()),
        })
    }

    pub(crate) fn analyze(&self) -> (LyricAnalysis, Option<LyricGroup>) {
        let analysis = analyze(&self.text, "lrc");
        let language = (self.language != *b"XXX")
            .then(|| std::str::from_utf8(&self.language).ok())
            .flatten();
        let kind = match self.description.trim().to_ascii_lowercase().as_str() {
            "translated" | "translation" => Some(LyricKind::Translation),
            "romanization" | "romanized" => Some(LyricKind::Romanization),
            "subtitles" => Some(LyricKind::Subtitles),
            _ => None,
        };
        let group = analysis.group(LyricCarrier::Embedded, language, kind);
        (analysis, group)
    }
}

impl LyricChange {
    fn written_text(&self, native_language: bool) -> String {
        let mut header = String::new();
        if let Some(language) = self.language.as_deref()
            && (!native_language || self.selected.language == *b"XXX")
        {
            header.push_str(&format!("[la:{language}]\n"));
        }
        if !native_language {
            let kind = match self.kind {
                LyricKind::Lyrics => "",
                LyricKind::Translation => "translation",
                LyricKind::Romanization => "romanization",
                LyricKind::Subtitles => "subtitles",
            };
            if !kind.is_empty() {
                header.push_str(&format!("[type:{kind}]\n"));
            }
        }
        header + &self.selected.text
    }

    fn id3_frame(&self) -> Frame<'static> {
        if let Some(raw) = &self.selected.synchronized {
            return Frame::Binary(BinaryFrame::new(
                FrameId::Valid(Cow::Borrowed("SYLT")),
                raw.clone(),
            ));
        }
        Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
            TextEncoding::UTF8,
            self.selected.language,
            self.selected.description.clone(),
            self.written_text(true),
        ))
    }
}

pub(crate) struct Observation {
    pub tags: EditableTags,
    pub cover: Option<(Artwork, AttachmentQuality)>,
    pub lyrics: Vec<EmbeddedLyric>,
    pub unknown_lyrics: bool,
    pub descriptive: metadata::DescriptiveTags,
    metadata: metadata::Metadata,
}

pub(crate) fn read(root: &Path, path: &str, expected: &FileIdentity) -> Result<Observation> {
    let (directory, name) = open_parent(root, path)?;
    let file = open_regular_file(&directory, name)?;
    let changed = change_time(&file)?;
    ensure!(FileIdentity::from_file(&file)? == *expected, ReadChanged);
    let parsed = parse(&file, path)?;
    let mut unknown_lyrics = EmbeddedLyrics::read(&parsed).unknown();
    let mut embedded = Vec::new();
    if let Some(tag) = parsed.primary_tag() {
        for item in tag
            .items()
            .filter(|item| matches!(item.key(), ItemKey::Lyrics | ItemKey::UnsyncLyrics))
        {
            if let Some(text) = item.value().text() {
                embedded.push(EmbeddedLyric::text(
                    text.to_owned(),
                    *item.lang(),
                    item.description().to_owned(),
                ));
            }
        }
        if tag.tag_type() == TagType::Id3v2 {
            for frame in Id3v2Tag::from(tag.clone()) {
                if let Frame::Binary(frame) = frame
                    && frame.id().as_str() == "SYLT"
                {
                    if let Some(lyric) = EmbeddedLyric::synchronized(&frame) {
                        embedded.push(lyric);
                    } else {
                        unknown_lyrics = true;
                    }
                }
            }
        }
    }
    // A secondary lyric stays in its native tag. Treat it as protected
    // when deciding whether a donor can subsequently be retired.
    unknown_lyrics |= EmbeddedLyrics::from_tags(
        parsed
            .tags()
            .iter()
            .filter(|tag| tag.tag_type() != parsed.primary_tag_type()),
    )
    .protected();
    let cover = best_cover(&parsed);
    let tags = manual::editable_tags(&parsed);
    let descriptive = metadata::DescriptiveTags::read(&parsed);
    let metadata = metadata::Metadata::read(&parsed, cover.as_ref().map(|(art, _)| art));
    let (current_parent, current_name) = open_parent(root, path)?;
    let current = open_regular_file(&current_parent, current_name)?;
    ensure!(
        current_parent.ancestors == directory.ancestors
            && FileIdentity::from_file(&current)? == *expected
            && change_time(&current)? == changed
            && change_time(&file)? == changed,
        ReadChanged
    );
    Ok(Observation {
        tags,
        cover,
        lyrics: embedded,
        unknown_lyrics,
        descriptive,
        metadata,
    })
}

fn best_cover(parsed: &TaggedFile) -> Option<(Artwork, AttachmentQuality)> {
    let mut best = None::<(&Picture, &str, AttachmentQuality)>;
    let mp4 = parsed.primary_tag_type() == TagType::Mp4Ilst;
    for picture in tags(parsed).flat_map(Tag::pictures) {
        if (picture.pic_type() != PictureType::CoverFront && !mp4)
            || picture.data().len() > COVER_BYTES
        {
            continue;
        }
        let (extension, mime) = match picture.mime_type() {
            Some(MimeType::Png) => ("png", "image/png"),
            Some(MimeType::Jpeg) => ("jpg", "image/jpeg"),
            _ => continue,
        };
        let Ok(Some(pixels)) = image_quality::pixels(picture.data(), extension) else {
            continue;
        };
        let quality = AttachmentQuality::Image {
            pixels: Some(pixels),
            bytes: picture.data().len() as u64,
        };
        if best
            .is_none_or(|(_, _, old)| quality.compare(old).is_some_and(|(order, _)| order.is_gt()))
        {
            best = Some((picture, mime, quality));
        }
    }
    best.map(|(picture, mime, quality)| {
        (
            Artwork {
                mime: mime.to_owned(),
                data: picture.data().to_vec(),
            },
            quality,
        )
    })
}

fn picture(art: &Artwork) -> Result<Picture> {
    let mime = match art.mime.as_str() {
        "image/png" => MimeType::Png,
        "image/jpeg" => MimeType::Jpeg,
        _ => anyhow::bail!("unsupported archive artwork"),
    };
    Ok(Picture::unchecked(art.data.clone())
        .pic_type(PictureType::CoverFront)
        .mime_type(mime)
        .build())
}

pub(super) fn edit_id3(tag: &mut Id3v2Tag, patch: &Patch) -> Result<()> {
    patch.descriptive.edit_id3(tag);
    if let Some(cover) = &patch.cover {
        tag.remove_picture_type(PictureType::CoverFront);
        tag.insert_picture(picture(cover)?);
    }
    for change in &patch.lyrics {
        tag.retain(|frame| {
            let value = match frame {
                Frame::UnsynchronizedText(text) => Some(EmbeddedLyric::text(
                    text.content.to_string(),
                    text.language,
                    text.description.to_string(),
                )),
                Frame::Binary(binary) if binary.id().as_str() == "SYLT" => {
                    EmbeddedLyric::synchronized(binary)
                }
                _ => None,
            };
            value.is_none_or(|value| !change.replaced.contains(&value))
        });
        let mut frame = change.id3_frame();
        if let Frame::UnsynchronizedText(text) = &mut frame {
            // Keep a protected same-language lyric even if it shares the
            // incoming USLT description.
            while (&*tag).into_iter().any(|frame| {
                matches!(frame, Frame::UnsynchronizedText(old)
                if old.language == text.language && old.description == text.description)
            }) {
                text.description.to_mut().push(' ');
            }
        }
        ensure!(
            tag.insert(frame).is_none(),
            "archive lyric would replace an unrelated ID3 frame"
        );
    }
    Ok(())
}

pub(super) fn edit_vorbis(tag: &mut VorbisComments, patch: &Patch) -> Result<()> {
    patch.descriptive.edit_vorbis(tag);
    if let Some(cover) = &patch.cover {
        tag.remove_picture_type(PictureType::CoverFront);
        tag.insert_picture(picture(cover)?, None)?;
    }
    for change in &patch.lyrics {
        for key in ["LYRICS", "UNSYNCEDLYRICS", "UNSYNCLYRICS"] {
            let values = tag.remove(key).collect::<Vec<_>>();
            for value in values {
                if !change.replaced.iter().any(|entry| entry.text == value) {
                    tag.push(key.to_owned(), value);
                }
            }
        }
        tag.push("LYRICS".to_owned(), change.written_text(false));
    }
    Ok(())
}

pub(super) fn edit_mp4(tag: &mut Ilst, patch: &Patch) -> Result<()> {
    patch.descriptive.edit_mp4(tag)?;
    if let Some(cover) = &patch.cover {
        let ident = AtomIdent::Fourcc(*b"covr");
        let mut cover = picture(cover)?;
        cover.set_pic_type(PictureType::Other);
        let mut first = true;
        let others = tag
            .remove(&ident)
            .flat_map(Atom::into_data)
            .filter(|entry| match entry {
                AtomData::Picture(picture) => {
                    let skip = std::mem::replace(&mut first, false) || picture == &cover;
                    !skip
                }
                _ => true,
            });
        let pictures = std::iter::once(AtomData::Picture(cover.clone()))
            .chain(others)
            .collect::<Vec<_>>();
        tag.insert(Atom::from_collection(ident, pictures).context("empty MP4 cover atom")?);
    }
    let ident = AtomIdent::Fourcc(*b"\xa9lyr");
    for change in &patch.lyrics {
        let mut entries = tag
            .remove(&ident)
            .flat_map(Atom::into_data)
            .collect::<Vec<_>>();
        entries.retain(|entry| match entry {
            AtomData::UTF8(text) | AtomData::UTF16(text) => {
                !change.replaced.iter().any(|entry| &entry.text == text)
            }
            _ => true,
        });
        entries.push(AtomData::UTF8(change.written_text(false)));
        tag.insert(Atom::from_collection(ident.clone(), entries).context("empty MP4 lyric atom")?);
    }
    Ok(())
}

pub(crate) fn plan(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    expected_change: (i64, i64),
    patch: &Patch,
) -> Result<TagIntent> {
    let (directory, name) = open_parent(root, path)?;
    let source = open_regular_file(&directory, name)?;
    let metadata = source.metadata()?;
    ensure!(
        FileIdentity::from_file(&source)? == *expected && change_time(&source)? == expected_change,
        ReadChanged
    );
    ensure!(
        metadata.nlink() == 1 && metadata.mode() & 0o222 != 0,
        "archive audio cannot be rewritten"
    );
    Ok(TagIntent {
        path: path.to_owned(),
        ancestors: directory.ancestors,
        source: expected.clone(),
        change_time: expected_change,
        token: uuid::Uuid::new_v4().to_string(),
        values: Box::default(),
        phase: Phase::Planned,
        overwrite: true,
        patch: None,
        archive_patch: Some(Box::new(patch.clone())),
        report: None,
        local_sidecar: None,
        inventory: None,
        details: None,
        source_links: Vec::new(),
        assets: Vec::new(),
    })
}

pub(crate) fn advance(
    root: &Path,
    intent: &TagIntent,
    published_only: bool,
    before_publish: &impl Fn() -> Result<()>,
) -> Result<Step> {
    super::advance_checked(root, intent, published_only, before_publish)
}
