use lofty::ogg::OggPictureStorage;

use super::*;
use crate::infrastructure::filesystem::image_quality;

// Back covers and untyped pictures are display fallbacks. Only the first
// front cover is editable. MP4 has no roles, so its first covr picture wins.
fn front_covers(file: &TaggedFile) -> impl Iterator<Item = &Picture> {
    let mp4 = file.primary_tag_type() == TagType::Mp4Ilst;
    file.primary_tag()
        .into_iter()
        .flat_map(Tag::pictures)
        .filter(move |picture| mp4 || picture.pic_type() == PictureType::CoverFront)
}

pub(super) fn primary_cover(file: &TaggedFile) -> Option<&Picture> {
    front_covers(file).next()
}

pub(super) fn hash_cover(hash: &mut blake3::Hasher, file: &TaggedFile) {
    hash.update(b"front-cover\0");
    if let Some(picture) = primary_cover(file) {
        hash.update(&[picture.pic_type().as_u8()]);
        hash_bytes(
            hash,
            picture.mime_type().map_or("", MimeType::as_str).as_bytes(),
        );
        hash_bytes(hash, picture.description().unwrap_or_default().as_bytes());
        hash_bytes(hash, picture.data());
    }
}

pub(super) struct CoverChange {
    replacement: Option<Picture>,
}

impl CoverChange {
    pub(super) fn prepare(file: &TaggedFile, patch: &TagPatch) -> Result<Option<Self>> {
        if patch.cover.is_none() {
            return Ok(None);
        }
        let current = primary_cover(file);
        let Some(art) = patch.cover_artwork()? else {
            ensure!(
                !tags(file)
                    .filter(|tag| tag.tag_type() != file.primary_tag_type())
                    .flat_map(Tag::pictures)
                    .any(|picture| picture.pic_type() == PictureType::CoverFront),
                "cover clear is unsupported with a secondary front cover"
            );
            return Ok(current.map(|_| Self { replacement: None }));
        };
        let mime = MimeType::from_str(&art.mime);
        if current
            .is_some_and(|picture| picture.mime_type() == Some(&mime) && picture.data() == art.data)
        {
            return Ok(None);
        }
        let mut picture = Picture::unchecked(art.data)
            .pic_type(PictureType::CoverFront)
            .mime_type(mime)
            .build();
        picture.set_description(current.and_then(Picture::description).map(str::to_owned));
        Ok(Some(Self {
            replacement: Some(picture),
        }))
    }

    pub(super) fn apply_id3(self, tag: &mut Id3v2Tag) -> Result<()> {
        // Lofty appends new APIC frames. Keep any additional fronts after
        // the replacement, including their descriptions and frame flags.
        let others: Vec<_> = (&*tag)
            .into_iter()
            .filter(|frame| {
                matches!(frame, Frame::Picture(apic)
                if apic.picture.pic_type() == PictureType::CoverFront)
            })
            .skip(1)
            .cloned()
            .collect();
        tag.remove_picture_type(PictureType::CoverFront);
        if let Some(picture) = self.replacement {
            tag.insert_picture(picture);
        }
        for frame in others {
            ensure!(
                tag.insert(frame).is_none(),
                "cannot preserve another APIC frame"
            );
        }
        Ok(())
    }

    pub(super) fn apply_vorbis(self, tag: &mut VorbisComments) -> Result<()> {
        let index = tag
            .pictures()
            .iter()
            .position(|(picture, _)| picture.pic_type() == PictureType::CoverFront);
        if let Some(picture) = self.replacement {
            let info = PictureInformation::from_picture(&picture)?;
            tag.set_picture(index.unwrap_or(tag.pictures().len()), picture, info);
        } else {
            tag.remove_picture(index.context("missing Vorbis front cover")?);
        }
        Ok(())
    }

    pub(super) fn apply_mp4(self, tag: &mut Ilst) -> Result<()> {
        let ident = AtomIdent::Fourcc(*b"covr");
        let mut entries: Vec<_> = tag.remove(&ident).flat_map(Atom::into_data).collect();
        let index = entries
            .iter()
            .position(|entry| matches!(entry, AtomData::Picture(_)));
        if let Some(mut picture) = self.replacement {
            picture.set_pic_type(PictureType::Other);
            if let Some(index) = index {
                entries[index] = AtomData::Picture(picture);
            } else {
                entries.insert(0, AtomData::Picture(picture));
            }
        } else {
            entries.remove(index.context("missing MP4 cover")?);
        }
        if let Some(atom) = Atom::from_collection(ident, entries) {
            tag.insert(atom);
        }
        Ok(())
    }
}

pub(super) fn verify_cover(
    original: &TaggedFile,
    written: &TaggedFile,
    patch: &TagPatch,
) -> Result<bool> {
    // A reserved checkpoint can resume without running the HTTP preview.
    // Verify the actual embedded bytes before committing the ready checkpoint.
    if let Some(expected) = patch.cover_artwork()? {
        let picture = primary_cover(written).context("missing staged front cover")?;
        ensure!(
            picture.data() == expected.data
                && picture.mime_type().map(MimeType::as_str) == Some(expected.mime.as_str())
                && image_quality::pixels(picture.data(), &expected.mime)?.is_some(),
            "manual cover did not round-trip"
        );
        return Ok(primary_cover(original) != primary_cover(written));
    }
    // The generic MP4 view exposes only the first covr entry. Its complete
    // remaining list was already compared by native Ilst verification.
    if original.primary_tag_type() != TagType::Mp4Ilst {
        ensure!(
            front_covers(original).skip(1).eq(front_covers(written)),
            "manual cover clear did not round-trip"
        );
    }
    Ok(primary_cover(original).is_some())
}
