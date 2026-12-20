use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use lofty::ogg::OggPictureStorage;

const PNG: &str = concat!(
    "iVBORw0KGgoAAAANSUhEUgAAABIAAAAaCAIAAAA1/5ttAAAACXBIWXMAAAABAAAAAQBPJcTW",
    "AAAAHElEQVR4nGP8w0AOYCFL16i2UW2j2ka1jWojAAChfgFiXdbFvAAAAABJRU5ErkJggg=="
);
const JPEG: &str = concat!(
    "/9j/4AAQSkZJRgABAgAAAQABAAD//gAQTGF2YzYzLjI0LjEwMAD/2wBDAAgEBAQEBAUFBQUF",
    "BQYGBgYGBgYGBgYGBgYHBwcICAgHBwcGBgcHCAgICAkJCQgICAgJCQoKCgwMCwsODg4RERT/",
    "xABNAAEBAAAAAAAAAAAAAAAAAAAABgEBAQEAAAAAAAAAAAAAAAAAAAYHEAEAAAAAAAAAAAAA",
    "AAAAAAAAEQEAAAAAAAAAAAAAAAAAAAAA/8AAEQgAFgAUAwEiAAIRAAMRAP/aAAwDAQACEQMR",
    "AD8AiwEm38AAAAAB/9k="
);

fn patch(data: &str) -> TagPatch {
    TagPatch {
        cover: Some(data.into()),
        ..Default::default()
    }
}

fn picture(kind: PictureType, description: &str) -> Picture {
    Picture::unchecked(STANDARD.decode(PNG).unwrap())
        .pic_type(kind)
        .mime_type(MimeType::Png)
        .description(description.to_owned())
        .build()
}

#[test]
fn cover_only_preview_replay_clear_and_no_op() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    for path in ["audio.mp3", "audio.flac"] {
        let (file, frames) = fixture(path);
        let disk_path = root.join(path);
        disk::write(&disk_path, file)?;
        for (data, changed, replaced) in [
            (PNG, true, false),
            (PNG, false, false),
            (JPEG, true, true),
            ("", true, true),
            ("", false, false),
        ] {
            let patch = patch(data);
            let identity = file_identity(&disk_path)?;
            let snapshot = inspect_edit(&root, path)?;
            let review = inspect_edit_precondition(
                &root,
                path,
                &identity,
                Some(&snapshot.revision),
                Some(&patch),
            )?
            .context("missing cover preview")?;
            assert!(review.replaced.is_empty());
            assert_eq!(
                (review.cover_changed, review.cover_replaced),
                (changed, replaced)
            );
            let plan = plan_inventory_edit(&root, path, &identity, &review.signature, &patch)?;
            if !changed {
                assert!(matches!(plan, Plan::Done(item) if item.status == ItemStatus::Unchanged));
                assert_eq!(snapshot.revision, inspect_edit(&root, path)?.revision);
                continue;
            }
            let Plan::Write(intent) = plan else {
                anyhow::bail!("expected cover write")
            };
            let reserved = checkpoint(&root, &intent)?;
            let ready = checkpoint(&root, &reserved).with_context(|| format!("stage {path}"))?;
            assert!(ready.patch.is_none());
            let item = done(&root, &ready)?;
            assert_eq!(item.status, ItemStatus::Updated, "{path}: {item:?}");
            assert_eq!(item.updated_fields, [TagField::Artwork]);
            assert_eq!(done(&root, &ready)?.updated_fields, [TagField::Artwork]);
            let after = inspect_edit(&root, path)?;
            assert_eq!(after.tags, snapshot.tags);
            assert_eq!(after.has_cover, !data.is_empty());
            assert_eq!(
                read_cover(&root, path, &after.revision)?,
                patch.cover_artwork()?
            );
            assert!(disk::read(&disk_path)?.ends_with(&frames));
        }
    }
    Ok(())
}

#[test]
fn id3_front_edit_detects_conflicts_and_preserves_other_pictures_and_custom_frames() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "song.wav";
    let disk_path = root.join(path);
    write_wav(&disk_path)?;
    let mut tag = Id3v2Tag::new();
    tag.insert_user_text("Credit".into(), "Keep".into());
    let back = picture(PictureType::CoverBack, "Back");
    let other = picture(PictureType::Other, "Booklet");
    tag.insert_picture(back.clone());
    tag.insert_picture(other.clone());
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    let identity = file_identity(&disk_path)?;
    let request = patch(JPEG);
    let review = inspect_edit_precondition(&root, path, &identity, None, Some(&request))?
        .context("missing cover preview")?;
    assert!(review.cover_changed && !review.cover_replaced);
    tag.insert_picture(picture(PictureType::CoverFront, "Original"));
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    let error =
        plan_inventory_edit(&root, path, &identity, &review.signature, &request).unwrap_err();
    assert!(error.is::<RevisionChanged>());
    assert_eq!(edit(&root, path, request)?.status, ItemStatus::Updated);
    assert_eq!(edit(&root, path, patch(""))?.status, ItemStatus::Updated);
    let parsed = parse(&File::open(&disk_path)?, path)?;
    assert_eq!(parsed.primary_tag().unwrap().pictures(), [back, other]);
    assert_eq!(
        read_id3(&File::open(&disk_path)?, FileType::Wav)?.get_user_text("Credit"),
        Some("Keep")
    );
    Ok(())
}

#[test]
fn flac_preserves_picture_blocks_during_text_and_combined_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "audio.flac";
    let disk_path = root.join(path);
    disk::write(&disk_path, fixture(path).0)?;
    let mut tag = VorbisComments::new();
    tag.push("CUSTOM".into(), "One".into());
    tag.push("CUSTOM".into(), "Two".into());
    tag.insert_picture(picture(PictureType::CoverBack, "Back"), None)?;
    tag.insert_picture(picture(PictureType::CoverFront, "Front"), None)?;
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    let mut request = TagPatch::default();
    request.set.title = Some("Title".into());
    assert_eq!(
        edit(&root, path, request.clone())?.status,
        ItemStatus::Updated
    );
    let read = || read_vorbis(&File::open(&disk_path)?, FileType::Flac);
    assert_eq!(read()?.pictures(), tag.pictures());
    request.set.title = Some("Edited".into());
    request.cover = Some(JPEG.into());
    assert_eq!(edit(&root, path, request)?.status, ItemStatus::Updated);
    let after = read()?;
    assert_eq!(after.title().as_deref(), Some("Edited"));
    assert_eq!(after.get_all("CUSTOM").collect::<Vec<_>>(), ["One", "Two"]);
    assert_eq!(after.pictures()[0], tag.pictures()[0]);
    assert_eq!(after.pictures()[1].0.data(), STANDARD.decode(JPEG)?);
    assert_eq!(after.pictures()[1].0.description(), Some("Front"));
    assert_eq!(edit(&root, path, patch(""))?.status, ItemStatus::Updated);
    assert_eq!(read()?.pictures(), &tag.pictures()[..1]);
    Ok(())
}

#[test]
fn resumed_cover_write_rejects_a_truncated_image_before_publication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "song.wav";
    let disk_path = root.join(path);
    write_wav(&disk_path)?;
    let before = disk::read(&disk_path)?;
    let revision = inspect_edit(&root, path)?.revision;
    let Plan::Write(intent) = plan_edit(&root, path, &revision, &patch(PNG))? else {
        anyhow::bail!("expected cover write")
    };
    let mut reserved = checkpoint(&root, &intent)?;
    reserved.patch.as_mut().unwrap().cover = Some(STANDARD.encode(b"\x89PNG\r\n\x1a\n"));
    let item = done(&root, &reserved)?;
    assert_eq!(item.status, ItemStatus::Failed);
    assert_eq!(disk::read(disk_path)?, before);
    assert_eq!(disk::read_dir(&root)?.count(), 1);
    Ok(())
}

#[test]
#[ignore = "requires existing ffmpeg with an AAC encoder"]
fn mp4_edits_only_first_picture_even_when_replacement_matches_second() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let path = "audio.m4a";
    let disk_path = root.join(path);
    write_m4a(&disk_path)?;
    let read = || manual::read_mp4(&File::open(&disk_path)?);
    let mut tag = read()?;
    tag.set_title("Keep".into());
    tag.insert_picture(
        Picture::unchecked(STANDARD.decode(JPEG)?)
            .mime_type(MimeType::Jpeg)
            .build(),
    );
    tag.insert_picture(
        Picture::unchecked(STANDARD.decode(PNG)?)
            .mime_type(MimeType::Png)
            .build(),
    );
    tag.save_to_path(&disk_path, WriteOptions::default())?;
    for (data, count) in [(PNG, 2), ("", 1), ("", 0)] {
        assert_eq!(edit(&root, path, patch(data))?.status, ItemStatus::Updated);
        let written = read()?;
        assert_eq!(written.title().as_deref(), Some("Keep"));
        let pictures: Vec<_> = written
            .pictures()
            .into_iter()
            .flatten()
            .map(Picture::data)
            .collect();
        let expected = STANDARD.decode(PNG)?;
        assert_eq!(pictures, vec![expected.as_slice(); count]);
    }
    Ok(())
}
