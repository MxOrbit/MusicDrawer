//! A plan is read-only. The caller durably records its intent before advancing it.
use std::fs::File;
use std::io::{BufReader, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use lofty::TextEncoding;
use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::{AudioFile, FileType, TaggedFile, TaggedFileExt};
use lofty::id3::v2::{
    BinaryFrame, Frame, FrameId, Id3v2Tag, SyncTextContentType, SynchronizedTextFrame,
    TimestampFormat,
};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, ItemValue, Tag, TagExt, TagItem, TagType};
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use super::{media_with_sidecars, open_regular_file, read_with_identity, supported_types};
use crate::application::diagnostics::error_message;
use crate::domain::diagnostics::{FileErrorStage, JobFileDetails};
use crate::domain::jobs::{ItemStatus, JobItem};
use crate::domain::media::Media;
use crate::domain::organization::AlbumTags;
use crate::domain::tagging::{SearchHints, TagField, TagValues, TaggingOptions, lyrics_have_body};
use crate::infrastructure::filesystem::{
    DirectoryId, FileIdentity, PinnedDirectory,
    activity::{self, GuardResult},
    open_parent,
};

pub(crate) mod archive;
mod lyrics;
use lyrics::parse_sync;
pub(super) use lyrics::{EmbeddedLyrics, restore_uslt};
mod manual;
mod mpeg;
pub(super) use manual::cover as supported_cover;
pub(crate) use manual::{
    EditPrecondition, RefinementRead, inspect_edit_precondition, inspect_inventory_edit,
    plan_inventory_edit, read_inventory_cover,
};
pub use manual::{inspect_edit, plan_edit, read_cover};
mod selection;
pub use selection::TagBusy;
pub(crate) use selection::{Inspection, inspect as inspect_selected};
use selection::{Report, front_cover, has_sidecar, present_fields, tag_read_error};
mod strip_lyrics;
pub(super) use strip_lyrics::removable_lyric_evidence;
pub(crate) use strip_lyrics::strip_empty_embedded_lyrics;

pub(super) fn embedded_fields(file: &TaggedFile, lyrics: &EmbeddedLyrics<'_>) -> Vec<TagField> {
    present_fields(file, lyrics.protected(), &TagField::ALL)
}

pub(super) const COVER_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug)]
pub enum Plan {
    Done(JobItem),
    Write(TagIntent),
}

#[derive(Debug)]
pub enum Step {
    Checkpoint(TagIntent),
    Done(JobItem),
}

#[derive(Debug)]
struct TagVerification;

impl std::fmt::Display for TagVerification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("verify staged metadata")
    }
}

impl std::error::Error for TagVerification {}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Phase {
    Planned,
    Reserved(Reservation),
    Ready {
        replacement: FileIdentity,
        change_time: (i64, i64),
        sidecar: Option<bool>,
        #[serde(deserialize_with = "checked_lyrics")]
        lyrics_checked: bool,
    },
    // Record non-publication before removing any recognizable stage.
    Retry(Option<(FileIdentity, (i64, i64))>),
}

fn checked_lyrics<'de, D: serde::Deserializer<'de>>(input: D) -> Result<bool, D::Error> {
    if bool::deserialize(input)? {
        Ok(true)
    } else {
        Err(serde::de::Error::custom(
            "staged lyrics have no verification proof",
        ))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Reservation {
    empty: FileIdentity,
    device: u64,
    inode: u64,
    created: Option<SystemTime>,
}

impl Reservation {
    // A device/inode pair can be recycled immediately after unlink on Linux.
    // Use the creation timestamp for partial-copy recovery, or require the
    // complete original empty identity when the filesystem cannot provide it.
    fn owns(&self, file: &File) -> Result<bool> {
        let meta = file.metadata()?;
        Ok(meta.nlink() == 1
            && meta.is_file()
            && (meta.dev(), meta.ino()) == (self.device, self.inode)
            && (FileIdentity::from_file(file)? == self.empty
                || self.created.is_some() && self.created == meta.created().ok()))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TagIntent {
    path: String,
    ancestors: Vec<DirectoryId>,
    source: FileIdentity,
    change_time: (i64, i64),
    token: String,
    values: Box<TagValues>,
    phase: Phase,
    overwrite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    patch: Option<Box<crate::domain::refinement::TagPatch>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive_patch: Option<Box<archive::Patch>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    report: Option<Report>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_sidecar: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) inventory: Option<crate::domain::inventory::FileVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) details: Option<Box<JobFileDetails>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) source_links: Vec<crate::domain::source_cache::MatchedSource>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) assets: Vec<super::source_assets::AssetProof>,
}

impl TagIntent {
    pub(crate) fn recovery_stage(&self) -> Result<String> {
        let parent = Path::new(&self.path).parent().context("invalid tag path")?;
        let token = uuid::Uuid::parse_str(&self.token)?;
        Ok(parent
            .join(format!(".musicdrawer-{token}.tmp"))
            .to_string_lossy()
            .into_owned())
    }

    pub(crate) fn is_unstarted(&self) -> bool {
        matches!(self.phase, Phase::Planned)
    }

    pub(crate) fn timeout_cleanup(&self, root: &Path) -> Result<Option<Self>> {
        if self.is_unstarted() {
            return Ok(None);
        }
        if matches!(self.phase, Phase::Retry(_)) {
            return Ok(Some(self.clone()));
        }
        let (directory, name) = open_parent(root, &self.path)?;
        ensure!(
            directory.ancestors == self.ancestors,
            "tag directory changed"
        );
        let source = open_regular_file(&directory, name)?;
        ensure!(
            FileIdentity::from_file(&source)? == self.source,
            "cannot prove tag input is still at its original location"
        );
        let temp = format!(".musicdrawer-{}.tmp", uuid::Uuid::parse_str(&self.token)?);
        let Step::Checkpoint(retry) = retry_from_source(&directory, &temp, self)? else {
            anyhow::bail!("missing unpublished tag cleanup checkpoint");
        };
        Ok(Some(retry))
    }

    pub(crate) fn discard_unpublished(&self, root: &Path) -> Result<()> {
        let Phase::Retry(staged) = &self.phase else {
            anyhow::bail!("expected tag cleanup");
        };
        let Some((identity, time)) = staged else {
            return Ok(());
        };
        let name = format!(".musicdrawer-{}.tmp", uuid::Uuid::parse_str(&self.token)?);
        let (directory, _) = open_parent(root, &self.path)?;
        activity::lock_move_directory(&directory)
            .with_context(|| format!("lock directory to discard tag stage {name:?}"))?;
        ensure!(
            directory.ancestors == self.ancestors,
            "tag directory changed"
        );
        let path = self
            .path
            .rsplit_once('/')
            .map_or_else(|| name.clone(), |(parent, _)| format!("{parent}/{name}"));
        let GuardResult::Ready(guard) = activity::try_guard(root, &path, Some(identity))? else {
            anyhow::bail!("staged file {path:?} is busy or changed");
        };
        ensure!(
            change_time(guard.file())? == *time && guard.recheck()?,
            "staged file {path:?} changed"
        );
        unlink_checked(&directory, &name, identity)
    }

    pub(crate) fn source_path(&self) -> &str {
        &self.path
    }

    pub(crate) fn source_identity(&self) -> &FileIdentity {
        &self.source
    }

    pub(crate) fn output_identity(&self) -> Option<&FileIdentity> {
        match &self.phase {
            Phase::Ready { replacement, .. } => Some(replacement),
            _ => None,
        }
    }

    fn report(&self, mut item: JobItem) -> JobItem {
        item.details.clone_from(&self.details);
        if let Some(report) = &self.report {
            report.apply(&mut item);
        }
        item
    }

    pub(crate) fn failure(&self, reason: &str, stage: FileErrorStage, message: String) -> JobItem {
        self.report(JobItem::failed(self.path.clone(), reason))
            .with_file_error(stage, message)
    }
}

pub(super) fn parse(file: &File, path: &str) -> Result<TaggedFile> {
    parse_tagged(file, path, false).map(|(tagged, _)| tagged)
}

fn parse_tagged(file: &File, path: &str, include_albums: bool) -> Result<(TaggedFile, AlbumTags)> {
    let options = ParseOptions::new().parsing_mode(ParsingMode::Strict);
    let mut reader = BufReader::new(file);
    reader.rewind()?;
    let probe = Probe::new(reader).options(options).guess_file_type()?;
    ensure!(
        probe
            .file_type()
            .is_some_and(|kind| supported_types(Path::new(path)).contains(&kind)),
        "unsupported music format"
    );
    let mut tagged = match probe.file_type() {
        Some(FileType::Mpeg) => mpeg::read_strict(probe.into_inner())?.into(),
        Some(FileType::Mp4) => {
            let mp4 = lofty::mp4::Mp4File::read_from(&mut probe.into_inner(), options)?;
            let albums = mp4
                .ilst()
                .filter(|_| include_albums)
                .map(super::albums::mp4_tags)
                .unwrap_or_default();
            return Ok((super::mp4_snapshot(mp4), albums));
        }
        _ => probe.read()?,
    };
    restore_uslt(file, &mut tagged)?;
    let albums = if include_albums {
        super::albums::generic_tags(&tagged)
    } else {
        AlbumTags::default()
    };
    Ok((tagged, albums))
}

fn read_id3(file: &File, container: FileType) -> Result<Id3v2Tag> {
    Ok(match container {
        FileType::Mpeg => mpeg::read_strict(BufReader::new(file))?.remove_id3v2(),
        FileType::Wav => {
            let mut file = file;
            file.rewind()?;
            let options = ParseOptions::new().parsing_mode(ParsingMode::Strict);
            lofty::iff::wav::WavFile::read_from(&mut file, options)?.remove_id3v2()
        }
        _ => anyhow::bail!("unexpected ID3 container"),
    }
    .unwrap_or_default())
}

fn read_vorbis(file: &File, container: FileType) -> Result<lofty::ogg::VorbisComments> {
    use lofty::ogg::{OpusFile, SpeexFile, VorbisFile};
    let mut file = file;
    file.rewind()?;
    let options = ParseOptions::new().parsing_mode(ParsingMode::Strict);
    Ok(match container {
        FileType::Flac => lofty::flac::FlacFile::read_from(&mut file, options)?
            .remove_vorbis_comments()
            .unwrap_or_default(),
        FileType::Vorbis => VorbisFile::read_from(&mut file, options)?.remove_vorbis_comments(),
        FileType::Opus => OpusFile::read_from(&mut file, options)?.remove_vorbis_comments(),
        FileType::Speex => SpeexFile::read_from(&mut file, options)?.remove_vorbis_comments(),
        _ => anyhow::bail!("unexpected Vorbis comments container"),
    })
}

fn tags(file: &TaggedFile) -> impl Iterator<Item = &Tag> + Clone {
    file.primary_tag().into_iter().chain(
        file.tags()
            .iter()
            .filter(|tag| tag.tag_type() != file.primary_tag_type()),
    )
}

fn local(file: &TaggedFile, keys: &[ItemKey]) -> Option<String> {
    tags(file)
        .find_map(|tag| {
            keys.iter()
                .find_map(|key| tag.get_strings(*key).find(|s| !s.trim().is_empty()))
        })
        .map(str::to_owned)
}

pub fn inspect(root: &Path, path: &str) -> Result<(SearchHints, FileIdentity, Media)> {
    let (directory, name) =
        open_parent(root, path).context("open parent directory for audio inspection")?;
    let file = open_regular_file(&directory, name)?;
    let identity = FileIdentity::from_file(&file)?;
    let tagged = parse(&file, path)?;
    let media = media_with_sidecars(&tagged, &directory, name)?;
    ensure!(
        identity == FileIdentity::from_file(&open_regular_file(&directory, name)?)?,
        "music file changed"
    );
    Ok((search_hints(&tagged), identity, media))
}

fn search_hints(tagged: &TaggedFile) -> SearchHints {
    SearchHints {
        title: local(tagged, &[ItemKey::TrackTitle]),
        artist: local(tagged, &[ItemKey::TrackArtist]),
        album: local(tagged, &[ItemKey::AlbumTitle]),
        track: tags(tagged)
            .filter_map(Accessor::track)
            .find(|&value| value > 0),
        duration_ms: u64::try_from(tagged.properties().duration().as_millis())
            .ok()
            .filter(|&v| v > 0),
        recording_id: local(tagged, &[ItemKey::MusicBrainzRecordingId]),
        release_id: local(tagged, &[ItemKey::MusicBrainzReleaseId]),
    }
}

fn result(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    status: ItemStatus,
    reason: Option<&str>,
) -> Result<JobItem> {
    let (media, id) = read_with_identity(root, path)?;
    ensure!(&id == expected, "music file changed while reading result");
    Ok(JobItem {
        path: path.into(),
        actual_path: path.into(),
        status,
        reason: reason.map(str::to_owned),
        missing: Vec::new(),
        updated_fields: Vec::new(),
        links: Vec::new(),
        media: Some(media),
        details: None,
    })
}

// An LRC line can apply to more than one timestamp. Only convert complete timed
// lyrics. Keep a provider's other text intact if it doesn't have that structure.
pub(super) fn timed_lyrics(lyrics: &str) -> Option<Vec<(u32, String)>> {
    fn timestamp(value: &str) -> Option<u32> {
        let (minutes, rest) = value.split_once(':')?;
        let (seconds, fraction) = rest.split_once('.').unwrap_or((rest, ""));
        if seconds.len() != 2 || fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let seconds = seconds.parse::<u32>().ok().filter(|&s| s < 60)?;
        let millis = format!("{fraction:0<3}").parse::<u32>().ok()?;
        minutes
            .parse::<u32>()
            .ok()?
            .checked_mul(60000)?
            .checked_add(seconds * 1000 + millis)
    }
    let mut entries = Vec::new();
    for line in lyrics.lines().filter(|s| !s.trim().is_empty()) {
        let mut text = line.trim_start();
        let mut times = Vec::new();
        while let Some((prefix, rest)) = text.strip_prefix('[').and_then(|s| s.split_once(']')) {
            let Some(ms) = timestamp(prefix) else { break };
            times.push(ms);
            text = rest;
        }
        if times.is_empty() {
            return None;
        }
        entries.extend(
            times
                .into_iter()
                .map(|ms| (ms, text.trim_start().to_owned())),
        );
    }
    entries.sort_by_key(|(ms, _)| *ms);
    (!entries.is_empty()).then_some(entries)
}

fn sync_id() -> FrameId<'static> {
    FrameId::Valid("SYLT".into())
}

fn sync_lyrics(tag: &Tag) -> Option<Vec<(u32, String)>> {
    if tag.tag_type() != TagType::Id3v2 || !tag.has_format_specific_items() {
        return None;
    }
    let id3 = Id3v2Tag::from(tag.clone());
    let Frame::Binary(frame) = id3.get(&sync_id())? else {
        return None;
    };
    Some(parse_sync(frame)?.1.content)
}

struct Edit {
    tag: Tag,
    changed: Vec<TagField>,
    sync: Option<Vec<(u32, String)>>,
    replace_sync: bool,
}

impl Edit {
    fn build(file: &TaggedFile, values: &TagValues, overwrite: bool, sidecar: bool) -> Self {
        let mut tag = file
            .primary_tag()
            .cloned()
            .unwrap_or_else(|| Tag::new(file.primary_tag_type()));
        let mut changed = Vec::new();
        for (field, key, provider) in [
            (TagField::Title, ItemKey::TrackTitle, &values.title),
            (TagField::Artist, ItemKey::TrackArtist, &values.artist),
            (TagField::Album, ItemKey::AlbumTitle, &values.album),
            (
                TagField::AlbumArtist,
                ItemKey::AlbumArtist,
                &values.album_artist,
            ),
            (TagField::Date, ItemKey::RecordingDate, &values.date),
            (
                TagField::RecordingId,
                ItemKey::MusicBrainzRecordingId,
                &values.recording_id,
            ),
            (
                TagField::ReleaseId,
                ItemKey::MusicBrainzReleaseId,
                &values.release_id,
            ),
        ] {
            let Some(value) = provider.as_deref().filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let existing = if key == ItemKey::RecordingDate {
                local(file, &[key, ItemKey::Year, ItemKey::ReleaseDate])
            } else {
                local(file, &[key])
            };
            if existing.as_deref() == Some(value) || (existing.is_some() && !overwrite) {
                continue;
            }
            // Lofty's ID3 writer maps the recording ID to a MusicBrainz UFID.
            if key == ItemKey::MusicBrainzRecordingId && tag.tag_type() == TagType::Id3v2 {
                tag.insert_unchecked(TagItem::new(key, ItemValue::Text(value.into())));
                changed.push(field);
            } else if tag.insert_text(key, value.into()) {
                changed.push(field);
            }
        }
        for (field, old, value) in [
            (
                TagField::Track,
                tags(file).filter_map(Accessor::track).find(|&n| n > 0),
                values.track,
            ),
            (
                TagField::Disc,
                tags(file).filter_map(Accessor::disk).find(|&n| n > 0),
                values.disc,
            ),
        ] {
            let Some(number) = value.filter(|&n| n > 0) else {
                continue;
            };
            if (overwrite || old.is_none()) && old != Some(number) {
                if field == TagField::Track {
                    tag.set_track(number)
                } else {
                    tag.set_disk(number)
                }
                changed.push(field);
            }
        }
        if let Some(art) = values.artwork.as_ref().filter(|art| !art.data.is_empty()) {
            let front = front_cover(file);
            if (front.is_none() || overwrite) && front.is_none_or(|pic| pic.data() != art.data) {
                if tag.tag_type() == TagType::Mp4Ilst {
                    tag.remove_picture_type(PictureType::Other);
                }
                tag.remove_picture_type(PictureType::CoverFront);
                tag.push_picture(
                    Picture::unchecked(art.data.clone())
                        .mime_type(MimeType::from_str(&art.mime))
                        .pic_type(PictureType::CoverFront)
                        .build(),
                );
                changed.push(TagField::Artwork);
            }
        }
        let mut sync = None;
        let mut replace_sync = false;
        if let Some(lyrics) = values
            .lyrics
            .as_deref()
            .filter(|text| lyrics_have_body(text))
            && (overwrite || !sidecar && !EmbeddedLyrics::read(file).protected())
        {
            let old = local(file, &[ItemKey::Lyrics, ItemKey::UnsyncLyrics]);
            let old_sync = sync_lyrics(&tag);
            let id3 = tag.tag_type() == TagType::Id3v2;
            sync = if id3 { timed_lyrics(lyrics) } else { None };
            let plain = sync.as_ref().map(|lines| {
                lines
                    .iter()
                    .map(|(_, s)| s.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            let value = plain.as_deref().unwrap_or(lyrics);
            if old.as_deref() != Some(value) || old_sync != sync {
                tag.remove_key(ItemKey::Lyrics);
                tag.remove_key(ItemKey::UnsyncLyrics);
                let key = if id3 {
                    ItemKey::UnsyncLyrics
                } else {
                    ItemKey::Lyrics
                };
                if tag.insert_text(key, value.into()) {
                    changed.push(TagField::Lyrics);
                }
                replace_sync = id3;
            }
        }
        Self {
            tag,
            changed,
            sync,
            replace_sync,
        }
    }

    fn save(self, file: &mut File, original: &TaggedFile) -> Result<()> {
        file.rewind()?;
        let options = WriteOptions::default();
        if self.tag.tag_type() == TagType::Id3v2 {
            // Patch native frames so frames with no generic round-trip (including
            // unrecognized TXXX keys) survive other edits.
            let mut native = read_id3(file, original.file_type())?;
            let old = original.primary_tag();
            let changed = |key| {
                old.into_iter()
                    .flat_map(|t| t.get_strings(key))
                    .ne(self.tag.get_strings(key))
            };
            let candidate = Id3v2Tag::from(self.tag.clone());
            for (key, id) in [
                (ItemKey::TrackTitle, "TIT2"),
                (ItemKey::TrackArtist, "TPE1"),
                (ItemKey::AlbumTitle, "TALB"),
                (ItemKey::AlbumArtist, "TPE2"),
                (ItemKey::TrackNumber, "TRCK"),
                (ItemKey::DiscNumber, "TPOS"),
                (ItemKey::RecordingDate, "TDRC"),
                (ItemKey::UnsyncLyrics, "USLT"),
            ] {
                if changed(key) {
                    let id = FrameId::Valid(id.into());
                    native.remove(&id).count();
                    if let Some(frame) = candidate.get(&id) {
                        native.insert(frame.clone());
                    }
                }
            }
            if changed(ItemKey::MusicBrainzReleaseId)
                && let Some(value) = self.tag.get_string(ItemKey::MusicBrainzReleaseId)
            {
                native.insert_user_text("MusicBrainz Album Id".into(), value.to_owned());
            }
            if changed(ItemKey::MusicBrainzRecordingId)
                && let Some(value) = self.tag.get_string(ItemKey::MusicBrainzRecordingId)
            {
                native.insert(Frame::UniqueFileIdentifier(
                    lofty::id3::v2::UniqueFileIdentifierFrame::new(
                        "http://musicbrainz.org",
                        value.as_bytes().to_vec(),
                    ),
                ));
            }
            if old.map_or(&[][..], Tag::pictures) != self.tag.pictures() {
                native.remove_picture_type(PictureType::CoverFront);
                if let Some(front) = self
                    .tag
                    .pictures()
                    .iter()
                    .find(|p| p.pic_type() == PictureType::CoverFront)
                {
                    native.insert_picture(front.clone());
                }
            }
            if self.replace_sync {
                native.remove(&sync_id()).count();
                if let Some(entries) = self.sync {
                    let frame = SynchronizedTextFrame::new(
                        TextEncoding::UTF8,
                        *b"und",
                        TimestampFormat::MS,
                        SyncTextContentType::Lyrics,
                        None,
                        entries,
                    );
                    native.insert(Frame::Binary(BinaryFrame::new(
                        sync_id(),
                        frame.as_bytes(options)?,
                    )));
                }
            }
            file.rewind()?;
            native.save_to(file, options)?;
        } else if self.tag.tag_type() == TagType::VorbisComments {
            use lofty::tag::{MergeTag, SplitTag};
            let comments = read_vorbis(file, original.file_type())?;
            let (remainder, _) = comments.split_tag();
            file.rewind()?;
            remainder.merge_tag(self.tag).save_to(file, options)?;
        } else if self.tag.tag_type() == TagType::Mp4Ilst
            && !self.changed.contains(&TagField::Lyrics)
            && self.tag.get(ItemKey::Lyrics).is_some()
        {
            let key = lofty::mp4::AtomIdent::Fourcc(*b"\xa9lyr");
            let mut native = manual::read_mp4(file)?;
            let mut edited = lofty::mp4::Ilst::from(self.tag);
            edited.remove(&key).count();
            for original in native.remove(&key) {
                edited.insert(original);
            }
            file.rewind()?;
            edited.save_to(file, options)?;
        } else {
            self.tag.save_to(file, options)?;
        }
        Ok(())
    }
}

pub(super) fn change_time(file: &File) -> Result<(i64, i64)> {
    let meta = file.metadata()?;
    Ok((meta.ctime(), meta.ctime_nsec()))
}

pub fn plan(
    root: &Path,
    path: &str,
    expected_identity: &FileIdentity,
    values: &TagValues,
    overwrite: bool,
) -> Result<Plan> {
    plan_inner(root, path, expected_identity, values, overwrite, None, None)
}

pub(crate) fn plan_selected(
    root: &Path,
    path: &str,
    inspected: &Inspection,
    values: &TagValues,
    options: &TaggingOptions,
    assets: Option<&crate::domain::source_cache::AssetKeys>,
) -> Result<Plan> {
    plan_inner(
        root,
        path,
        &inspected.identity,
        values,
        options.overwrite,
        Some((inspected, options)),
        assets,
    )
}

fn plan_inner(
    root: &Path,
    path: &str,
    expected_identity: &FileIdentity,
    values: &TagValues,
    overwrite: bool,
    selection: Option<(&Inspection, &TaggingOptions)>,
    assets: Option<&crate::domain::source_cache::AssetKeys>,
) -> Result<Plan> {
    let (directory, name) =
        open_parent(root, path).context("open parent directory for tag planning")?;
    let guard = if selection.is_some() {
        match activity::try_guard(root, path, Some(expected_identity))? {
            GuardResult::Ready(guard) => Some(guard),
            GuardResult::Busy => return Err(TagBusy::Locked.into()),
            GuardResult::Changed => return Err(TagBusy::Changed.into()),
        }
    } else {
        None
    };
    let source = open_regular_file(&directory, name).context("open audio for tag planning")?;
    if FileIdentity::from_file(&source)? != *expected_identity {
        if selection.is_some() {
            return Err(TagBusy::Changed.into());
        }
        return Ok(Plan::Done(tag_conflict(
            path,
            FileErrorStage::Plan,
            "Audio identity differs from the file inspected for tagging",
        )));
    }
    ensure!(
        values
            .artwork
            .as_ref()
            .is_none_or(|a| a.data.len() <= COVER_BYTES),
        "cover exceeds 5 MiB"
    );
    let timestamp = change_time(&source)?;
    let sidecar_selected = selection.is_some_and(|(file, _)| file.sidecar.is_some());
    let sidecar = (sidecar_selected || !overwrite && values.lyrics.is_some())
        && has_sidecar(&directory, name)?;
    if selection.is_some_and(|(inspected, _)| {
        inspected.time != timestamp
            || inspected.ancestors != directory.ancestors
            || inspected
                .sidecar
                .is_some_and(|previous| previous != sidecar)
    }) {
        return Err(TagBusy::Changed.into());
    }
    let parsed = parse(&source, path).context("parse current audio for tag planning");
    if let Some(guard) = &guard
        && !guard.recheck()?
    {
        return Err(TagBusy::Changed.into());
    }
    let tagged = parsed?;
    let report = selection.map(|(_, options)| {
        Report::new(
            &options.fields,
            &present_fields(
                &tagged,
                sidecar || EmbeddedLyrics::read(&tagged).protected(),
                &options.fields,
            ),
        )
    });
    let done = |status, reason| {
        let mut item =
            result(root, path, expected_identity, status, reason).map_err(tag_read_error)?;
        if let Some(report) = &report {
            report.apply(&mut item);
        }
        Ok(Plan::Done(item))
    };
    let edit = Edit::build(&tagged, values, overwrite, sidecar);
    if edit.changed.is_empty() {
        return done(ItemStatus::Unchanged, None);
    }
    lyrics::ensure_writable(&tagged, edit.changed.contains(&TagField::Lyrics))?;
    let metadata = source.metadata()?;
    if metadata.nlink() != 1 {
        return done(ItemStatus::Skipped, Some("tag_hard_link"));
    }
    if metadata.mode() & 0o222 == 0 {
        return done(ItemStatus::Skipped, Some("tag_read_only"));
    }
    if timestamp != change_time(&source)?
        || FileIdentity::from_file(&open_regular_file(&directory, name)?)? != *expected_identity
    {
        if selection.is_some() {
            return Err(TagBusy::Changed.into());
        }
        anyhow::bail!("music file changed during planning");
    }
    let mut values = values.clone();
    if tagged.primary_tag().map_or(&[][..], Tag::pictures) == edit.tag.pictures() {
        values.artwork = None;
    }
    Ok(Plan::Write(TagIntent {
        path: path.into(),
        ancestors: directory.ancestors,
        source: expected_identity.clone(),
        change_time: timestamp,
        token: uuid::Uuid::new_v4().to_string(),
        assets: assets
            .map(|keys| {
                super::source_assets::AssetProof::planned(keys, &values, tagged.primary_tag_type())
            })
            .unwrap_or_default(),
        values: Box::new(values),
        phase: Phase::Planned,
        overwrite,
        patch: None,
        archive_patch: None,
        report,
        local_sidecar: sidecar_selected.then_some(sidecar),
        inventory: None,
        details: None,
        source_links: Vec::new(),
    }))
}

fn copy_permissions(source: &File, temp: &File) -> Result<()> {
    let metadata = source.metadata()?;
    let created = temp.metadata()?;
    if created.uid() != metadata.uid() || created.gid() != metadata.gid() {
        fs::fchown(
            temp,
            Some(fs::Uid::from_raw(metadata.uid())),
            Some(fs::Gid::from_raw(metadata.gid())),
        )?;
    }
    fs::fchmod(
        temp,
        Mode::from_raw_mode(fs::fstat(source)?.st_mode) & Mode::from_bits_retain(0o7777),
    )?;
    Ok(())
}

#[cfg(target_vendor = "apple")]
fn copy_security(source: &File, temp: &File) -> Result<()> {
    // COPYFILE_STAT would replace the reservation's birth time, which is
    // needed to resume if the process exits before the ready checkpoint.
    ensure!(
        fs::fstat(source)?.st_flags == fs::fstat(temp)?.st_flags,
        "cannot preserve BSD flags"
    );
    let state = fs::copyfile_state_alloc()?;
    // SAFETY: this call owns the live state until fcopyfile returns.
    let copied = unsafe {
        fs::fcopyfile(
            source,
            temp,
            state,
            fs::CopyfileFlags::ACL | fs::CopyfileFlags::XATTR,
        )
    };
    // SAFETY: state was allocated above and is released exactly once.
    unsafe { fs::copyfile_state_free(state) }?;
    copied?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn copy_security(source: &File, temp: &File) -> Result<()> {
    use std::ffi::CStr;
    fn attributes(file: &File) -> Result<Vec<u8>> {
        let len = match fs::flistxattr_query(file) {
            Ok(n) => n,
            Err(Errno::NOTSUP) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut bytes = vec![0; len.max(1)];
        let len = fs::flistxattr(file, bytes.as_mut_slice())?;
        bytes.truncate(len);
        Ok(bytes)
    }
    let existing = attributes(source)?;
    for name in attributes(temp)?.split_inclusive(|b| *b == 0) {
        if !existing
            .split_inclusive(|b| *b == 0)
            .any(|attr| attr == name)
        {
            fs::fremovexattr(temp, CStr::from_bytes_with_nul(name)?)?;
        }
    }
    for raw in existing.split_inclusive(|b| *b == 0) {
        let name = CStr::from_bytes_with_nul(raw)?;
        // Signed executable and integrity attributes cannot be transferred to
        // changed contents. Leave the original intact.
        ensure!(
            !matches!(
                name.to_bytes(),
                b"security.capability" | b"security.ima" | b"security.evm"
            ),
            "unsupported security attribute"
        );
        let mut bytes = vec![0; fs::fgetxattr_query(source, name)?.max(1)];
        let len = fs::fgetxattr(source, name, bytes.as_mut_slice())?;
        // SELinux labels can be inherited but not settable by the service.
        let mut inherited = vec![0; bytes.len()];
        if fs::fgetxattr(temp, name, inherited.as_mut_slice()).ok() != Some(len)
            || inherited[..len] != bytes[..len]
        {
            fs::fsetxattr(temp, name, &bytes[..len], fs::XattrFlags::empty())?;
        }
    }
    Ok(())
}

/// Carry over ownership, mode, ACLs and extended attributes to a staged audio file.
pub(crate) fn preserve_staged_audio_metadata(source: &File, edited: &File) -> Result<()> {
    copy_permissions(source, edited).context("copy source ownership and mode")?;
    copy_security(source, edited).context("copy source security metadata")?;
    let original = source.metadata()?;
    let staged = edited.metadata()?;
    ensure!(
        (original.uid(), original.gid(), original.mode())
            == (staged.uid(), staged.gid(), staged.mode()),
        "cannot preserve music file permissions"
    );
    Ok(())
}

fn stage_provider(
    source: &mut File,
    temp: &mut File,
    intent: &TagIntent,
    sidecar: bool,
) -> Result<Vec<TagField>> {
    let tagged = parse(source, &intent.path)?;
    let edit = Edit::build(&tagged, &intent.values, intent.overwrite, sidecar);
    if edit.changed.is_empty() {
        return Ok(Vec::new());
    }
    lyrics::ensure_writable(&tagged, edit.changed.contains(&TagField::Lyrics))?;
    // Lofty may normalize a representation or drop an unrepresentable value.
    // Compare provider fields on the reread primary tag *before* installation.
    let expected = edit.tag.clone();
    let sync = edit.sync.clone();
    let check_sync = edit.replace_sync;
    let changed = edit.changed.clone();
    source.rewind().context("rewind audio for staging")?;
    std::io::copy(source, temp).context("copy audio into staging file")?;
    edit.save(temp, &tagged).context("save provider tags")?;
    verify_provider(temp, &intent.path, &expected, sync, check_sync).context(TagVerification)?;
    Ok(changed)
}

fn verify_provider(
    temp: &File,
    path: &str,
    expected: &Tag,
    sync: Option<Vec<(u32, String)>>,
    check_sync: bool,
) -> Result<()> {
    let written = parse(temp, path)?;
    let actual = written
        .primary_tag()
        .context("missing staged primary tag")?;
    for key in [
        ItemKey::TrackTitle,
        ItemKey::TrackArtist,
        ItemKey::AlbumTitle,
        ItemKey::AlbumArtist,
        ItemKey::RecordingDate,
        ItemKey::TrackNumber,
        ItemKey::DiscNumber,
        ItemKey::MusicBrainzRecordingId,
        ItemKey::MusicBrainzReleaseId,
    ] {
        ensure!(
            expected.get_strings(key).eq(actual.get_strings(key)),
            "tag did not round-trip: {key:?}"
        );
    }
    let lyrics = |tag: &Tag| {
        [ItemKey::Lyrics, ItemKey::UnsyncLyrics]
            .into_iter()
            .flat_map(|k| tag.get_strings(k))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    ensure!(
        lyrics(expected) == lyrics(actual),
        "lyrics did not round-trip"
    );
    ensure!(
        !check_sync || sync == sync_lyrics(actual),
        "synchronized lyrics did not round-trip"
    );
    ensure!(
        expected.pictures().len() == actual.pictures().len()
            && expected.pictures().iter().all(|p| actual
                .pictures()
                .iter()
                .any(|q| p.data() == q.data()
                    && (actual.tag_type() == TagType::Mp4Ilst || p.pic_type() == q.pic_type()))),
        "pictures did not round-trip"
    );
    Ok(())
}

fn stage(
    source: &mut File,
    temp: &mut File,
    intent: &TagIntent,
    sidecar: bool,
) -> Result<Option<Vec<TagField>>> {
    let changed = match (&intent.patch, &intent.archive_patch) {
        (_, Some(patch)) => manual::stage_archive(source, temp, &intent.path, patch)?,
        (Some(patch), None) => manual::stage(source, temp, &intent.path, patch)?,
        (None, None) => {
            let fields = stage_provider(source, temp, intent, sidecar)?;
            (!fields.is_empty()).then_some(fields)
        }
    };
    if changed.is_none() {
        return Ok(None);
    }
    preserve_staged_audio_metadata(source, temp)?;
    temp.sync_all().context("sync staged audio")?;
    Ok(changed)
}

fn unlink_checked(dir: &PinnedDirectory, name: &str, expected: &FileIdentity) -> Result<()> {
    ensure!(
        &FileIdentity::from_file(&open_regular_file(dir, name)?)? == expected,
        "staging entry changed"
    );
    fs::unlinkat(dir, name, AtFlags::empty())?;
    fs::fsync(dir)?;
    Ok(())
}

fn existing(dir: &PinnedDirectory, name: &str) -> Result<Option<File>> {
    match open_regular_file(dir, name) {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.downcast_ref::<Errno>() == Some(&Errno::NOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

fn would_block(error: Errno) -> bool {
    error == Errno::AGAIN || error == Errno::WOULDBLOCK
}

fn retry_from_source(dir: &PinnedDirectory, temp: &str, intent: &TagIntent) -> Result<Step> {
    let staged = match &intent.phase {
        Phase::Planned => None,
        Phase::Reserved(reservation) => match existing(dir, temp)? {
            Some(file) if reservation.owns(&file)? => {
                Some((FileIdentity::from_file(&file)?, change_time(&file)?))
            }
            _ => None,
        },
        Phase::Ready {
            replacement,
            change_time: time,
            ..
        } => {
            let file =
                open_regular_file(dir, temp).context("reconciling possibly published tags")?;
            ensure!(
                FileIdentity::from_file(&file)? == *replacement && change_time(&file)? == *time,
                "cannot prove tag write has not published"
            );
            Some((replacement.clone(), *time))
        }
        Phase::Retry(_) => unreachable!("retry checkpoint already recorded"),
    };
    let mut retry = intent.clone();
    retry.phase = Phase::Retry(staged);
    retry.values = Box::default();
    Ok(Step::Checkpoint(retry))
}

/// Each checkpoint must be durable before the next call, including on restart.
pub fn advance(root: &Path, intent: &TagIntent) -> Result<Step> {
    advance_write(root, intent, false)
}

#[derive(Debug)]
pub(crate) struct UnpublishedTag;

impl std::fmt::Display for UnpublishedTag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tag write has not been published")
    }
}

impl std::error::Error for UnpublishedTag {}

pub(crate) fn reconcile(root: &Path, intent: &TagIntent) -> Result<Step> {
    advance_write(root, intent, true)
}

fn advance_write(root: &Path, intent: &TagIntent, published_only: bool) -> Result<Step> {
    advance_checked(root, intent, published_only, &|| Ok(()))
}

fn advance_checked(
    root: &Path,
    intent: &TagIntent,
    published_only: bool,
    before_publish: &impl Fn() -> Result<()>,
) -> Result<Step> {
    advance_mode(
        root,
        intent,
        published_only,
        before_publish,
        |dir, temp, name| fs::renameat_with(dir, temp, dir, name, RenameFlags::EXCHANGE),
    )
}

#[cfg(test)]
fn advance_with(
    root: &Path,
    intent: &TagIntent,
    exchange: impl Fn(&PinnedDirectory, &str, &str) -> rustix::io::Result<()>,
) -> Result<Step> {
    advance_mode(root, intent, false, &|| Ok(()), exchange)
}

fn advance_mode(
    root: &Path,
    intent: &TagIntent,
    published_only: bool,
    before_publish: &impl Fn() -> Result<()>,
    exchange: impl Fn(&PinnedDirectory, &str, &str) -> rustix::io::Result<()>,
) -> Result<Step> {
    let (dir, name) =
        open_parent(root, &intent.path).context("open tag file's parent directory")?;
    if let Err(error) = activity::lock_move_directory(&dir) {
        if error.is::<activity::MoveBusy>() {
            return Err(TagBusy::Locked.into());
        }
        if matches!(intent.phase, Phase::Planned) && dir.ancestors == intent.ancestors {
            return Ok(write_failure(
                root,
                intent,
                error.context("lock parent directory for tagging"),
            ));
        }
        return Err(error.context("lock parent directory for tag replay"));
    }
    let current_parent = || -> Result<()> {
        ensure!(
            dir.ancestors == intent.ancestors
                && open_parent(root, &intent.path)?.0.ancestors == intent.ancestors,
            "tag directory changed"
        );
        Ok(())
    };
    current_parent()?;
    let temp_name = format!(".musicdrawer-{}.tmp", uuid::Uuid::parse_str(&intent.token)?);
    if let Phase::Retry(staged) = &intent.phase {
        if let Some((identity, time)) = staged
            && let Some(file) = existing(&dir, &temp_name)?
            && FileIdentity::from_file(&file)? == *identity
            && change_time(&file)? == *time
        {
            unlink_checked(&dir, &temp_name, identity)?;
        }
        fs::fsync(&dir)?;
        return Err(TagBusy::Changed.into());
    }
    let mut exchanged = false;
    let mut validation_failed = false;
    let mut run = || -> Result<Step> {
        let retry = || retry_from_source(&dir, &temp_name, intent);
        let mut source = match open_regular_file(&dir, name) {
            Err(error)
                if !published_only
                    && intent.report.is_some()
                    && error
                        .downcast_ref::<Errno>()
                        .is_some_and(|e| matches!(*e, Errno::LOOP | Errno::NOENT)) =>
            {
                return retry();
            }
            other => other.context("open source audio for tag write")?,
        };
        let source_id = FileIdentity::from_file(&source)?;
        if published_only && intent.output_identity() != Some(&source_id) {
            if source_id == intent.source {
                return Err(UnpublishedTag.into());
            }
            anyhow::bail!("published tag output is not at the original path");
        }
        let conflict = |stage, cause| Step::Done(intent.report_conflict(stage, cause));
        let finished = |id| {
            result(root, &intent.path, id, ItemStatus::Updated, None)
                .map(|item| Step::Done(intent.report(item)))
        };
        if let Phase::Ready { replacement, .. } = &intent.phase
            && source_id == *replacement
        {
            exchanged = true;
            let _published = match activity::try_guard(root, &intent.path, Some(replacement))? {
                GuardResult::Ready(guard) => guard,
                GuardResult::Busy => return Err(TagBusy::Locked.into()),
                GuardResult::Changed => anyhow::bail!("published tag replacement changed"),
            };
            if let Some(old) = existing(&dir, &temp_name)? {
                if FileIdentity::from_file(&old)? != intent.source {
                    anyhow::bail!(
                        "cannot acknowledge published tags: staging entry is not the displaced source"
                    );
                }
                unlink_checked(&dir, &temp_name, &intent.source)?;
            }
            fs::fsync(&dir)?;
            return finished(replacement);
        }
        let source_conflict = if source_id != intent.source {
            Some("Audio identity changed after tag planning")
        } else if source.metadata()?.nlink() != 1 {
            Some("The audio file gained another hard link after tag planning")
        } else if change_time(&source)? != intent.change_time {
            Some("Audio contents or metadata changed after tag planning")
        } else {
            None
        };
        if let Some(cause) = source_conflict {
            if intent.report.is_some() {
                return retry();
            }
            // Only a fully verified, unpublished replacement can be removed here.
            if let Phase::Ready {
                replacement,
                change_time: time,
                ..
            } = &intent.phase
            {
                let staged = open_regular_file(&dir, &temp_name)
                    .context("check unpublished staged tag replacement")?;
                ensure!(
                    FileIdentity::from_file(&staged)? == *replacement
                        && change_time(&staged)? == *time,
                    "cannot prove tag write has not published: staging entry changed"
                );
                unlink_checked(&dir, &temp_name, replacement)?;
            }
            return Ok(conflict(FileErrorStage::Verify, cause));
        }
        let guard = match activity::try_guard(root, &intent.path, Some(&source_id))? {
            GuardResult::Ready(guard) => guard,
            GuardResult::Busy => return Err(TagBusy::Locked.into()),
            GuardResult::Changed => return retry(),
        };
        if let Some(previous) = intent.local_sidecar
            && previous != has_sidecar(&dir, name)?
        {
            return retry();
        }
        let permission = fs::openat(
            &dir,
            name,
            OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .context("open source audio for write permission check")?;
        ensure!(
            FileIdentity::from_file(&permission)? == source_id
                && source.metadata()?.mode() & 0o222 != 0,
            "music file is read-only or replaced"
        );
        let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        match &intent.phase {
            Phase::Planned => {
                // Until the reservation checkpoint commits this name can only contain
                // an empty reservation of ours or a foreign entry. Preserve either
                // and reserve a fresh name on the next iteration.
                let mut next = intent.clone();
                match fs::openat(
                    &dir,
                    temp_name.as_str(),
                    flags | OFlags::CREATE | OFlags::EXCL,
                    Mode::RUSR | Mode::WUSR,
                ) {
                    Err(Errno::EXIST) => next.token = uuid::Uuid::new_v4().to_string(),
                    Err(error) => {
                        return Err(anyhow::Error::from(error).context("reserve tag staging file"));
                    }
                    Ok(fd) => {
                        let temp = File::from(fd);
                        let meta = temp.metadata()?;
                        temp.sync_all().context("sync tag staging reservation")?;
                        fs::fsync(&dir).context("sync parent directory after tag reservation")?;
                        next.phase = Phase::Reserved(Reservation {
                            empty: FileIdentity::from_file(&temp)?,
                            created: meta.created().ok(),
                            device: meta.dev(),
                            inode: meta.ino(),
                        });
                    }
                }
                Ok(Step::Checkpoint(next))
            }
            Phase::Reserved(reservation) => {
                let mut temp = File::from(
                    fs::openat(&dir, temp_name.as_str(), flags, Mode::empty())
                        .context("open reserved tag staging file")?,
                );
                if !reservation.owns(&temp)? {
                    let meta = temp.metadata()?;
                    if reservation.created.is_none()
                        && (meta.dev(), meta.ino(), meta.nlink())
                            == (reservation.device, reservation.inode, 1)
                    {
                        let mut next = intent.clone();
                        next.token = uuid::Uuid::new_v4().to_string();
                        next.phase = Phase::Planned;
                        return Ok(Step::Checkpoint(next));
                    }
                    return Ok(conflict(
                        FileErrorStage::Verify,
                        "Reserved tag staging entry was replaced",
                    ));
                }
                let sidecar = match intent.local_sidecar {
                    Some(sidecar) => sidecar,
                    None => {
                        !intent.overwrite
                            && intent.values.lyrics.is_some()
                            && has_sidecar(&dir, name)?
                    }
                };
                temp.set_len(0).context("clear reserved tag staging file")?;
                let staged = stage(&mut source, &mut temp, intent, sidecar);
                if !guard.recheck()? {
                    return retry();
                }
                let changed = match staged {
                    Ok(Some(changed)) => changed,
                    Ok(None) => {
                        let item =
                            result(root, &intent.path, &source_id, ItemStatus::Unchanged, None)
                                .map_err(tag_read_error)?;
                        unlink_checked(&dir, &temp_name, &FileIdentity::from_file(&temp)?)?;
                        return Ok(Step::Done(intent.report(item)));
                    }
                    Err(error) => {
                        let cleanup = FileIdentity::from_file(&temp)
                            .and_then(|id| unlink_checked(&dir, &temp_name, &id));
                        return Err(match cleanup {
                            Ok(()) => error,
                            Err(cleanup_error) => error.context(format!(
                                "could not remove failed staging file ({})",
                                error_message(&cleanup_error)
                            )),
                        });
                    }
                };
                current_parent()?;
                let replacement = FileIdentity::from_file(&temp)?;
                ensure!(
                    FileIdentity::from_file(&open_regular_file(&dir, &temp_name)?)? == replacement,
                    "staged file replaced"
                );
                let mut next = intent.clone();
                if let Some(report) = &mut next.report {
                    report.apply_updated(changed);
                }
                next.phase = Phase::Ready {
                    replacement,
                    change_time: change_time(&temp)?,
                    sidecar: (!intent.overwrite && intent.values.lyrics.is_some())
                        .then_some(sidecar),
                    lyrics_checked: true,
                };
                next.values = Box::default();
                next.patch = None;
                Ok(Step::Checkpoint(next))
            }
            Phase::Ready {
                replacement,
                change_time: staged_time,
                sidecar,
                ..
            } => {
                let staged = open_regular_file(&dir, &temp_name)
                    .context("open verified tag staging file for exchange")?;
                let staged_conflict = || {
                    current_parent()?;
                    let original = open_regular_file(&dir, name)?;
                    ensure!(
                        FileIdentity::from_file(&original)? == source_id
                            && change_time(&original)? == intent.change_time,
                        "cannot prove tag write has not published: source and staged replacement changed"
                    );
                    Ok(conflict(
                        FileErrorStage::Verify,
                        "Verified tag staging entry changed before exchange",
                    ))
                };
                if FileIdentity::from_file(&staged)? != *replacement
                    || staged.metadata()?.nlink() != 1
                    || change_time(&staged)? != *staged_time
                {
                    return staged_conflict();
                }
                let _replacement_guard = {
                    let staged_path = intent.path.rsplit_once('/').map_or_else(
                        || temp_name.clone(),
                        |(parent, _)| format!("{parent}/{temp_name}"),
                    );
                    match activity::try_guard(root, &staged_path, Some(replacement))? {
                        GuardResult::Ready(guard) if change_time(guard.file())? == *staged_time => {
                            guard
                        }
                        GuardResult::Busy => return Err(TagBusy::Locked.into()),
                        GuardResult::Ready(_) | GuardResult::Changed => {
                            return staged_conflict();
                        }
                    }
                };
                if let Some(was) = sidecar
                    && *was
                        != has_sidecar(&dir, name)
                            .context("recheck lyrics sidecar before tag exchange")?
                {
                    if intent.report.is_some() {
                        return retry();
                    }
                    unlink_checked(&dir, &temp_name, replacement)?;
                    return Ok(conflict(
                        FileErrorStage::Verify,
                        "Lyrics sidecar changed after tag planning",
                    ));
                }
                before_publish().inspect_err(|_| validation_failed = true)?;
                current_parent()?;
                if !guard.recheck()? || change_time(guard.file())? != intent.change_time {
                    return retry();
                }
                let current = existing(&dir, name)?
                    .as_ref()
                    .map(FileIdentity::from_file)
                    .transpose()?;
                if current.as_ref() != Some(&source_id)
                    || change_time(&source)? != intent.change_time
                {
                    if intent.report.is_some() {
                        return retry();
                    }
                    anyhow::bail!("music file changed before exchange");
                }
                let publication = activity::publishing(&intent.path);
                if let Err(error) = exchange(&dir, &temp_name, name) {
                    if error == Errno::BUSY || would_block(error) {
                        return Err(TagBusy::Locked.into());
                    }
                    return Err(
                        anyhow::Error::from(error).context("exchange audio and staged tag file")
                    );
                }
                exchanged = true;
                fs::fsync(&dir).context("sync parent directory after tag exchange")?;
                let installed = FileIdentity::from_file(&open_regular_file(&dir, name)?)
                    .context("identify installed tagged audio")?;
                let displaced = FileIdentity::from_file(&open_regular_file(&dir, &temp_name)?)
                    .context("identify audio displaced by tag exchange")?;
                if installed != *replacement || displaced != source_id {
                    // Exchange keeps even an unexpected occupant alive. Restore it
                    // only while the visible file is still our replacement.
                    if installed == *replacement {
                        exchange(&dir, &temp_name, name)
                            .context("restore audio after raced tag exchange")?;
                        fs::fsync(&dir).context("sync parent directory after restoring audio")?;
                        let staged = open_regular_file(&dir, &temp_name)?;
                        ensure!(
                            FileIdentity::from_file(&staged)? == *replacement
                                && FileIdentity::from_file(&open_regular_file(&dir, name)?)?
                                    == displaced,
                            "music file changed while reverting tag exchange"
                        );
                        if intent.report.is_some() {
                            let mut next = intent.clone();
                            next.phase =
                                Phase::Retry(Some((replacement.clone(), change_time(&staged)?)));
                            return Ok(Step::Checkpoint(next));
                        }
                        unlink_checked(&dir, &temp_name, replacement)?;
                        return Ok(conflict(
                            FileErrorStage::Verify,
                            "Tag exchange displaced unexpected audio; restored that file",
                        ));
                    }
                    anyhow::bail!(
                        "cannot reconcile tag exchange: installed audio no longer matches staged replacement"
                    );
                }
                current_parent()?;
                if let Ok(stat) = fs::fstat(&staged)
                    && _replacement_guard
                        .stamp()
                        .same_after_move(&activity::EntryStamp::of(&stat))
                {
                    publication.confirm(
                        Some(guard.stamp().clone()),
                        Some(activity::EntryStamp::of(&stat)),
                    );
                }
                unlink_checked(&dir, &temp_name, &source_id)?;
                finished(replacement)
            }
            Phase::Retry(_) => unreachable!("retry handled before opening the source"),
        }
    };
    match run() {
        Ok(step) => Ok(step),
        Err(error) if published_only || exchanged || validation_failed => Err(error),
        Err(error) if error.downcast_ref::<TagBusy>() == Some(&TagBusy::Changed) => {
            retry_from_source(&dir, &temp_name, intent)
        }
        Err(error) if error.is::<TagBusy>() => Err(error),
        Err(error) => {
            // A codec, ACL, disk capacity, or unsupported-exchange error before
            // installation is terminal once the unchanged source is verified.
            let cleanup = || -> Result<()> {
                current_parent()?;
                let unchanged = open_regular_file(&dir, name)?;
                ensure!(
                    FileIdentity::from_file(&unchanged)? == intent.source
                        && change_time(&unchanged)? == intent.change_time,
                    "audio no longer matches the original"
                );
                if !matches!(intent.phase, Phase::Planned)
                    && let Some(staged) = existing(&dir, &temp_name)?
                {
                    let id = FileIdentity::from_file(&staged)?;
                    let ours = match &intent.phase {
                        Phase::Reserved(reservation) => reservation.owns(&staged)?,
                        Phase::Ready {
                            replacement,
                            change_time: timestamp,
                            ..
                        } => id == *replacement && change_time(&staged)? == *timestamp,
                        Phase::Planned => false,
                        Phase::Retry(_) => unreachable!("retry handled before opening the source"),
                    };
                    ensure!(ours, "staging entry no longer belongs to this tag write");
                    unlink_checked(&dir, &temp_name, &id)?;
                }
                Ok(())
            };
            if let Err(cleanup_error) = cleanup() {
                return Err(error.context(format!(
                    "cannot safely finish failed tag write ({})",
                    error_message(&cleanup_error)
                )));
            }
            Ok(write_failure(root, intent, error))
        }
    }
}

fn write_failure(root: &Path, intent: &TagIntent, error: anyhow::Error) -> Step {
    let reason = failure_reason(&error);
    let stage = if error.is::<TagVerification>() {
        FileErrorStage::Verify
    } else {
        FileErrorStage::Write
    };
    let message = error_message(&error.context(format!("tag audio {:?}", intent.path)));
    let item = result(
        root,
        &intent.path,
        &intent.source,
        ItemStatus::Failed,
        Some(reason),
    )
    .unwrap_or_else(|_| JobItem::failed(intent.path.clone(), reason));
    Step::Done(intent.report(item).with_file_error(stage, message))
}

fn tag_conflict(path: &str, stage: FileErrorStage, cause: &str) -> JobItem {
    JobItem::failed(path.into(), "tag_conflict").with_file_error(
        stage,
        error_message(&anyhow::anyhow!("{cause} for {path:?}")),
    )
}

impl TagIntent {
    fn report_conflict(&self, stage: FileErrorStage, cause: &str) -> JobItem {
        let message = error_message(&anyhow::anyhow!("{cause} for {:?}", self.path));
        self.failure("tag_conflict", stage, message)
    }
}

fn failure_reason(error: &anyhow::Error) -> &'static str {
    if error
        .downcast_ref::<Errno>()
        .is_some_and(|e| *e == Errno::NOTSUP || *e == Errno::OPNOTSUPP || *e == Errno::NOSYS)
    {
        "tag_fs_unsupported"
    } else {
        "tag_failed"
    }
}

#[cfg(test)]
mod tests;
