use lofty::{ape::ApeTag, tag::SplitTag};

use super::*;
use crate::domain::refinement::EditField;

#[derive(Clone, Copy)]
pub(crate) enum DescriptiveField {
    Genre,
    Publisher,
}

impl DescriptiveField {
    pub(crate) const ALL: [Self; 2] = [Self::Genre, Self::Publisher];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Genre => "genre",
            Self::Publisher => "publisher",
        }
    }

    fn keys(self) -> &'static [ItemKey] {
        match self {
            Self::Genre => &[ItemKey::Genre],
            Self::Publisher => &[ItemKey::Publisher, ItemKey::Label],
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct DescriptiveTags {
    genre: Vec<String>,
    publisher: Vec<String>,
}

impl DescriptiveTags {
    pub(super) fn read(file: &TaggedFile) -> Self {
        let read = |field: DescriptiveField| {
            tags(file)
                .find_map(|tag| {
                    let values = field
                        .keys()
                        .iter()
                        .flat_map(|&key| tag.get_strings(key))
                        .filter(|value| !value.trim().is_empty() && !value.contains('\0'))
                        .map(str::to_owned)
                        .collect::<Vec<_>>();
                    (!values.is_empty()).then_some(values)
                })
                .unwrap_or_default()
        };
        Self {
            genre: read(DescriptiveField::Genre),
            publisher: read(DescriptiveField::Publisher),
        }
    }

    pub(crate) fn values(&self, field: DescriptiveField) -> &[String] {
        match field {
            DescriptiveField::Genre => &self.genre,
            DescriptiveField::Publisher => &self.publisher,
        }
    }

    pub(crate) fn set(&mut self, field: DescriptiveField, values: &[String]) {
        match field {
            DescriptiveField::Genre => self.genre = values.to_vec(),
            DescriptiveField::Publisher => self.publisher = values.to_vec(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.genre.is_empty() && self.publisher.is_empty()
    }

    pub(super) fn edit_id3(&self, tag: &mut Id3v2Tag) {
        for (key, values) in [("TCON", &self.genre), ("TPUB", &self.publisher)] {
            if !values.is_empty() {
                let id = FrameId::Valid(key.into());
                tag.remove(&id).count();
                tag.insert(Frame::Text(TextInformationFrame::new(
                    id,
                    TextEncoding::UTF8,
                    values.join("\0"),
                )));
            }
        }
    }

    pub(super) fn edit_vorbis(&self, tag: &mut VorbisComments) {
        for (keys, values) in [
            (&["GENRE"][..], &self.genre),
            (&["PUBLISHER", "LABEL", "ORGANIZATION"][..], &self.publisher),
        ] {
            if !values.is_empty() {
                for key in keys {
                    tag.remove(key).count();
                }
                for value in values {
                    tag.push(keys[0].into(), value.clone());
                }
            }
        }
    }

    pub(super) fn edit_mp4(&self, tag: &mut Ilst) -> Result<()> {
        for (key, values) in [
            (ItemKey::Genre, &self.genre),
            (ItemKey::Label, &self.publisher),
        ] {
            if !values.is_empty() {
                let ident = AtomIdent::try_from(&key)
                    .context("missing archive MP4 mapping")?
                    .into_owned();
                if key == ItemKey::Genre {
                    tag.remove(&AtomIdent::Fourcc(*b"gnre")).count();
                }
                tag.remove(&ident).count();
                let data = values
                    .iter()
                    .cloned()
                    .map(AtomData::UTF8)
                    .collect::<Vec<_>>();
                tag.insert(Atom::from_collection(ident, data).context("empty archive MP4 tag")?);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Metadata {
    items: Vec<(TagType, TagItem)>,
    pictures: Vec<(TagType, blake3::Hash)>,
    native: Option<Vec<(TagType, blake3::Hash)>>,
}

impl Metadata {
    pub(super) fn read(file: &TaggedFile, cover: Option<&Artwork>) -> Self {
        Self::collect(file, cover, None)
    }

    fn collect(
        file: &TaggedFile,
        cover: Option<&Artwork>,
        mut timed: Option<&mut Vec<(TagType, blake3::Hash)>>,
    ) -> Self {
        let mut metadata = Self::default();
        let mut native = Vec::new();
        let mut complete = true;
        let mut cover = cover;
        for tag in tags(file) {
            let kind = tag.tag_type();
            metadata
                .items
                .extend(tag.items().cloned().map(|item| (kind, item)));
            for picture in tag.pictures() {
                if cover.is_some_and(|art| art.data == picture.data()) {
                    cover = None;
                    continue;
                }
                let mut hash = blake3::Hasher::new();
                hash.update(&[picture.pic_type().as_u8()]);
                for bytes in [
                    picture.mime_type().map_or("", MimeType::as_str).as_bytes(),
                    picture.description().unwrap_or_default().as_bytes(),
                    picture.data(),
                ] {
                    hash.update(&(bytes.len() as u64).to_le_bytes());
                    hash.update(bytes);
                }
                metadata.pictures.push((kind, hash.finalize()));
            }
            complete &= opaque(
                tag,
                kind == file.primary_tag_type(),
                &mut native,
                timed.as_deref_mut(),
            )
            .is_ok();
        }
        metadata.native = complete.then_some(native);
        metadata
    }
}

pub(crate) struct LinkMetadata {
    tags: Vec<(TagType, TagItem)>,
    native: Vec<(TagType, blake3::Hash)>,
    pictures: Vec<(TagType, blake3::Hash)>,
    lyrics: Vec<(TagType, TagItem)>,
    timed: Vec<(TagType, blake3::Hash)>,
}

impl LinkMetadata {
    pub(crate) fn read(file: &File, path: &str) -> Result<Self> {
        let options = ParseOptions::new().read_properties(false);
        let (parsed, _) = crate::infrastructure::audio::parse_snapshot(file, path, options)?;
        let mut timed = Vec::new();
        let metadata = Metadata::collect(&parsed, None, Some(&mut timed));
        let (lyrics, tags) = metadata
            .items
            .into_iter()
            .partition(|(_, item)| matches!(item.key(), ItemKey::Lyrics | ItemKey::UnsyncLyrics));
        Ok(Self {
            tags,
            native: metadata.native.context("Incomplete native tag evidence")?,
            pictures: metadata.pictures,
            lyrics,
            timed,
        })
    }

    pub(crate) fn same_tags(&self, other: &Self) -> bool {
        same(&self.tags, &other.tags) && same(&self.native, &other.native)
    }

    pub(crate) fn same_pictures(&self, other: &Self) -> bool {
        same(&self.pictures, &other.pictures)
    }

    pub(crate) fn same_lyrics(&self, other: &Self) -> bool {
        same(&self.lyrics, &other.lyrics) && same(&self.timed, &other.timed)
    }
}

fn same<T: PartialEq>(left: &[T], right: &[T]) -> bool {
    left.len() == right.len() && contained(left.iter(), right.iter())
}

impl Observation {
    pub(crate) fn has_distinct_unhandled_metadata(
        &self,
        winner: &Self,
        resolved: &[EditField],
        patch: &Patch,
    ) -> bool {
        let distinct = self
            .metadata
            .items
            .iter()
            .filter(|(_, item)| !handled(item, self, resolved));
        let unchanged = winner.metadata.items.iter().filter(|(_, item)| {
            !patch
                .tags
                .touches(field_for(item.key()).unwrap_or(EditField::Lyrics))
                && !DescriptiveField::ALL.into_iter().any(|field| {
                    field.keys().contains(&item.key())
                        && !patch.descriptive.values(field).is_empty()
                })
        });
        let native_present = self.metadata.native.as_ref().is_some_and(|native| {
            native.is_empty()
                || winner
                    .metadata
                    .native
                    .as_ref()
                    .is_some_and(|other| contained(native.iter(), other.iter()))
        });
        !native_present
            || !contained(
                self.metadata.pictures.iter(),
                winner.metadata.pictures.iter(),
            )
            || !contained(distinct, unchanged)
    }
}

fn contained<T: PartialEq>(
    values: impl Iterator<Item = T>,
    available: impl Iterator<Item = T>,
) -> bool {
    let mut available = available.collect::<Vec<_>>();
    for value in values {
        let Some(index) = available.iter().position(|present| *present == value) else {
            return false;
        };
        available.swap_remove(index);
    }
    true
}

fn handled(item: &TagItem, donor: &Observation, resolved: &[EditField]) -> bool {
    let Some(value) = item.value().text() else {
        return false;
    };
    let key = item.key();
    if matches!(key, ItemKey::Lyrics | ItemKey::UnsyncLyrics) {
        // Lyrics have their own preservation decisions, including secondary tags.
        return true;
    }
    if let Some(field) = DescriptiveField::ALL
        .into_iter()
        .find(|field| field.keys().contains(&key))
    {
        return donor
            .descriptive
            .values(field)
            .iter()
            .any(|selected| selected == value);
    }
    let Some(field) = field_for(key).filter(|field| resolved.contains(field)) else {
        return false;
    };
    let tags = &donor.tags;
    let selected = match field {
        EditField::Genre => &tags.genre,
        EditField::Composer => &tags.composer,
        EditField::Lyricist => &tags.lyricist,
        EditField::Conductor => &tags.conductor,
        EditField::Isrc => &tags.isrc,
        EditField::Publisher => &tags.publisher,
        EditField::Copyright => &tags.copyright,
        EditField::Title => &tags.title,
        EditField::Artist => &tags.artist,
        EditField::Album => &tags.album,
        EditField::AlbumArtist => &tags.album_artist,
        EditField::Date => &tags.date,
        EditField::RecordingId => &tags.recording_id,
        EditField::ReleaseId => &tags.release_id,
        EditField::Track => return tags.track.is_some_and(|number| value.parse() == Ok(number)),
        EditField::Disc => return tags.disc.is_some_and(|number| value.parse() == Ok(number)),
        EditField::Lyrics => return false,
    };
    selected.as_deref() == Some(value)
}

fn field_for(key: ItemKey) -> Option<EditField> {
    Some(match key {
        ItemKey::TrackTitle => EditField::Title,
        ItemKey::TrackArtist | ItemKey::TrackArtists => EditField::Artist,
        ItemKey::AlbumTitle => EditField::Album,
        ItemKey::AlbumArtist | ItemKey::AlbumArtists => EditField::AlbumArtist,
        ItemKey::RecordingDate | ItemKey::Year | ItemKey::ReleaseDate => EditField::Date,
        ItemKey::MusicBrainzReleaseId => EditField::ReleaseId,
        ItemKey::MusicBrainzRecordingId => EditField::RecordingId,
        ItemKey::TrackNumber => EditField::Track,
        ItemKey::DiscNumber => EditField::Disc,
        _ => return None,
    })
}

fn opaque(
    tag: &Tag,
    primary: bool,
    out: &mut Vec<(TagType, blake3::Hash)>,
    mut timed: Option<&mut Vec<(TagType, blake3::Hash)>>,
) -> Result<()> {
    let kind = tag.tag_type();
    if !tag.has_format_specific_items() {
        return Ok(());
    }
    let mut record = |hash| out.push((kind, hash));
    match kind {
        TagType::Id3v2 => {
            let (remainder, _) = Id3v2Tag::from(tag.clone()).split_tag();
            for frame in Id3v2Tag::from(remainder) {
                if let Frame::Binary(binary) = &frame
                    && binary.id().as_str() == "SYLT"
                {
                    if let Some(lyrics) = &mut timed {
                        let mut hash = blake3::Hasher::new();
                        manual::hash_id3_frame(&mut hash, &frame)?;
                        lyrics.push((kind, hash.finalize()));
                        continue;
                    }
                    if primary && EmbeddedLyric::synchronized(binary).is_some() {
                        continue;
                    }
                }
                let mut hash = blake3::Hasher::new();
                manual::hash_id3_frame(&mut hash, &frame)?;
                record(hash.finalize());
            }
        }
        TagType::Mp4Ilst => {
            let (remainder, _) = Ilst::from(tag.clone()).split_tag();
            for atom in Ilst::from(remainder) {
                let mut hash = blake3::Hasher::new();
                manual::hash_atom(&mut hash, atom)?;
                record(hash.finalize());
            }
        }
        TagType::VorbisComments => {
            let (remainder, _) = VorbisComments::from(tag.clone()).split_tag();
            for (key, value) in remainder.items() {
                let mut hash = blake3::Hasher::new();
                hash.update(&(key.len() as u64).to_le_bytes());
                hash.update(key.as_bytes());
                hash.update(value.as_bytes());
                record(hash.finalize());
            }
        }
        TagType::Ape => {
            let (remainder, _) = ApeTag::from(tag.clone()).split_tag();
            let mut hash = blake3::Hasher::new();
            ApeTag::from(remainder).dump_to(&mut hash, WriteOptions::default())?;
            record(hash.finalize());
        }
        _ => anyhow::bail!("unrecognized native archive metadata"),
    }
    Ok(())
}
