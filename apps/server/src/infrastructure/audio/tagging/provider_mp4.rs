use super::*;
use lofty::mp4::{Atom, AtomData, AtomIdent, Ilst, Mp4File};

// The generic snapshot exposes only the first value of most MP4 atoms.
// Use it for the requested values, never as the base of the new ilst.
pub(super) fn patch(native: &mut Ilst, edit: &Edit) -> Result<()> {
    for field in &edit.changed {
        let key = match field {
            TagField::Title => ItemKey::TrackTitle,
            TagField::Artist => ItemKey::TrackArtist,
            TagField::Album => ItemKey::AlbumTitle,
            TagField::AlbumArtist => ItemKey::AlbumArtist,
            TagField::Date => ItemKey::RecordingDate,
            TagField::RecordingId => ItemKey::MusicBrainzRecordingId,
            TagField::ReleaseId => ItemKey::MusicBrainzReleaseId,
            TagField::Lyrics => ItemKey::Lyrics,
            TagField::Track => {
                native.set_track(edit.tag.track().context("missing MP4 track")?);
                continue;
            }
            TagField::Disc => {
                native.set_disk(edit.tag.disk().context("missing MP4 disc")?);
                continue;
            }
            TagField::Artwork => {
                let cover = edit.tag.pictures().first().context("missing MP4 cover")?;
                replace_cover(native, cover.clone())?;
                continue;
            }
            _ => anyhow::bail!("unsupported MP4 provider field: {field:?}"),
        };
        let ident = AtomIdent::try_from(key)?;
        let value = edit.tag.get_string(key).context("missing MP4 text")?;
        native.retain(|atom| atom.ident() != &ident);
        native.insert(Atom::new(ident, AtomData::UTF8(value.to_owned())));
    }
    Ok(())
}

fn replace_cover(native: &mut Ilst, mut cover: Picture) -> Result<()> {
    let ident = AtomIdent::Fourcc(*b"covr");
    let mut entries: Vec<_> = native.remove(&ident).flat_map(Atom::into_data).collect();
    cover.set_pic_type(PictureType::Other);
    if let Some(first) = entries
        .iter_mut()
        .find(|v| matches!(v, AtomData::Picture(_)))
    {
        *first = AtomData::Picture(cover);
    } else {
        entries.insert(0, AtomData::Picture(cover));
    }
    native.insert(Atom::from_collection(ident, entries).context("empty MP4 cover atom")?);
    Ok(())
}

pub(super) fn verify(mut file: &File, expected: &Ilst) -> Result<TaggedFile> {
    file.rewind()?;
    let options = ParseOptions::new().parsing_mode(ParsingMode::Strict);
    let written = Mp4File::read_from(&mut BufReader::new(file), options)?;
    ensure!(
        written.ilst() == Some(expected),
        "MP4 atoms did not round-trip"
    );
    Ok(super::super::mp4_snapshot(written))
}
