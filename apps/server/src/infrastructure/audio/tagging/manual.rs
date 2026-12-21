use lofty::id3::v2::{
    TextInformationFrame, TimestampFrame, UniqueFileIdentifierFrame, UnsynchronizedTextFrame,
};
use lofty::mp4::{Atom, AtomData, AtomIdent, Ilst, Mp4File};
use lofty::ogg::VorbisComments;
use lofty::picture::PictureInformation;
use lofty::tag::items::Timestamp;

use super::*;
use crate::domain::lyrics::search::{LyricCandidate, LyricSearch, select};
use crate::domain::refinement::{
    EditField, EditableTags, RefinementFile, RevisionChanged, TagPatch,
};
use crate::{domain::tagging::Artwork, infrastructure::discovery::physical_identity};

mod artwork;
mod sidecars;
mod versions;
use artwork::CoverChange;

const MUSICBRAINZ_OWNER: &str = "http://musicbrainz.org";
const LYRICS: &[ItemKey] = &[ItemKey::Lyrics, ItemKey::UnsyncLyrics];
const DATE: &[ItemKey] = &[ItemKey::RecordingDate, ItemKey::Year, ItemKey::ReleaseDate];
const EDIT_SIGNATURE_VERSION: &str = "native-v1:";

#[derive(Debug)]
pub(crate) struct InvalidLyricEdit;

impl std::fmt::Display for InvalidLyricEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid lyric version or conflicting language and type")
    }
}

impl std::error::Error for InvalidLyricEdit {}

#[derive(Debug)]
pub(crate) struct RefinementRead;

impl std::fmt::Display for RefinementRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("read music file for editing")
    }
}

impl std::error::Error for RefinementRead {}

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
        let (directory, name) = open_parent(root, path).context("open audio parent directory")?;
        let source = open_edit_file(&directory, name).context("open audio file")?;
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
        let current = open_edit_file(&parent, name).map_err(stale_path)?;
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
            anyhow::Error::new(RevisionChanged)
                .context("audio identity does not match the reviewed file")
        );
        input.check()?;
        Ok(input)
    }

    fn tagged(&self) -> Result<TaggedFile> {
        let file = parse(&self.source, self.path).context("parse embedded audio tags");
        self.check()?;
        file
    }

    fn native_tag(&self, file: &TaggedFile) -> Result<ManualEdit> {
        let tag = ManualEdit::read(&self.source, file).context("read native metadata fields");
        self.check()?;
        tag
    }

    fn open_at_revision(root: &'a Path, path: &'a str, revision: &str) -> Result<Self> {
        let input = Self::open(root, path).map_err(stale_path)?;
        ensure!(input.revision()? == revision, RevisionChanged);
        Ok(input)
    }
}

fn stale_path(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<Errno>() {
        Some(&Errno::NOENT | &Errno::NOTDIR | &Errno::LOOP) => error.context(RevisionChanged),
        _ => error,
    }
}

fn open_edit_file(directory: &PinnedDirectory, name: &str) -> Result<File> {
    open_regular_file(directory, name).map_err(|error| {
        if fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
            fs::FileType::from_raw_mode(stat.st_mode) != fs::FileType::RegularFile
        }) {
            error.context(RevisionChanged)
        } else {
            error
        }
    })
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
        .find_map(preview_picture)
}

fn preview_picture(picture: &Picture) -> Option<(&'static str, &[u8])> {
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

pub(super) fn editable_tags(file: &TaggedFile) -> EditableTags {
    displayed_tags(file, &EmbeddedLyrics::read(file))
}

fn displayed_tags(file: &TaggedFile, embedded: &EmbeddedLyrics<'_>) -> EditableTags {
    EditableTags {
        genre: local(file, &[ItemKey::Genre]),
        composer: local(file, &[ItemKey::Composer]),
        lyricist: local(file, &[ItemKey::Lyricist]),
        conductor: local(file, &[ItemKey::Conductor]),
        isrc: local(file, &[ItemKey::Isrc]),
        publisher: local(file, &[ItemKey::Label, ItemKey::Publisher]),
        copyright: local(file, &[ItemKey::CopyrightMessage]),
        title: local(file, &[ItemKey::TrackTitle]),
        artist: local(file, &[ItemKey::TrackArtist, ItemKey::TrackArtists]),
        album: local(file, &[ItemKey::AlbumTitle]),
        album_artist: local(file, &[ItemKey::AlbumArtist, ItemKey::AlbumArtists]),
        date: local(file, DATE),
        recording_id: local(file, &[ItemKey::MusicBrainzRecordingId]),
        release_id: local(file, &[ItemKey::MusicBrainzReleaseId]),
        lyrics: embedded.displayed(),
        track: tags(file).filter_map(Accessor::track).find(|&n| n != 0),
        disc: tags(file).filter_map(Accessor::disk).find(|&n| n != 0),
    }
}

fn inspect(input: Input<'_>) -> Result<RefinementFile> {
    let revision = input.revision()?;
    let file = input.tagged()?;
    let embedded = EmbeddedLyrics::read(&file);
    let bytes = embedded.bytes();
    let mut lyric_versions = versions::list(&input.native_tag(&file)?)?;
    if let Err(error) = sidecars::append(&input, &mut lyric_versions) {
        tracing::warn!(%error, "could not list adjacent lyrics");
    }
    let snapshot = RefinementFile {
        path: input.path.into(),
        revision,
        lyrics_bytes: (bytes > 0).then_some(bytes),
        lyric_versions,
        duration_ms: u64::try_from(file.properties().duration().as_millis())
            .ok()
            .filter(|&ms| ms > 0),
        has_cover: cover(&file).is_some(),
        has_front_cover: artwork::primary_cover(&file).is_some(),
        front_cover_unavailable: artwork::primary_cover(&file)
            .is_some_and(|picture| preview_picture(picture).is_none()),
        tags: displayed_tags(&file, &embedded),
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
    let selected = match artwork::primary_cover(&file) {
        Some(picture) => preview_picture(picture),
        None => cover(&file),
    };
    Ok(selected.map(|(mime, data)| Artwork {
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
    pub cover_changed: bool,
    pub cover_replaced: bool,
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
    let mut native = input.native_tag(&file)?;
    let signature = edit_signature(&file, &native, patch, &read);
    let cover_changed = CoverChange::prepare(&file, patch)?.is_some();
    let cover_replaced = cover_changed && artwork::primary_cover(&file).is_some();
    if !patch.lyric_edits.is_empty() {
        versions::apply(&mut native, &patch.lyric_edits).map_err(|error| {
            if error.is::<RevisionChanged>() {
                error
            } else {
                InvalidLyricEdit.into()
            }
        })?;
    }
    let mut replaced = native.replaced_fields(&file, patch);
    if patch.lyric_edits.iter().any(|edit| edit.id.is_some()) {
        replaced.push(EditField::Lyrics);
    }
    input.check()?;
    Ok(Some(EditPrecondition {
        signature: signature?,
        replaced,
        cover_changed,
        cover_replaced,
    }))
}

pub fn plan_edit(root: &Path, path: &str, revision: &str, patch: &TagPatch) -> Result<Plan> {
    let input = Input::open_at_revision(root, path, revision)?;
    let tagged = input.tagged()?;
    let native = input.native_tag(&tagged)?;
    plan_from_input(input, &tagged, native, patch, None)
}

pub(crate) fn plan_inventory_edit(
    root: &Path,
    path: &str,
    identity: &str,
    expected: &str,
    patch: &TagPatch,
) -> Result<Plan> {
    let input = Input::open_inventory(root, path, identity)
        .map_err(stale_path)
        .context(RefinementRead)?;
    ensure!(
        expected.starts_with(EDIT_SIGNATURE_VERSION),
        RevisionChanged
    );
    let tagged = input.tagged().context(RefinementRead)?;
    let native = input.native_tag(&tagged).context(RefinementRead)?;
    let actual = edit_signature(&tagged, &native, patch, &editable_tags(&tagged));
    input.check()?;
    ensure!(
        actual? == expected,
        anyhow::Error::new(RevisionChanged).context("requested tag fields changed after review")
    );
    plan_from_input(input, &tagged, native, patch, Some(Report::new(&[], &[])))
}

pub(crate) fn plan_inventory_lyrics(
    root: &Path,
    path: &str,
    identity: &str,
    revision: &str,
    query: &LyricSearch,
    candidates: Vec<LyricCandidate>,
) -> Result<Plan> {
    let input = Input::open_inventory(root, path, identity)
        .map_err(stale_path)
        .context(RefinementRead)?;
    ensure!(input.revision()? == revision, RevisionChanged);
    let tagged = input.tagged().context(RefinementRead)?;
    let duration = u64::try_from(tagged.properties().duration().as_millis()).ok();
    let candidate = duration.filter(|&ms| ms > 0).and_then(|ms| {
        let album = local(&tagged, &[ItemKey::AlbumTitle]);
        select(candidates, query, album.as_deref(), ms)
    });
    let done = |status, reason| {
        let item = result(root, path, &input.identity, status, reason)?;
        input.check()?;
        Ok(Plan::Done(item))
    };
    let Some(candidate) = candidate else {
        return done(ItemStatus::Skipped, Some("lyrics_no_match"));
    };
    let native = input.native_tag(&tagged).context(RefinementRead)?;
    let mut versions = versions::list(&native)?;
    sidecars::append(&input, &mut versions)?;
    if versions
        .iter()
        .any(|existing| candidate.already_present(existing))
    {
        return done(ItemStatus::Unchanged, None);
    }
    let patch = TagPatch {
        lyric_edits: vec![candidate.into_edit()],
        ..Default::default()
    };
    plan_from_input(input, &tagged, native, &patch, Some(Report::new(&[], &[])))
}

fn plan_from_input(
    input: Input<'_>,
    tagged: &TaggedFile,
    native: ManualEdit,
    patch: &TagPatch,
    report: Option<Report>,
) -> Result<Plan> {
    let edit = native.build(tagged, patch);
    // Revalidate even when preparation refuses a representation.
    input.check()?;
    let changed = edit
        .context("prepare requested native tag changes")?
        .is_some();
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
        archive_patch: None,
        report,
        local_sidecar: None,
        inventory: None,
        details: None,
        source_links: Vec::new(),
        assets: Default::default(),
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
            EditField::Genre => &[ItemKey::Genre],
            EditField::Composer => &[ItemKey::Composer],
            EditField::Lyricist => &[ItemKey::Lyricist],
            EditField::Conductor => &[ItemKey::Conductor],
            EditField::Isrc => &[ItemKey::Isrc],
            EditField::Publisher => &[ItemKey::Label, ItemKey::Publisher],
            EditField::Copyright => &[ItemKey::CopyrightMessage],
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
            EditField::Lyrics => &[
                "LYRICS",
                "UNSYNCEDLYRICS",
                "UNSYNCLYRICS",
                "SYNCEDLYRICS",
                "USLT",
                "SYLT",
            ],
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

    fn matches_mp4_text_atom(&self, ident: &AtomIdent<'_>) -> bool {
        (self.field == EditField::Genre && ident == &AtomIdent::Fourcc(*b"gnre"))
            || matches!(ident, AtomIdent::Freeform { name, .. } if self.matches_key(TagType::Mp4Ilst, name))
            || self
                .keys()
                .iter()
                .filter_map(|key| AtomIdent::try_from(key).ok())
                .any(|key| &key == ident)
    }

    fn mp4_ident(&self) -> Result<AtomIdent<'static>> {
        AtomIdent::try_from(&self.keys()[0]).context("missing MP4 mapping")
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
        let ident = self.mp4_ident()?;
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
            tag.retain(|atom| !self.matches_mp4_text_atom(atom.ident()));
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
        (EditField::Genre, set.genre.clone()),
        (EditField::Composer, set.composer.clone()),
        (EditField::Lyricist, set.lyricist.clone()),
        (EditField::Conductor, set.conductor.clone()),
        (EditField::Isrc, set.isrc.clone()),
        (EditField::Publisher, set.publisher.clone()),
        (EditField::Copyright, set.copyright.clone()),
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

fn validated_changes(original: &TaggedFile, patch: &TagPatch) -> Result<Vec<Change>> {
    ensure!(patch.valid(), "invalid tag patch");
    let changes = changes(patch);
    for change in &changes {
        if change.value.is_none() {
            ensure!(
                !tags(original)
                    .filter(|tag| tag.tag_type() != original.primary_tag_type())
                    .any(|tag| change.present(tag)),
                "tag clear is unsupported with a matching secondary tag for {:?}",
                change.field
            );
        }
    }
    Ok(changes)
}

// Keep the exact original values from every parsed tag carrying the field.
fn field_signature(
    file: &TaggedFile,
    field: EditField,
    read: &EditableTags,
    include_primary_timed_lyrics: bool,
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
            && (include_primary_timed_lyrics || file.primary_tag_type() != TagType::Id3v2)
            && tag.has_format_specific_items()
        {
            for frame in Id3v2Tag::from(tag.clone()) {
                if let Frame::Binary(binary) = frame
                    && binary.id() == &sync_id()
                {
                    hash_bytes(&mut hash, &binary.data);
                }
            }
        }
    }
    Ok(hash.finalize())
}

fn edit_signature(
    file: &TaggedFile,
    native: &ManualEdit,
    patch: &TagPatch,
    read: &EditableTags,
) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    for field in EditField::ALL
        .into_iter()
        .filter(|&field| patch.touches(field))
    {
        // The native signature covers primary ID3 timed lyrics as decoded values.
        hash.update(field_signature(file, field, read, false)?.as_bytes());
        hash.update(native.field_signature(field)?.as_bytes());
    }
    if patch.cover.is_some() {
        artwork::hash_cover(&mut hash, file);
    }
    Ok(format!(
        "{EDIT_SIGNATURE_VERSION}{}",
        hash.finalize().to_hex()
    ))
}

enum ManualEdit {
    Id3(Id3v2Tag),
    Vorbis(VorbisComments),
    Mp4(Ilst),
}

#[derive(PartialEq, Eq)]
enum FieldValue {
    Text(String),
    Position(u32),
    Opaque,
}

impl FieldValue {
    fn text(value: &str) -> Option<Self> {
        (!value.trim().is_empty()).then(|| Self::Text(value.to_owned()))
    }

    fn text_position(value: &str, separators: &[char]) -> Option<Self> {
        let position = value
            .split_once(separators)
            .map_or(value, |(position, _)| position);
        match position.parse() {
            Ok(0) => None,
            Ok(position) => Some(Self::Position(position)),
            Err(_) => Self::text(position),
        }
    }
}

fn id3_bytes(tag: &Id3v2Tag) -> Result<Vec<u8>> {
    // The frame equality operators can compare only an identifier. Serialization
    // also compares the frame payload, flags, ordering and repeated frames.
    let mut bytes = Vec::new();
    tag.dump_to(&mut bytes, WriteOptions::default())?;
    Ok(bytes)
}

pub(super) fn read_mp4(file: &File) -> Result<Ilst> {
    let mut file = file;
    file.rewind()?;
    let opts = ParseOptions::new().parsing_mode(ParsingMode::Strict);
    Ok(Mp4File::read_from(&mut file, opts)?
        .remove_ilst()
        .unwrap_or_default())
}

fn hash_bytes(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn hash_text_position(hash: &mut blake3::Hasher, key: &str, value: &str, separators: &[char]) {
    let position = value
        .split_once(separators)
        .map_or(value, |(position, _)| position);
    let number = position.parse::<u32>().ok();
    // A zero or empty numerator can carry a total without setting the position.
    if position.is_empty() || number == Some(0) {
        return;
    }
    hash.update(&[0]);
    hash_bytes(hash, key.as_bytes());
    if let Some(number) = number {
        hash.update(&[0]);
        hash.update(&number.to_le_bytes());
    } else {
        hash.update(&[1]);
        hash_bytes(hash, position.as_bytes());
    }
}

pub(super) fn hash_id3_frame(hash: &mut blake3::Hasher, frame: &Frame<'static>) -> Result<()> {
    if let Frame::Binary(binary) = frame {
        hash.update(&[1]);
        hash_bytes(hash, frame.id_str().as_bytes());
        if binary.id() == &sync_id()
            && let Ok(mut timed) = SynchronizedTextFrame::parse(&binary.data, binary.flags())
        {
            timed.encoding = TextEncoding::UTF8;
            if let Ok(bytes) = timed.as_bytes(WriteOptions::default()) {
                hash.update(&[0]);
                hash_bytes(hash, &bytes);
                return Ok(());
            }
        }
        hash.update(&[1]);
        hash_bytes(hash, &binary.data);
        return Ok(());
    }

    // Hash individual decoded frames so tag layout and text encoding can change independently.
    let mut frame = frame.clone();
    match &mut frame {
        Frame::Text(text) => text.encoding = TextEncoding::UTF8,
        Frame::UserText(text) => text.encoding = TextEncoding::UTF8,
        Frame::UnsynchronizedText(text) => text.encoding = TextEncoding::UTF8,
        Frame::Timestamp(timestamp) => timestamp.encoding = TextEncoding::UTF8,
        _ => {}
    }
    frame.set_flags(Default::default());
    let mut entry = Id3v2Tag::new();
    entry.insert(frame);
    hash.update(&[2]);
    entry.dump_to(hash, WriteOptions::default().preferred_padding(0))?;
    Ok(())
}

pub(super) fn hash_atom(hash: &mut blake3::Hasher, atom: Atom<'static>) -> Result<()> {
    let mut entry = Ilst::new();
    entry.insert(atom);
    entry.dump_to(hash, WriteOptions::default())?;
    Ok(())
}

impl ManualEdit {
    fn read(source: &File, original: &TaggedFile) -> Result<Self> {
        Ok(match original.primary_tag_type() {
            TagType::Id3v2 => Self::Id3(read_id3(source, original.file_type())?),
            TagType::VorbisComments => Self::Vorbis(read_vorbis(source, original.file_type())?),
            TagType::Mp4Ilst => Self::Mp4(read_mp4(source)?),
            _ => anyhow::bail!("manual tagging unsupported for this container"),
        })
    }

    fn replaced_fields(mut self, file: &TaggedFile, patch: &TagPatch) -> Vec<EditField> {
        let Ok(changes) = validated_changes(file, patch) else {
            return Vec::new();
        };
        let before: Vec<_> = changes
            .iter()
            .map(|change| self.field_values(change))
            .collect();
        if before.iter().all(Vec::is_empty) {
            return Vec::new();
        }
        for change in &changes {
            let result = match &mut self {
                Self::Id3(tag) => change.apply_id3(tag),
                Self::Vorbis(tag) => change.apply_vorbis(tag),
                Self::Mp4(tag) => change.apply_mp4(tag),
            };
            if result.is_err() {
                return Vec::new();
            }
        }
        changes
            .into_iter()
            .zip(before)
            .filter_map(|(change, before)| {
                let mut remaining = self.field_values(&change);
                let removed = before.into_iter().any(|value| {
                    // Match each occurrence once, including repeated copies of an equal value.
                    if let Some(index) = remaining.iter().position(|kept| kept == &value) {
                        remaining.swap_remove(index);
                        false
                    } else {
                        true
                    }
                });
                removed.then_some(change.field)
            })
            .collect()
    }

    fn field_values(&self, change: &Change) -> Vec<FieldValue> {
        let mut values = Vec::new();
        match self {
            Self::Id3(tag) => {
                for frame in tag.into_iter().filter(|frame| change.matches_frame(frame)) {
                    let text = match frame {
                        Frame::Text(text) => &text.value,
                        Frame::UserText(text) => &text.content,
                        Frame::UnsynchronizedText(text) => {
                            values.extend(FieldValue::text(&text.content));
                            continue;
                        }
                        Frame::Timestamp(stamp) => {
                            values.push(FieldValue::Text(stamp.timestamp.to_string()));
                            continue;
                        }
                        Frame::UniqueFileIdentifier(ufid) => {
                            match std::str::from_utf8(&ufid.identifier) {
                                Ok(text) => values.extend(FieldValue::text(text)),
                                Err(_) => values.push(FieldValue::Opaque),
                            }
                            continue;
                        }
                        _ => {
                            values.push(FieldValue::Opaque);
                            continue;
                        }
                    };
                    if change.numeric() {
                        values.extend(FieldValue::text_position(text, &['/', '\0']));
                    } else {
                        values.extend(text.split('\0').filter_map(FieldValue::text));
                    }
                }
            }
            Self::Vorbis(tag) => {
                for (key, value) in tag.items() {
                    if change.matches_key(TagType::VorbisComments, key) {
                        values.extend(if change.numeric() {
                            FieldValue::text_position(value, &['/'])
                        } else {
                            FieldValue::text(value)
                        });
                    }
                }
            }
            Self::Mp4(tag) => {
                if change.numeric() {
                    if let Ok(ident) = change.mp4_ident() {
                        for atom in tag.into_iter().filter(|atom| atom.ident() == &ident) {
                            for value in atom.data() {
                                if let AtomData::Unknown { data, .. } = value
                                    && data.len() >= 6
                                {
                                    let position = u16::from_be_bytes([data[2], data[3]]);
                                    if position != 0 {
                                        values.push(FieldValue::Position(u32::from(position)));
                                    }
                                } else {
                                    values.push(FieldValue::Opaque);
                                }
                            }
                        }
                    }
                } else {
                    for atom in tag {
                        if change.matches_mp4_text_atom(atom.ident()) {
                            for value in atom.data() {
                                match value {
                                    AtomData::UTF8(text) | AtomData::UTF16(text) => {
                                        values.extend(FieldValue::text(text));
                                    }
                                    _ => values.push(FieldValue::Opaque),
                                }
                            }
                        }
                    }
                }
            }
        }
        values
    }

    fn field_signature(&self, field: EditField) -> Result<blake3::Hash> {
        let target = Change { field, value: None };
        let mut hash = blake3::Hasher::new();
        match self {
            Self::Id3(tag) => {
                hash.update(b"id3\0");
                let position_key = target
                    .numeric()
                    .then(|| target.keys()[0].map_key(TagType::Id3v2))
                    .flatten();
                for frame in tag.into_iter().filter(|frame| target.matches_frame(frame)) {
                    if let Frame::Text(text) = frame
                        && position_key == Some(frame.id_str())
                    {
                        hash_text_position(&mut hash, frame.id_str(), &text.value, &['/', '\0']);
                    } else {
                        hash_id3_frame(&mut hash, frame)?;
                    }
                }
            }
            Self::Vorbis(tag) => {
                hash.update(b"vorbis\0");
                for (key, value) in tag.items() {
                    if !target.matches_key(TagType::VorbisComments, key) {
                        continue;
                    }
                    if target.numeric() {
                        hash_text_position(&mut hash, key, value, &['/']);
                    } else {
                        hash_bytes(&mut hash, key.as_bytes());
                        hash_bytes(&mut hash, value.as_bytes());
                    }
                }
            }
            Self::Mp4(tag) => {
                hash.update(b"mp4\0");
                if target.numeric() {
                    let ident = target.mp4_ident()?;
                    for atom in tag.into_iter().filter(|atom| atom.ident() == &ident) {
                        for entry in atom.data() {
                            if let AtomData::Unknown { data, .. } = entry
                                && data.len() >= 6
                            {
                                if data[2..4] != [0, 0] {
                                    hash.update(&[0]);
                                    hash.update(&data[2..4]);
                                }
                            } else {
                                hash.update(&[1]);
                                hash_atom(&mut hash, Atom::new(ident.clone(), entry.clone()))?;
                            }
                        }
                    }
                } else {
                    for atom in tag {
                        if target.matches_mp4_text_atom(atom.ident()) {
                            let data = atom
                                .data()
                                .map(|entry| match entry {
                                    AtomData::UTF8(text) | AtomData::UTF16(text) => {
                                        AtomData::UTF8(text.clone())
                                    }
                                    _ => entry.clone(),
                                })
                                .collect();
                            let ident = atom.ident().clone().into_owned();
                            if let Some(atom) = Atom::from_collection(ident, data) {
                                hash_atom(&mut hash, atom)?;
                            }
                        }
                    }
                }
            }
        }
        Ok(hash.finalize())
    }

    fn build(mut self, original: &TaggedFile, patch: &TagPatch) -> Result<Option<Self>> {
        let changes = validated_changes(original, patch)?;
        let cover = CoverChange::prepare(original, patch)?;
        lyrics::ensure_writable(
            original,
            patch.set.lyrics.as_deref().is_some_and(lyrics_have_body),
        )?;
        let mut lyrics_changed = false;
        if !patch.lyric_edits.is_empty() {
            let before = self.field_signature(EditField::Lyrics)?;
            versions::apply(&mut self, &patch.lyric_edits)?;
            lyrics_changed = before != self.field_signature(EditField::Lyrics)?;
        }
        let edit = match self {
            Self::Id3(mut tag) => {
                let before = id3_bytes(&tag)?;
                for change in changes {
                    change.apply_id3(&mut tag)?;
                }
                if let Some(cover) = cover {
                    cover.apply_id3(&mut tag)?;
                }
                (lyrics_changed || before != id3_bytes(&tag)?).then_some(Self::Id3(tag))
            }
            Self::Vorbis(mut tag) => {
                let before = tag.clone();
                for change in changes {
                    change.apply_vorbis(&mut tag)?;
                }
                if let Some(cover) = cover {
                    cover.apply_vorbis(&mut tag)?;
                }
                (lyrics_changed || before != tag).then_some(Self::Vorbis(tag))
            }
            Self::Mp4(mut tag) => {
                let before = tag.clone();
                for change in changes {
                    change.apply_mp4(&mut tag)?;
                }
                if let Some(cover) = cover {
                    cover.apply_mp4(&mut tag)?;
                }
                (lyrics_changed || before != tag).then_some(Self::Mp4(tag))
            }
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
                tag.save_to(temp, options).context("save native ID3 tags")?;
                read_id3(temp, kind)
                    .and_then(|written| Ok(id3_bytes(&tag)? == id3_bytes(&written)?))
            }
            Self::Vorbis(mut tag) => {
                // Lofty 0.24 emits a FLAC comment block only when an item
                // exists, then skips empty values during encoding. Request a
                // vendor-only block and verify that no dummy item was stored.
                let vendor_only =
                    kind == FileType::Flac && tag.items().len() == 0 && !tag.vendor().is_empty();
                if vendor_only {
                    tag.push("COMMENT".into(), String::new());
                }
                tag.save_to(temp, options)
                    .context("save native Vorbis comments")?;
                if vendor_only {
                    let _ = tag.take_items();
                }
                read_vorbis(temp, kind).map(|written| tag == written)
            }
            Self::Mp4(tag) => {
                tag.save_to(temp, options)
                    .context("save native MP4 metadata")?;
                read_mp4(temp).map(|written| tag == written)
            }
        };
        matches
            .and_then(|matches| {
                ensure!(matches, "native metadata did not round-trip");
                Ok(())
            })
            .context(TagVerification)
    }
}

pub(super) fn stage(
    source: &mut File,
    temp: &mut File,
    path: &str,
    patch: &TagPatch,
) -> Result<Option<Vec<TagField>>> {
    let original = parse(source, path)?;
    let Some(edit) = ManualEdit::read(source, &original)?.build(&original, patch)? else {
        return Ok(None);
    };
    source.rewind().context("rewind audio for manual edit")?;
    std::io::copy(source, temp).context("copy audio for manual edit")?;
    edit.save_and_verify(temp, original.file_type())?;
    verify_stage(temp, path, patch, &original)
        .context(TagVerification)
        .map(Some)
}

pub(super) fn stage_archive(
    source: &mut File,
    temp: &mut File,
    path: &str,
    patch: &archive::Patch,
) -> Result<Option<Vec<TagField>>> {
    let original = parse(source, path)?;
    lyrics::ensure_writable(&original, false)?;
    let changes = if patch.tags == TagPatch::default() {
        Vec::new()
    } else {
        validated_changes(&original, &patch.tags)?
    };
    let mut edit = ManualEdit::read(source, &original)?;
    match &mut edit {
        ManualEdit::Id3(tag) => {
            for change in changes {
                change.apply_id3(tag)?;
            }
            archive::edit_id3(tag, patch)?;
        }
        ManualEdit::Vorbis(tag) => {
            for change in changes {
                change.apply_vorbis(tag)?;
            }
            archive::edit_vorbis(tag, patch)?;
        }
        ManualEdit::Mp4(tag) => {
            for change in changes {
                change.apply_mp4(tag)?;
            }
            archive::edit_mp4(tag, patch)?;
        }
    }
    source.rewind()?;
    std::io::copy(source, temp)?;
    edit.save_and_verify(temp, original.file_type())?;
    let mut fields = verify_stage(temp, path, &patch.tags, &original).context(TagVerification)?;
    if patch.cover.is_some() {
        fields.push(TagField::Artwork);
    }
    if !patch.lyrics.is_empty() {
        fields.push(TagField::Lyrics);
    }
    Ok(Some(fields))
}

fn verify_stage(
    temp: &File,
    path: &str,
    patch: &TagPatch,
    original: &TaggedFile,
) -> Result<Vec<TagField>> {
    let written = parse(temp, path)?;
    let before = tags(original).filter(|tag| tag.tag_type() != original.primary_tag_type());
    let after = tags(&written).filter(|tag| tag.tag_type() != written.primary_tag_type());
    ensure!(
        before.clone().count() == after.clone().count()
            && before.zip(after).all(|(a, b)| a.tag_type() == b.tag_type()
                && a.items().eq(b.items())
                && a.pictures() == b.pictures()),
        "secondary metadata did not round-trip"
    );
    verify_changes(&written, patch)?;
    let original_tags = editable_tags(original);
    let written_tags = editable_tags(&written);
    let mut changed = Vec::new();
    for field in EditField::ALL
        .into_iter()
        .filter(|&field| patch.touches(field))
    {
        if field_signature(original, field, &original_tags, true)?
            != field_signature(&written, field, &written_tags, true)?
        {
            changed.push(TagField::from(field));
        }
    }
    if patch.cover.is_some() && artwork::verify_cover(original, &written, patch)? {
        changed.push(TagField::Artwork);
    }
    Ok(changed)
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
                EditField::Lyrics => local(written, LYRICS),
                _ => local(written, change.keys()),
            };
            ensure!(
                actual.as_ref() == Some(expected),
                "manual tag value did not round-trip for {:?}",
                change.field
            );
        } else {
            ensure!(
                !tags(written).any(|tag| change.present(tag)),
                "manual tag clear did not round-trip for {:?}",
                change.field
            );
        }
    }
    Ok(())
}
