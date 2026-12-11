use std::fmt::Write as _;

use lofty::id3::v2::{
    TextInformationFrame, TimestampFrame, UniqueFileIdentifierFrame, UnsynchronizedTextFrame,
};
use lofty::mp4::{Atom, AtomData, AtomIdent, Ilst, Mp4File};
use lofty::ogg::VorbisComments;
use lofty::picture::PictureInformation;
use lofty::tag::items::Timestamp;

use super::*;
use crate::domain::refinement::{
    EditField, EditableTags, RefinementFile, RevisionChanged, TagPatch,
};
use crate::{domain::tagging::Artwork, infrastructure::discovery::physical_identity};

const MUSICBRAINZ_OWNER: &str = "http://musicbrainz.org";
const LYRICS: &[ItemKey] = &[ItemKey::Lyrics, ItemKey::UnsyncLyrics];
const DATE: &[ItemKey] = &[ItemKey::RecordingDate, ItemKey::Year, ItemKey::ReleaseDate];

struct Input<'a> {
    root: &'a Path,
    path: &'a str,
    directory: PinnedDirectory,
    source: File,
    identity: FileIdentity,
    time: (i64, i64),
}

impl<'a> Input<'a> {
    fn open(root: &'a Path, path: &'a str) -> Result<Self> {
        let (directory, name) = open_parent(root, path)?;
        let source = open_regular_file(&directory, name)?;
        let identity = FileIdentity::from_file(&source)?;
        let time = change_time(&source)?;
        Ok(Self {
            root,
            path,
            directory,
            source,
            identity,
            time,
        })
    }

    fn check(&self) -> Result<()> {
        let (parent, name) = open_parent(self.root, self.path).map_err(stale_path)?;
        let current = open_regular_file(&parent, name).map_err(stale_path)?;
        ensure!(
            parent.ancestors == self.directory.ancestors
                && self.identity == FileIdentity::from_file(&current)?
                && self.time == change_time(&current)?
                && self.identity == FileIdentity::from_file(&self.source)?
                && self.time == change_time(&self.source)?,
            RevisionChanged
        );
        Ok(())
    }

    fn revision(&self) -> Result<String> {
        let stamp = serde_json::to_vec(&(
            self.path,
            &self.directory.ancestors,
            &self.identity,
            self.time,
        ))?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"musicdrawer-refinement-v1\0");
        hasher.update(&(stamp.len() as u64).to_le_bytes());
        hasher.update(&stamp);
        let mut file = &self.source;
        file.rewind()?;
        hasher.update_reader(file)?;
        self.check()?;
        Ok(hasher.finalize().to_hex().to_string())
    }

    fn open_inventory(root: &'a Path, path: &'a str, expected: &str) -> Result<Self> {
        let input = Self::open(root, path)?;
        ensure!(
            physical_identity(&input.source, &input.identity)? == expected,
            RevisionChanged
        );
        input.check()?;
        Ok(input)
    }

    fn tagged(&self) -> Result<TaggedFile> {
        let file = parse(&self.source, self.path);
        self.check()?;
        file
    }

    fn open_at_revision(root: &'a Path, path: &'a str, revision: &str) -> Result<Self> {
        let input = Self::open(root, path).map_err(stale_path)?;
        ensure!(input.revision()? == revision, RevisionChanged);
        Ok(input)
    }
}

fn stale_path(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<Errno>() {
        Some(&Errno::NOENT | &Errno::NOTDIR | &Errno::LOOP) | None => RevisionChanged.into(),
        _ => error,
    }
}

pub(in crate::infrastructure::audio) fn cover(file: &TaggedFile) -> Option<(&'static str, &[u8])> {
    let pictures = tags(file).flat_map(Tag::pictures);
    pictures
        .clone()
        .filter(|picture| picture.pic_type() == PictureType::CoverFront)
        .chain(pictures.filter(|picture| {
            matches!(
                picture.pic_type(),
                PictureType::CoverBack | PictureType::Other
            )
        }))
        .find_map(|picture| {
            let bytes = picture.data();
            if bytes.len() > COVER_BYTES {
                return None;
            }
            let mime = match picture.mime_type() {
                Some(MimeType::Png) => {
                    let dimensions = PictureInformation::from_png(bytes).ok()?;
                    if dimensions.width == 0
                        || dimensions.height == 0
                        || !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
                        || !bytes.ends_with(b"\0\0\0\0IEND\xae\x42\x60\x82")
                    {
                        return None;
                    }
                    "image/png"
                }
                Some(MimeType::Jpeg) if jpeg_frame(bytes).is_some() => "image/jpeg",
                _ => return None,
            };
            Some((mime, bytes))
        })
}

fn jpeg_frame(bytes: &[u8]) -> Option<()> {
    let mut rest = bytes.strip_prefix(b"\xff\xd8")?.strip_suffix(b"\xff\xd9")?;
    while let Some(markers) = rest.strip_prefix(b"\xff") {
        let offset = markers.iter().position(|&byte| byte != 0xff)?;
        let (&marker, data) = markers[offset..].split_first()?;
        let (size, _) = data.split_first_chunk::<2>()?;
        let length = usize::from(u16::from_be_bytes(*size));
        let segment = data.get(2..length)?;
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            let &[_, h1, h2, w1, w2, components] = segment.first_chunk::<6>()?;
            return (u16::from_be_bytes([h1, h2]) != 0
                && u16::from_be_bytes([w1, w2]) != 0
                && components != 0
                && segment.len() == 6 + 3 * usize::from(components))
            .then_some(());
        }
        if marker == 0xda {
            return None;
        }
        rest = &data[length..];
    }
    None
}

fn lyrics(file: &TaggedFile) -> Option<String> {
    tags(file).find_map(|tag| {
        if let Some(text) = LYRICS.iter().find_map(|key| tag.get_strings(*key).next()) {
            return Some(text.to_owned());
        }
        if tag.tag_type() != TagType::Id3v2 || !tag.has_format_specific_items() {
            return None;
        }
        let native = Id3v2Tag::from(tag.clone());
        let Frame::Binary(frame) = native.get(&sync_id())? else {
            return None;
        };
        let timed = SynchronizedTextFrame::parse(&frame.data, frame.flags()).ok()?;
        if timed.timestamp_format != TimestampFormat::MS || timed.content.is_empty() {
            return None;
        }
        let mut text = String::new();
        for (ms, line) in timed.content {
            if !text.is_empty() {
                text.push('\n');
            }
            let _ = write!(
                text,
                "[{:02}:{:02}.{:03}]{line}",
                ms / 60_000,
                ms / 1000 % 60,
                ms % 1000
            );
        }
        Some(text)
    })
}

fn editable_tags(file: &TaggedFile) -> EditableTags {
    EditableTags {
        title: local(file, &[ItemKey::TrackTitle]),
        artist: local(file, &[ItemKey::TrackArtist, ItemKey::TrackArtists]),
        album: local(file, &[ItemKey::AlbumTitle]),
        album_artist: local(file, &[ItemKey::AlbumArtist, ItemKey::AlbumArtists]),
        date: local(file, DATE),
        recording_id: local(file, &[ItemKey::MusicBrainzRecordingId]),
        release_id: local(file, &[ItemKey::MusicBrainzReleaseId]),
        lyrics: lyrics(file),
        track: tags(file).filter_map(Accessor::track).find(|&n| n != 0),
        disc: tags(file).filter_map(Accessor::disk).find(|&n| n != 0),
    }
}

fn inspect(input: Input<'_>) -> Result<RefinementFile> {
    let revision = input.revision()?;
    let file = input.tagged()?;
    let snapshot = RefinementFile {
        path: input.path.into(),
        revision,
        lyrics_bytes: super::super::media_snapshot(&file, None).lyrics_bytes,
        has_cover: cover(&file).is_some(),
        tags: editable_tags(&file),
    };
    input.check()?;
    Ok(snapshot)
}

pub fn inspect_edit(root: &Path, path: &str) -> Result<RefinementFile> {
    inspect(Input::open(root, path)?)
}

pub(crate) fn inspect_inventory_edit(
    root: &Path,
    path: &str,
    identity: &str,
) -> Result<RefinementFile> {
    inspect(Input::open_inventory(root, path, identity)?)
}

fn input_cover(input: Input<'_>) -> Result<Option<Artwork>> {
    let file = input.tagged()?;
    Ok(cover(&file).map(|(mime, data)| Artwork {
        mime: mime.into(),
        data: data.to_vec(),
    }))
}

pub fn read_cover(root: &Path, path: &str, revision: &str) -> Result<Option<Artwork>> {
    input_cover(Input::open_at_revision(root, path, revision)?)
}

pub(crate) fn read_inventory_cover(
    root: &Path,
    path: &str,
    identity: &str,
    revision: &str,
) -> Result<Option<Artwork>> {
    let input = Input::open_inventory(root, path, identity)?;
    ensure!(input.revision()? == revision, RevisionChanged);
    input_cover(input)
}

pub(crate) struct EditPrecondition {
    pub signature: String,
    pub replaced: Vec<EditField>,
}

pub(crate) fn inspect_edit_precondition(
    root: &Path,
    path: &str,
    identity: &str,
    revision: Option<&str>,
    patch: Option<&TagPatch>,
) -> Result<Option<EditPrecondition>> {
    let input = Input::open_inventory(root, path, identity)?;
    if let Some(revision) = revision {
        ensure!(input.revision()? == revision, RevisionChanged);
    }
    let Some(patch) = patch else { return Ok(None) };
    let file = input.tagged()?;
    let read = editable_tags(&file);
    let replaced = EditField::ALL
        .into_iter()
        .filter(|&field| {
            patch.touches(field)
                && field.supplied_by(&read)
                && read.select(|selected| selected == field)
                    != patch.set.select(|selected| selected == field)
        })
        .collect();
    let signature = edit_signature(&file, patch, &read)?;
    input.check()?;
    Ok(Some(EditPrecondition {
        signature,
        replaced,
    }))
}

pub fn plan_edit(root: &Path, path: &str, revision: &str, patch: &TagPatch) -> Result<Plan> {
    let input = Input::open_at_revision(root, path, revision)?;
    let tagged = input.tagged()?;
    plan_from_input(input, &tagged, patch, None)
}

pub(crate) fn plan_inventory_edit(
    root: &Path,
    path: &str,
    identity: &str,
    expected: &str,
    patch: &TagPatch,
) -> Result<Plan> {
    let input = Input::open_inventory(root, path, identity).map_err(stale_path)?;
    let tagged = input.tagged()?;
    let actual = edit_signature(&tagged, patch, &editable_tags(&tagged))?;
    input.check()?;
    ensure!(actual == expected, RevisionChanged);
    plan_from_input(input, &tagged, patch, Some(Report::new(&[], &[])))
}

fn plan_from_input(
    input: Input<'_>,
    tagged: &TaggedFile,
    patch: &TagPatch,
    report: Option<Report>,
) -> Result<Plan> {
    let edit = ManualEdit::build(&input.source, tagged, patch);
    // Revalidate even when preparation refuses a representation.
    input.check()?;
    let changed = edit?.is_some();
    let metadata = input.source.metadata()?;
    let status = if !changed {
        Some((ItemStatus::Unchanged, None))
    } else if metadata.nlink() != 1 {
        Some((ItemStatus::Skipped, Some("tag_hard_link")))
    } else if metadata.mode() & 0o222 == 0 {
        Some((ItemStatus::Skipped, Some("tag_read_only")))
    } else {
        None
    };
    if let Some((status, reason)) = status {
        let item = result(input.root, input.path, &input.identity, status, reason);
        input.check()?;
        return item.map(Plan::Done);
    }
    input.check()?;
    Ok(Plan::Write(TagIntent {
        path: input.path.into(),
        ancestors: input.directory.ancestors,
        source: input.identity,
        change_time: input.time,
        token: uuid::Uuid::new_v4().to_string(),
        values: Box::default(),
        phase: Phase::Planned,
        overwrite: true,
        patch: Some(Box::new(patch.clone())),
        report,
        local_sidecar: None,
        inventory: None,
    }))
}

// Each change applies to one editable field. Existing alternate spellings in the
// native tag belong to that field too. Other frames/comments/atoms are untouched.
struct Change {
    field: EditField,
    value: Option<String>,
}

impl Change {
    fn keys(&self) -> &'static [ItemKey] {
        match self.field {
            EditField::Title => &[ItemKey::TrackTitle],
            EditField::Artist => &[ItemKey::TrackArtist, ItemKey::TrackArtists],
            EditField::Album => &[ItemKey::AlbumTitle],
            EditField::AlbumArtist => &[ItemKey::AlbumArtist, ItemKey::AlbumArtists],
            EditField::Date => DATE,
            EditField::RecordingId => &[ItemKey::MusicBrainzRecordingId],
            EditField::ReleaseId => &[ItemKey::MusicBrainzReleaseId],
            EditField::Lyrics => LYRICS,
            EditField::Track => &[ItemKey::TrackNumber],
            EditField::Disc => &[ItemKey::DiscNumber],
        }
    }

    fn numeric(&self) -> bool {
        matches!(self.field, EditField::Track | EditField::Disc)
    }

    fn matches_key(&self, tag: TagType, key: &str) -> bool {
        if ItemKey::from_key(tag, key).is_some_and(|item| self.keys().contains(&item)) {
            return true;
        }
        let aliases: &[&str] = match self.field {
            EditField::AlbumArtist => &["ALBUM_ARTIST"],
            EditField::Date => &["YEAR", "DATE", "RELEASEDATE", "TYER", "TDAT", "TIME"],
            EditField::RecordingId => &["MUSICBRAINZ_TRACKID", "MusicBrainz Track Id"],
            EditField::ReleaseId => &["MUSICBRAINZ_ALBUMID", "MusicBrainz Album Id"],
            EditField::Lyrics => &["LYRICS", "UNSYNCEDLYRICS", "SYNCEDLYRICS", "USLT", "SYLT"],
            _ => &[],
        };
        aliases.iter().any(|alias| key.eq_ignore_ascii_case(alias))
    }

    fn present(&self, tag: &Tag) -> bool {
        let numeric = self.numeric();
        let has_value = |value: &str| !numeric || value.split(['/', '\0']).next() != Some("0");
        if tag.items().any(|item| {
            self.keys().contains(&item.key())
                && match item.value() {
                    ItemValue::Text(value) => has_value(value),
                    _ => true,
                }
        }) {
            return true;
        }
        tag.tag_type() == TagType::Id3v2
            && Id3v2Tag::from(tag.clone()).into_iter().any(|frame| {
                // Numeric pairs can keep the total with a zero numerator.
                self.matches_frame(&frame)
                    && match frame {
                        Frame::Text(frame) => has_value(&frame.value),
                        _ => true,
                    }
            })
    }

    fn matches_frame(&self, frame: &Frame<'_>) -> bool {
        match frame {
            Frame::UserText(text) => self.matches_key(TagType::Id3v2, &text.description),
            Frame::UniqueFileIdentifier(ufid) => {
                matches!(self.field, EditField::RecordingId)
                    && ufid.owner.eq_ignore_ascii_case(MUSICBRAINZ_OWNER)
            }
            _ => self.matches_key(TagType::Id3v2, frame.id_str()),
        }
    }

    fn apply_id3(&self, tag: &mut Id3v2Tag) -> Result<()> {
        let total = if self.numeric() {
            let id = self.keys()[0]
                .map_key(TagType::Id3v2)
                .context("missing ID3 position mapping")?;
            let mut totals = (&*tag)
                .into_iter()
                .filter(|f| f.id_str() == id)
                .map(|frame| {
                    let Frame::Text(text) = frame else {
                        anyhow::bail!("unsupported ID3 position")
                    };
                    let mut parts = text.value.split(['/', '\0']);
                    let total = parts.nth(1);
                    ensure!(parts.next().is_none(), "unsupported ID3 position");
                    Ok(total)
                });
            let total = totals.next().transpose()?.flatten();
            for other in totals {
                ensure!(other? == total, "multiple ID3 position totals");
            }
            total.map(str::to_owned)
        } else {
            None
        };
        tag.retain(|frame| !self.matches_frame(frame));
        let value = match (&self.value, total) {
            (value, Some(total)) => format!("{}/{total}", value.as_deref().unwrap_or("0")),
            (Some(value), None) => value.clone(),
            (None, None) => return Ok(()),
        };
        let frame = match self.field {
            EditField::RecordingId => Frame::UniqueFileIdentifier(UniqueFileIdentifierFrame::new(
                MUSICBRAINZ_OWNER,
                value.into_bytes(),
            )),
            EditField::ReleaseId => {
                tag.insert_user_text("MusicBrainz Album Id".into(), value);
                return Ok(());
            }
            EditField::Date => Frame::Timestamp(TimestampFrame::new(
                FrameId::Valid("TDRC".into()),
                TextEncoding::UTF8,
                value.parse::<Timestamp>()?,
            )),
            EditField::Lyrics => Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
                TextEncoding::UTF8,
                *b"und",
                "",
                value,
            )),
            _ => Frame::Text(TextInformationFrame::new(
                FrameId::Valid(
                    self.keys()[0]
                        .map_key(TagType::Id3v2)
                        .context("missing ID3 text mapping")?
                        .into(),
                ),
                TextEncoding::UTF8,
                value,
            )),
        };
        tag.insert(frame);
        Ok(())
    }

    fn apply_vorbis(&self, tag: &mut VorbisComments) -> Result<()> {
        let key = self.keys()[0]
            .map_key(TagType::VorbisComments)
            .context("missing Vorbis mapping")?;
        for (name, value) in tag.take_items() {
            if !self.matches_key(TagType::VorbisComments, &name) {
                let count = tag.items().len();
                tag.push(name, value);
                ensure!(
                    tag.items().len() == count + 1,
                    "cannot preserve Vorbis comment"
                );
            } else if self.numeric()
                && let Some((_, total)) = value.split_once('/')
            {
                // Preserve each combined total as a separate total comment.
                let total_key = if matches!(self.field, EditField::Track) {
                    "TRACKTOTAL"
                } else {
                    "DISCTOTAL"
                };
                tag.push(total_key.into(), total.into());
            }
        }
        if let Some(value) = &self.value {
            tag.push(key.into(), value.clone());
        }
        Ok(())
    }

    fn apply_mp4(&self, tag: &mut Ilst) -> Result<()> {
        let ident = AtomIdent::try_from(&self.keys()[0]).context("missing MP4 mapping")?;
        if self.numeric() {
            let number = self.value.as_deref().unwrap_or("0").parse::<u16>()?;
            let mut data = Vec::new();
            for atom in (&*tag).into_iter().filter(|atom| atom.ident() == &ident) {
                for entry in atom.data() {
                    let AtomData::Unknown { data: bytes, code } = entry else {
                        anyhow::bail!("unsupported MP4 position");
                    };
                    ensure!(bytes.len() >= 6, "unsupported MP4 position");
                    let mut bytes = bytes.clone();
                    bytes[2..4].copy_from_slice(&number.to_be_bytes());
                    // Remove a clear with no total if the atom has only its usual zero padding.
                    if number != 0 || bytes.iter().any(|&byte| byte != 0) {
                        data.push(AtomData::Unknown {
                            data: bytes,
                            code: *code,
                        });
                    }
                }
            }
            if data.is_empty() && number != 0 {
                if matches!(self.field, EditField::Track) {
                    tag.set_track(u32::from(number));
                } else {
                    tag.set_disk(u32::from(number));
                }
                return Ok(());
            }
            tag.retain(|atom| atom.ident() != &ident);
            if let Some(atom) = Atom::from_collection(ident, data) {
                tag.insert(atom);
            }
        } else {
            tag.retain(|atom| {
                let matches = match atom.ident() {
                    AtomIdent::Freeform { name, .. } => self.matches_key(TagType::Mp4Ilst, name),
                    _ => false,
                };
                !matches
                    && !self
                        .keys()
                        .iter()
                        .filter_map(|key| AtomIdent::try_from(key).ok())
                        .any(|key| &key == atom.ident())
            });
            if let Some(value) = &self.value {
                tag.insert(Atom::new(ident, AtomData::UTF8(value.clone())));
            }
        }
        Ok(())
    }
}

fn changes(patch: &TagPatch) -> Vec<Change> {
    let set = &patch.set;
    [
        (EditField::Title, set.title.clone()),
        (EditField::Artist, set.artist.clone()),
        (EditField::Album, set.album.clone()),
        (EditField::AlbumArtist, set.album_artist.clone()),
        (EditField::Date, set.date.clone()),
        (EditField::RecordingId, set.recording_id.clone()),
        (EditField::ReleaseId, set.release_id.clone()),
        (EditField::Lyrics, set.lyrics.clone()),
        (EditField::Track, set.track.map(|number| number.to_string())),
        (EditField::Disc, set.disc.map(|number| number.to_string())),
    ]
    .into_iter()
    .filter_map(|(field, value)| {
        (patch.clear.contains(&field) || value.is_some()).then_some(Change { field, value })
    })
    .collect()
}

// Keep the exact original values from every parsed tag carrying the field.
fn field_signature(
    file: &TaggedFile,
    field: EditField,
    read: &EditableTags,
) -> Result<blake3::Hash> {
    let target = Change { field, value: None };
    let mut hash = blake3::Hasher::new();
    hash.update(&serde_json::to_vec(
        &read.select(|selected| selected == field),
    )?);
    for tag in tags(file) {
        for item in tag
            .items()
            .filter(|item| target.keys().contains(&item.key()))
        {
            if target.numeric() {
                // The other half of a track/disc pair is a total, not a position.
                if let Some(value) = item
                    .value()
                    .text()
                    .and_then(|value| value.split(['/', '\0']).next())
                    .and_then(|value| value.parse::<u32>().ok())
                    .filter(|value| *value != 0)
                {
                    hash.update(&value.to_le_bytes());
                }
                continue;
            }
            let value = match item.value() {
                ItemValue::Text(value) => (0, value.as_bytes()),
                ItemValue::Locator(value) => (1, value.as_bytes()),
                ItemValue::Binary(value) => (2, value.as_slice()),
            };
            let entry = serde_json::to_vec(&(item.lang(), item.description(), value.0))?;
            hash.update(&(entry.len() as u64).to_le_bytes());
            hash.update(&entry);
            hash.update(&(value.1.len() as u64).to_le_bytes());
            hash.update(value.1);
        }
        if field == EditField::Lyrics
            && tag.tag_type() == TagType::Id3v2
            && tag.has_format_specific_items()
            && let Some(Frame::Binary(frame)) = Id3v2Tag::from(tag.clone()).get(&sync_id())
        {
            hash.update(&(frame.data.len() as u64).to_le_bytes());
            hash.update(&frame.data);
        }
    }
    Ok(hash.finalize())
}

fn edit_signature(file: &TaggedFile, patch: &TagPatch, read: &EditableTags) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    for field in EditField::ALL
        .into_iter()
        .filter(|&field| patch.touches(field))
    {
        hash.update(field_signature(file, field, read)?.as_bytes());
    }
    Ok(hash.finalize().to_hex().to_string())
}

fn tag_field(field: EditField) -> TagField {
    match field {
        EditField::Title => TagField::Title,
        EditField::Artist => TagField::Artist,
        EditField::Album => TagField::Album,
        EditField::AlbumArtist => TagField::AlbumArtist,
        EditField::Date => TagField::Date,
        EditField::RecordingId => TagField::RecordingId,
        EditField::ReleaseId => TagField::ReleaseId,
        EditField::Lyrics => TagField::Lyrics,
        EditField::Track => TagField::Track,
        EditField::Disc => TagField::Disc,
    }
}

enum ManualEdit {
    Id3(Id3v2Tag),
    Vorbis(VorbisComments),
    Mp4(Ilst),
}

fn id3_bytes(tag: &Id3v2Tag) -> Result<Vec<u8>> {
    // The frame equality operators can compare only an identifier. Serialization
    // also compares the frame payload, flags, ordering and repeated frames.
    let mut bytes = Vec::new();
    tag.dump_to(&mut bytes, WriteOptions::default())?;
    Ok(bytes)
}

fn read_mp4(file: &File) -> Result<Ilst> {
    let mut file = file;
    file.rewind()?;
    let opts = ParseOptions::new().parsing_mode(ParsingMode::Strict);
    Ok(Mp4File::read_from(&mut file, opts)?
        .remove_ilst()
        .unwrap_or_default())
}

impl ManualEdit {
    fn build(source: &File, original: &TaggedFile, patch: &TagPatch) -> Result<Option<Self>> {
        ensure!(patch.valid(), "invalid tag patch");
        let changes = changes(patch);
        for change in &changes {
            if change.value.is_none() {
                ensure!(
                    !tags(original)
                        .filter(|tag| tag.tag_type() != original.primary_tag_type())
                        .any(|tag| change.present(tag)),
                    "tag clear is unsupported with a matching secondary tag"
                );
            }
        }
        let edit = match original.primary_tag_type() {
            TagType::Id3v2 => {
                let mut tag = read_id3(source, original.file_type())?;
                let before = id3_bytes(&tag)?;
                for change in changes {
                    change.apply_id3(&mut tag)?;
                }
                (before != id3_bytes(&tag)?).then_some(Self::Id3(tag))
            }
            TagType::VorbisComments => {
                let mut tag = read_vorbis(source, original.file_type())?;
                let before = tag.clone();
                for change in changes {
                    change.apply_vorbis(&mut tag)?;
                }
                (before != tag).then_some(Self::Vorbis(tag))
            }
            TagType::Mp4Ilst => {
                let mut tag = read_mp4(source)?;
                let before = tag.clone();
                for change in changes {
                    change.apply_mp4(&mut tag)?;
                }
                (before != tag).then_some(Self::Mp4(tag))
            }
            _ => anyhow::bail!("manual tagging unsupported for this container"),
        };
        if edit.is_none() {
            verify_changes(original, patch)?;
        }
        Ok(edit)
    }

    fn save_and_verify(self, temp: &mut File, kind: FileType) -> Result<()> {
        let options = WriteOptions::default();
        temp.rewind()?;
        let matches = match self {
            Self::Id3(tag) => {
                tag.save_to(temp, options)?;
                id3_bytes(&tag)? == id3_bytes(&read_id3(temp, kind)?)?
            }
            Self::Vorbis(tag) => {
                tag.save_to(temp, options)?;
                tag == read_vorbis(temp, kind)?
            }
            Self::Mp4(tag) => {
                tag.save_to(temp, options)?;
                tag == read_mp4(temp)?
            }
        };
        ensure!(matches, "native metadata did not round-trip");
        Ok(())
    }
}

pub(super) fn stage(
    source: &mut File,
    temp: &mut File,
    path: &str,
    patch: &TagPatch,
) -> Result<Option<Vec<TagField>>> {
    let original = parse(source, path)?;
    let Some(edit) = ManualEdit::build(source, &original, patch)? else {
        return Ok(None);
    };
    source.rewind()?;
    std::io::copy(source, temp)?;
    edit.save_and_verify(temp, original.file_type())?;
    let written = parse(temp, path)?;
    let before = tags(&original).filter(|tag| tag.tag_type() != original.primary_tag_type());
    let after = tags(&written).filter(|tag| tag.tag_type() != written.primary_tag_type());
    ensure!(
        before.clone().count() == after.clone().count()
            && before.zip(after).all(|(a, b)| a.tag_type() == b.tag_type()
                && a.items().eq(b.items())
                && a.pictures() == b.pictures()),
        "secondary metadata did not round-trip"
    );
    verify_changes(&written, patch)?;
    let original_tags = editable_tags(&original);
    let written_tags = editable_tags(&written);
    let mut changed = Vec::new();
    for field in EditField::ALL
        .into_iter()
        .filter(|&field| patch.touches(field))
    {
        if field_signature(&original, field, &original_tags)?
            != field_signature(&written, field, &written_tags)?
        {
            changed.push(tag_field(field));
        }
    }
    Ok(Some(changed))
}

fn verify_changes(written: &TaggedFile, patch: &TagPatch) -> Result<()> {
    for change in changes(patch) {
        if let Some(expected) = &change.value {
            let actual = match change.field {
                EditField::Track => tags(written)
                    .find_map(Accessor::track)
                    .map(|n| n.to_string()),
                EditField::Disc => tags(written)
                    .find_map(Accessor::disk)
                    .map(|n| n.to_string()),
                EditField::Lyrics => lyrics(written),
                _ => local(written, change.keys()),
            };
            ensure!(
                actual.as_ref() == Some(expected),
                "manual tag value did not round-trip"
            );
        } else {
            ensure!(
                !tags(written).any(|tag| change.present(tag)),
                "manual tag clear did not round-trip"
            );
        }
    }
    Ok(())
}
