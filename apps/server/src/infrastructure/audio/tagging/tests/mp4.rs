use super::*;
use lofty::mp4::{Atom, AtomData, AtomIdent, Ilst};

const ARTIST: AtomIdent<'static> = AtomIdent::Fourcc(*b"\xa9ART");
const COVER: AtomIdent<'static> = AtomIdent::Fourcc(*b"covr");
const LYRICS: AtomIdent<'static> = AtomIdent::Fourcc(*b"\xa9lyr");

fn multivalue_file(path: &Path, lyrics: bool) -> Result<Ilst> {
    refinement::write_m4a(path)?;
    let mut tag = manual::read_mp4(&File::open(path)?)?;
    tag.set_title("Original".into());
    tag.set_track_total(12);
    tag.set_disk_total(3);
    for artist in ["One", "Two"] {
        tag.insert(Atom::new(ARTIST, AtomData::UTF8(artist.into())));
    }
    for data in [b"\x89PNG\r\n\x1a\nA", b"\x89PNG\r\n\x1a\nB"] {
        tag.insert_picture(
            Picture::unchecked(data.to_vec())
                .mime_type(MimeType::Png)
                .build(),
        );
    }
    if lyrics {
        for text in ["[ti:Title]", "Words"] {
            tag.insert(Atom::new(LYRICS, AtomData::UTF8(text.into())));
        }
    }
    tag.save_to_path(path, WriteOptions::default())?;
    let before = manual::read_mp4(&File::open(path)?)?;
    for key in [COVER, ARTIST] {
        assert_eq!(before.get(&key).unwrap().data().count(), 2);
    }
    Ok(before)
}

#[test]
#[ignore = "requires existing ffmpeg with an AAC encoder"]
fn provider_title_preserves_all_native_values() -> Result<()> {
    check_title_write(false)
}

#[test]
#[ignore = "requires existing ffmpeg with an AAC encoder"]
fn provider_title_preserves_all_native_values_with_lyrics() -> Result<()> {
    check_title_write(true)
}

fn check_title_write(lyrics: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "audio.m4a";
    let path = root.join(name);
    let before = multivalue_file(&path, lyrics)?;
    // Locked fields have already been filtered out of the provider values.
    let values = TagValues {
        title: Some("Retitled".into()),
        ..Default::default()
    };
    let intent = ready(&root, name, &values, true)?;
    assert_eq!(done(&root, &intent)?.status, ItemStatus::Updated);
    let after = manual::read_mp4(&File::open(&path)?)?;
    assert_eq!(after.title().as_deref(), Some("Retitled"));
    for key in [ARTIST, COVER, LYRICS] {
        assert_eq!(after.get(&key), before.get(&key), "{key:?}");
    }
    Ok(())
}

#[test]
#[ignore = "requires existing ffmpeg with an AAC encoder"]
fn verification_rejects_lost_secondary_values() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("audio.m4a");
    let native = multivalue_file(&path, true)?;
    let expected = parse(&File::open(&path)?, "audio.m4a")?;
    for key in [ARTIST, COVER] {
        let mut damaged = Ilst::new();
        for atom in &native {
            if atom.ident() == &key {
                let first = atom.data().next().unwrap().clone();
                damaged.insert(Atom::new(key.clone(), first));
            } else {
                damaged.insert(atom.clone());
            }
        }
        damaged.save_to_path(&path, WriteOptions::default())?;
        let file = File::open(&path)?;
        let generic = expected.primary_tag().unwrap();
        verify_provider(&file, "audio.m4a", generic, None, false, None)?;
        assert!(
            verify_provider(
                &file,
                "audio.m4a",
                generic,
                None,
                false,
                Some(native.clone())
            )
            .is_err()
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires existing ffmpeg with an AAC encoder"]
fn provider_overwrite_updates_lyrics_and_preserves_totals_and_secondary_picture() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let name = "audio.m4a";
    let path = root.join(name);
    let before = multivalue_file(&path, true)?;
    let replacement = b"\x89PNG\r\n\x1a\nC";
    let values = TagValues {
        artist: Some("Replacement".into()),
        album: Some("Album".into()),
        album_artist: Some("Album artist".into()),
        date: Some("2025-10-31".into()),
        recording_id: Some("b25d133c-c925-44af-9b91-2f29816bdcc6".into()),
        release_id: Some("d184e526-6621-43c0-87db-c5fd8df18c40".into()),
        track: Some(4),
        disc: Some(2),
        lyrics: Some("[00:01.00]Provider".into()),
        artwork: Some(Artwork {
            mime: "image/png".into(),
            data: replacement.to_vec(),
        }),
        ..Default::default()
    };
    let intent = ready(&root, name, &values, true)?;
    assert_eq!(done(&root, &intent)?.status, ItemStatus::Updated);
    let after = manual::read_mp4(&File::open(&path)?)?;
    assert_eq!(after.track_total(), Some(12));
    assert_eq!(after.disk_total(), Some(3));
    assert_eq!(after.artist().as_deref(), Some("Replacement"));
    assert_eq!(after.get(&ARTIST).unwrap().data().count(), 1);
    assert_eq!(
        after.get(&LYRICS),
        Some(&Atom::new(LYRICS, AtomData::UTF8(values.lyrics.unwrap())))
    );
    let mut images = after.pictures().unwrap();
    assert_eq!(images.next().unwrap().data(), replacement);
    assert_eq!(images.next(), before.pictures().unwrap().nth(1));
    assert!(images.next().is_none());
    Ok(())
}
