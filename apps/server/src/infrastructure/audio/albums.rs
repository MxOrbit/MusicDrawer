use lofty::file::{TaggedFile, TaggedFileExt};
use lofty::mp4::{AtomData, AtomIdent, Ilst};
use lofty::tag::{ItemKey, Tag};

use crate::domain::organization::AlbumTags;

pub(super) fn generic_tags(file: &TaggedFile) -> AlbumTags {
    // Native tags take precedence over legacy copies. Separate tag formats
    // may disagree and give no basis to align their album names and release IDs.
    let has_release = |tag: &&Tag| {
        tag.get_strings(ItemKey::AlbumTitle)
            .chain(tag.get_strings(ItemKey::MusicBrainzReleaseId))
            .any(|value| !value.trim().is_empty())
    };
    file.primary_tag()
        .filter(has_release)
        .or_else(|| file.tags().iter().find(has_release))
        .or_else(|| {
            file.tags()
                .iter()
                .find(|tag| tag.get_string(ItemKey::ReleaseDate).is_some())
        })
        .map(from_tag)
        .unwrap_or_default()
}

fn from_tag(tag: &Tag) -> AlbumTags {
    let values = |key| tag.get_strings(key).map(str::to_owned).collect::<Vec<_>>();
    let dates = [ItemKey::ReleaseDate, ItemKey::RecordingDate, ItemKey::Year]
        .into_iter()
        .map(values)
        .find(|values| values.iter().any(|value| !value.trim().is_empty()))
        .unwrap_or_default();
    let positions = |key| tag.get_strings(key).map(position).collect();
    let totals: Vec<_> = tag.get_strings(ItemKey::DiscTotal).map(positive).collect();
    let disc_totals = if totals.is_empty() {
        tag.get_strings(ItemKey::DiscNumber)
            .map(|value| value.split_once('/').and_then(|(_, total)| positive(total)))
            .collect()
    } else {
        totals
    };
    AlbumTags {
        albums: values(ItemKey::AlbumTitle),
        release_ids: values(ItemKey::MusicBrainzReleaseId),
        album_artists: values(ItemKey::AlbumArtist),
        track_artists: values(ItemKey::TrackArtist),
        dates,
        release_dates: Some(values(ItemKey::ReleaseDate)),
        discs: positions(ItemKey::DiscNumber),
        disc_totals,
        tracks: positions(ItemKey::TrackNumber),
        compilation: tag.get_strings(ItemKey::FlagCompilation).any(compilation),
    }
}

fn position(value: &str) -> Option<u32> {
    // Track and disc numbers may include the total (e.g. 3/12).
    let number = value.split_once('/').map_or(value, |(number, _)| number);
    positive(number)
}

fn positive(value: &str) -> Option<u32> {
    value.trim().parse().ok().filter(|number| *number != 0)
}

fn compilation(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no"
    )
}

pub(super) fn mp4_tags(ilst: &Ilst) -> AlbumTags {
    let values = |key| {
        let Ok(ident) = AtomIdent::try_from(&key) else {
            return Vec::new();
        };
        ilst.into_iter()
            .filter(|atom| atom.ident() == &ident)
            .flat_map(|atom| atom.data())
            .filter_map(|data| match data {
                AtomData::UTF8(text) | AtomData::UTF16(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    let positions = |id, offset: usize| {
        ilst.into_iter()
            .filter(move |atom| atom.ident() == &AtomIdent::Fourcc(id))
            .flat_map(|atom| atom.data())
            .map(|data| match data {
                AtomData::Unknown { data, .. } if data.len() >= 6 => {
                    let value = u16::from_be_bytes([data[offset], data[offset + 1]]);
                    (value != 0).then_some(u32::from(value))
                }
                _ => None,
            })
            .collect()
    };
    let dates = [ItemKey::ReleaseDate, ItemKey::RecordingDate, ItemKey::Year]
        .into_iter()
        .map(values)
        .find(|values| values.iter().any(|value| !value.trim().is_empty()))
        .unwrap_or_default();
    AlbumTags {
        albums: values(ItemKey::AlbumTitle),
        release_ids: values(ItemKey::MusicBrainzReleaseId),
        album_artists: values(ItemKey::AlbumArtist),
        track_artists: values(ItemKey::TrackArtist),
        dates,
        release_dates: Some(values(ItemKey::ReleaseDate)),
        discs: positions(*b"disk", 2),
        disc_totals: positions(*b"disk", 4),
        tracks: positions(*b"trkn", 2),
        compilation: ilst
            .into_iter()
            .filter(|atom| atom.ident() == &lofty::mp4::constants::flags::COMPILATION)
            .flat_map(|atom| atom.data())
            .any(|data| matches!(data, AtomData::Bool(true))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::organization::{
        GroupAlbumsOptions, GroupAlbumsTarget, ReleaseMode, group_album_targets,
    };
    use crate::infrastructure::audio::{read_albums, read_with_identity, tests::write_wav};
    use crate::infrastructure::filesystem::identity;
    use anyhow::{Result, ensure};
    use lofty::TextEncoding;
    use lofty::config::WriteOptions;
    use lofty::id3::v2::{Frame, FrameId, Id3v2Tag, TimestampFrame};
    use lofty::tag::{Accessor, TagExt};
    use std::process::Command;

    const FIRST: &str = "5a271ed1-b8e4-4a9b-a568-5aa60f9c319a";
    const SECOND: &str = "1f2a8d0f-2124-4c24-b8d0-c7f59e4510b1";

    fn options() -> GroupAlbumsOptions {
        GroupAlbumsOptions {
            destination: "Library".into(),
            release_mode: ReleaseMode::Link,
            additional_directory: Some(String::new()),
            update_cue: true,
            attachment_policy: Default::default(),
        }
    }

    #[test]
    fn id3_multivalue_albums_and_ids_keep_names_and_primary_position() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "Unrelated filename.WAV";
        let file = root.join(path);
        write_wav(&file)?;

        let mut id3 = Id3v2Tag::new();
        id3.set_album("Original/Release\0The Collection".into());
        id3.set_title("The Song".into());
        id3.set_disk(2);
        id3.set_disk_total(3);
        id3.set_track(4);
        id3.insert_user_text("MusicBrainz Album Id".into(), format!("{FIRST}\0{SECOND}"));
        id3.save_to_path(&file, WriteOptions::default())?;

        let (media, observed, tags) = read_albums(&root, path)?;
        assert_eq!(observed, identity(&root, path)?);
        assert_eq!(media.album.as_deref(), Some("Original/Release"));
        assert_eq!(tags.albums, ["Original/Release", "The Collection"]);
        assert_eq!(tags.release_ids, [FIRST, SECOND]);
        let slots = crate::domain::organization::music_releases(&tags).unwrap();
        assert_eq!(slots[0].disc_total(), Some(3));
        assert!(slots[0].multi_disc());
        assert_eq!(slots[1].disc_total(), None);
        assert!(!slots[1].multi_disc());
        let GroupAlbumsTarget::Targets { primary, others } =
            group_album_targets(path, &media, &tags, &options())
        else {
            panic!("expected targets for {tags:?}");
        };
        assert_eq!(primary.path, "Library/Original_Release/2-04 - The Song.WAV");
        assert_eq!(primary.release_key, Some(format!("mb:{FIRST}")));
        assert_eq!(others.len(), 2);
        assert_eq!(others[0].path, "Library/The Collection/The Song.WAV");
        assert_eq!(others[0].release_key, Some(format!("mb:{SECOND}")));
        assert_eq!(others[1].path, "The Song.WAV");
        assert_eq!(others[1].release_key, None);

        let mut options = options();
        options.release_mode = ReleaseMode::First;
        options.additional_directory = None;
        let GroupAlbumsTarget::Targets { others, .. } =
            group_album_targets(path, &media, &tags, &options)
        else {
            panic!("expected primary target");
        };
        assert!(others.is_empty());
        Ok(())
    }

    #[test]
    fn disc_totals_include_embedded_pairs_and_aligned_native_mp4_slots() {
        let mut tag = Tag::new(lofty::tag::TagType::VorbisComments);
        tag.insert_text(ItemKey::AlbumTitle, "Set".into());
        tag.insert_text(ItemKey::DiscNumber, "1/2".into());
        let tags = from_tag(&tag);
        assert_eq!(tags.discs, [Some(1)]);
        assert_eq!(tags.disc_totals, [Some(2)]);
        tag.insert_text(ItemKey::DiscTotal, "3".into());
        assert_eq!(from_tag(&tag).disc_totals, [Some(3)]);

        let mut ilst = Ilst::new();
        ilst.set_disk(1);
        ilst.set_disk_total(4);
        let tags = mp4_tags(&ilst);
        assert_eq!(tags.discs, [Some(1)]);
        assert_eq!(tags.disc_totals, [Some(4)]);
    }

    #[test]
    fn id3_slashes_do_not_correlate_with_multiple_release_ids() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "ambiguous.wav";
        let file = root.join(path);
        write_wav(&file)?;
        let mut id3 = Id3v2Tag::new();
        id3.set_album("A/B".into());
        id3.insert_user_text("MusicBrainz Album Id".into(), format!("{FIRST}\0{SECOND}"));
        id3.save_to_path(&file, WriteOptions::default())?;

        let (media, _, tags) = read_albums(&root, path)?;
        assert_eq!(tags.albums, ["A/B"]);
        assert_eq!(
            group_album_targets(path, &media, &tags, &options()),
            GroupAlbumsTarget::Skipped("album_metadata_ambiguous")
        );
        Ok(())
    }

    #[test]
    fn wav_reads_only_tdrl_as_an_explicit_release_date() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "fixture.wav";
        let file = root.join(path);
        write_wav(&file)?;

        let (_, _, tags) = read_albums(&root, path)?;
        assert_eq!(tags.release_dates, None);

        let timestamp = |id: &'static str, value: &str| -> Result<Frame<'static>> {
            Ok(Frame::Timestamp(TimestampFrame::new(
                FrameId::Valid(id.into()),
                TextEncoding::UTF8,
                value.parse()?,
            )))
        };
        let mut id3 = Id3v2Tag::new();
        id3.set_album("The Album".into());
        id3.insert(timestamp("TDRC", "2001-02-03")?);
        id3.insert(timestamp("TDOR", "1999-04-05")?);
        id3.save_to_path(&file, WriteOptions::default())?;

        let (_, _, tags) = read_albums(&root, path)?;
        assert_eq!(tags.dates, ["2001-02-03"]);
        assert_eq!(tags.release_dates, Some(vec![]));

        id3.insert(timestamp("TDRL", "2003-06-07")?);
        id3.save_to_path(&file, WriteOptions::default())?;

        let (_, _, tags) = read_albums(&root, path)?;
        assert_eq!(tags.dates, ["2003-06-07"]);
        assert_eq!(tags.release_dates.unwrap(), ["2003-06-07"]);
        Ok(())
    }

    #[test]
    #[ignore = "requires ffmpeg with FLAC and AAC encoders"]
    fn reads_repeated_vorbis_comments_and_native_mp4_data_atoms() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        for (path, codec) in [("fixture.flac", "flac"), ("fixture.m4a", "aac")] {
            let file = root.join(path);
            let output = Command::new("ffmpeg")
                .args([
                    "-nostdin", "-v", "error", "-f", "lavfi", "-i", "anullsrc", "-t", "0.1",
                    "-c:a", codec,
                ])
                .arg(&file)
                .output()?;
            ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );

            if codec == "flac" {
                let mut comments = lofty::ogg::VorbisComments::default();
                for album in ["Original/Release", "Collection"] {
                    comments.push("ALBUM".into(), album.into());
                }
                for id in [FIRST, SECOND] {
                    comments.push("MUSICBRAINZ_ALBUMID".into(), id.into());
                }
                comments.push("DATE".into(), "2001-02-03".into());
                comments.push("RELEASEDATE".into(), "2003-06-07".into());
                comments.push("DISCNUMBER".into(), "1".into());
                comments.push("TOTALDISCS".into(), "2".into());
                comments.save_to_path(&file, WriteOptions::default())?;
            } else {
                let mut ilst = Ilst::new();
                ilst.set_disk(1);
                ilst.set_disk_total(2);
                for (key, values) in [
                    (ItemKey::AlbumTitle, ["Original/Release", "Collection"]),
                    (ItemKey::MusicBrainzReleaseId, [FIRST, SECOND]),
                ] {
                    let ident = AtomIdent::try_from(&key)?.into_owned();
                    for value in values {
                        ilst.insert(lofty::mp4::Atom::new(
                            ident.clone(),
                            AtomData::UTF8(value.into()),
                        ));
                    }
                }
                for (key, date) in [
                    (ItemKey::RecordingDate, "2001-02-03"),
                    (ItemKey::ReleaseDate, "2003-06-07"),
                ] {
                    ilst.insert(lofty::mp4::Atom::new(
                        AtomIdent::try_from(&key)?.into_owned(),
                        AtomData::UTF8(date.into()),
                    ));
                }
                ilst.save_to_path(&file, WriteOptions::default())?;
            }

            let (media, observed, tags) = read_albums(&root, path)?;
            assert_eq!(observed, identity(&root, path)?);
            assert_eq!(media.album.as_deref(), Some("Original/Release"), "{path}");
            assert_eq!(tags.albums, ["Original/Release", "Collection"], "{path}");
            assert_eq!(tags.release_ids, [FIRST, SECOND], "{path}");
            assert_eq!(tags.discs, [Some(1)], "{path}");
            assert_eq!(tags.disc_totals, [Some(2)], "{path}");
            assert_eq!(
                tags.release_dates.as_deref().unwrap(),
                ["2003-06-07"],
                "{path}"
            );
            let (cached, identity) = read_with_identity(&root, path)?;
            assert_eq!(identity, observed);
            assert_eq!(cached, media);
            assert_eq!(cached.cache.unwrap().albums, tags);
            let GroupAlbumsTarget::Targets { primary, others } =
                group_album_targets(path, &media, &tags, &options())
            else {
                panic!("expected targets for {tags:?}");
            };
            assert_eq!(
                primary.path,
                format!("Library/Original_Release (2003-06-07)/{path}")
            );
            assert_eq!(others[0].path, format!("Library/Collection/{path}"));
        }
        Ok(())
    }
}
