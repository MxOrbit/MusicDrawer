use std::io::Cursor;

use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

fn merge_request() -> Value {
    json!({
        "kind": "archive_albums",
        "directory": "Inbox",
        "archive_albums": {
            "destination": "Library",
            "directory_template": "{album}"
        }
    })
}

fn assert_attachment(results: &[Value], source: &str, target: &str, action: &str) {
    assert!(
        results.iter().any(|result| {
            result["source"] == source && result["target"] == target && result["action"] == action
        }),
        "missing attachment {action} for {source} to {target}: {results:#?}"
    );
}

#[tokio::test]
async fn identical_audio_and_lyrics_survive_with_one_shared_collision_number() -> Result<()> {
    const SOURCE: &str = "Inbox/New/song.wav";
    const TARGET: &str = "Library/Record/song.wav";
    const MERGED: &str = "Library/Record/song (3).wav";
    let fixture = Fixture::new().await?;
    track(&fixture.root.join(SOURCE), "Record", 1, RELEASE)?;
    fs::create_dir(fixture.root.join("Library/Record"))?;
    fs::copy(fixture.root.join(SOURCE), fixture.root.join(TARGET))?;
    let original = fs::read(fixture.root.join(SOURCE))?;
    let source_inode = identity(&fixture.root.join(SOURCE))?;
    let target_inode = identity(&fixture.root.join(TARGET))?;
    fs::write(
        fixture.root.join("Inbox/New/song.lrc"),
        b"[00:00.00]Incoming",
    )?;
    fs::write(
        fixture.root.join("Library/Record/song.lrc"),
        b"[00:00.00]Existing",
    )?;
    fs::write(
        fixture.root.join("Library/Record/song (2).lrc"),
        b"reserved lyric name",
    )?;

    let (job, rows) = fixture.submit(merge_request()).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    let result = row(&rows, SOURCE);
    assert_eq!(result.actual_path, MERGED);
    assert_reason(result, "album_merged");
    assert_reason(result, "album_collision_kept");
    let details = fixture.details_json(&job, SOURCE).await?;
    assert_eq!(details["collision_kept"], true, "{details:#}");
    assert_eq!(details["file_errors"], json!([]), "{details:#}");

    for (path, inode) in [(TARGET, target_inode), (MERGED, source_inode)] {
        assert_eq!(fs::read(fixture.root.join(path))?, original);
        assert_eq!(identity(&fixture.root.join(path))?, inode);
    }
    for (path, bytes) in [
        ("song.lrc", "[00:00.00]Existing"),
        ("song (2).lrc", "reserved lyric name"),
        ("song (3).lrc", "[00:00.00]Incoming"),
    ] {
        assert_eq!(
            fs::read(fixture.root.join("Library/Record").join(path))?,
            bytes.as_bytes()
        );
    }
    assert!(!fixture.root.join("Inbox/New").exists());
    assert!(!fixture.root.join("Library/Record/song (2).wav").exists());

    let prefix = format!("/api/jobs/{}", job.id);
    let (status, counts) = fixture
        .request("GET", &format!("{prefix}/reason-counts"), Value::Null)
        .await?;
    assert_eq!(status, StatusCode::OK);
    for reason in ["album_merged", "album_collision_kept"] {
        assert_eq!(counts[reason], 1, "{counts}");
        let (status, items) = fixture
            .request(
                "GET",
                &format!("{prefix}/items?reason={reason}"),
                Value::Null,
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        let [item]: [JobFile; 1] = serde_json::from_value(items)?;
        let current = item.current.context("moved audio must be indexed")?;
        assert_eq!(current.path, MERGED);
        let (status, selection) = fixture
            .request(
                "POST",
                &format!("{prefix}/selection"),
                json!({"reason":reason}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(selection["ids"], json!([current.id]));
    }

    let (retry, rows) = fixture.submit(merge_request()).await?;
    assert!(rows.is_empty(), "{retry:?} {rows:?}");
    assert_eq!(identity(&fixture.root.join(MERGED))?, source_inode);
    assert_eq!(
        fs::read_dir(fixture.root.join("Library/Record"))?.count(),
        5
    );
    Ok(())
}

const CUE: &str = "REM 测试曲目\r\nFILE \"One song.wav\" WAVE\r\n  TRACK 01 AUDIO\r\n    INDEX 01 00:00:00\r\nFILE \"CD2/Two song.wav\" WAVE\r\n  TRACK 02 AUDIO\r\n    INDEX 01 00:00:00\r\n";
const UPDATED_CUE: &str = "REM 测试曲目\r\nFILE \"One song (2).wav\" WAVE\r\n  TRACK 01 AUDIO\r\n    INDEX 01 00:00:00\r\nFILE \"CD2/Two song (2).wav\" WAVE\r\n  TRACK 02 AUDIO\r\n    INDEX 01 00:00:00\r\n";

fn cue_utf16(text: &str) -> Vec<u8> {
    [0xff, 0xfe]
        .into_iter()
        .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
        .collect()
}

#[tokio::test]
async fn archive_defaults_choose_best_attachments_and_update_cue_references() -> Result<()> {
    attachment_policy_case(false).await
}

#[tokio::test]
async fn source_archive_keep_all_deduplicates_only_identical_attachments_and_keeps_cue_bytes()
-> Result<()> {
    attachment_policy_case(true).await
}

async fn attachment_policy_case(keep_all: bool) -> Result<()> {
    let fixture = Fixture::new().await?;
    let source = fixture.root.join("Inbox/New");
    let target = fixture.root.join("Library/Record");
    // A disc subdirectory and two same-name audio files trigger two CUE path changes.
    for (directory, disc) in [("One song.wav", 1), ("CD2/Two song.wav", 2)] {
        track(&source.join(directory), "Record", disc, RELEASE)?;
        track(&target.join(directory), "Record", disc, RELEASE)?;
    }
    let original_cue = cue_utf16(CUE);
    for directory in [&source, &target] {
        fs::create_dir(directory.join("Artwork"))?;
        fs::write(directory.join("Album.cue"), &original_cue)?;
        fs::write(directory.join("Artwork/equal.log"), b"same bytes")?;
    }
    fs::write(source.join("Artwork/info.nfo"), b"more complete notes")?;
    fs::write(target.join("Artwork/info.nfo"), b"old notes")?;
    fs::write(source.join("Artwork/tie.txt"), b"new")?;
    fs::write(target.join("Artwork/tie.txt"), b"old")?;
    fs::write(source.join("Artwork/move.txt"), b"source only")?;
    fs::write(source.join("Artwork/opaque.bin"), b"unknown source")?;
    fs::write(target.join("Artwork/foreign.bin"), b"unknown target")?;

    let (job, rows) = if keep_all {
        let mut options = merge_request()["archive_albums"].clone();
        options["attachment_policy"] = json!("keep_all");
        options["update_cue"] = json!(false);
        let config = json!({
            "directory": "Inbox",
            "grace_seconds": 0,
            "actions": [{"action":{"kind":"archive_albums","archive_albums":options}}]
        });
        let (status, saved) = fixture.request("POST", "/api/sources", config).await?;
        assert_eq!(status, StatusCode::CREATED, "{saved}");
        let saved_options = &saved["config"]["actions"][0]["action"]["archive_albums"];
        assert_eq!(saved_options["attachment_policy"], "keep_all");
        assert_eq!(saved_options["update_cue"], false);
        let id = saved["id"].as_str().context("source ID")?;
        let (status, queued) = fixture
            .request(
                "POST",
                &format!("/api/sources/{id}/run/archive_albums"),
                Value::Null,
            )
            .await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
        fixture
            .finish(queued["id"].as_str().context("archive job ID")?)
            .await?
    } else {
        fixture.submit(merge_request()).await?
    };
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (2, 0, 0),
        "{rows:?}"
    );
    for item in &rows {
        assert_reason(item, "album_merged");
        assert_reason(item, "album_collision_kept");
    }

    assert_eq!(fs::read(target.join("Album.cue"))?, original_cue);
    assert_eq!(
        fs::read(target.join("Album (2).cue"))?,
        if keep_all {
            original_cue
        } else {
            cue_utf16(UPDATED_CUE)
        }
    );
    let mut attachment_results = Vec::new();
    for item in &rows {
        let row_details = fixture.details_json(&job, &item.path).await?;
        assert_eq!(row_details["file_errors"], json!([]), "{row_details:#}");
        if let Some(attachments) = row_details["attachments"].as_array() {
            attachment_results.extend_from_slice(attachments);
        }
    }
    assert_attachment(
        &attachment_results,
        "Inbox/New/Album.cue",
        "Library/Record/Album (2).cue",
        "renamed",
    );
    assert_attachment(
        &attachment_results,
        "Inbox/New/Artwork/equal.log",
        "Library/Record/Artwork/equal.log",
        "deduplicated",
    );
    assert_attachment(
        &attachment_results,
        "Inbox/New/Artwork/move.txt",
        "Library/Record/Artwork/move.txt",
        "moved",
    );
    assert_attachment(
        &attachment_results,
        "Inbox/New/Artwork/info.nfo",
        if keep_all {
            "Library/Record/Artwork/info (2).nfo"
        } else {
            "Library/Record/Artwork/info.nfo"
        },
        if keep_all {
            "renamed"
        } else {
            "replaced_target"
        },
    );
    if keep_all {
        assert_eq!(fs::read(target.join("Artwork/info.nfo"))?, b"old notes");
        assert_eq!(
            fs::read(target.join("Artwork/info (2).nfo"))?,
            b"more complete notes"
        );
        assert_eq!(fs::read(target.join("Artwork/tie (2).txt"))?, b"new");
    } else {
        assert_eq!(
            fs::read(target.join("Artwork/info.nfo"))?,
            b"more complete notes"
        );
        assert_attachment(
            &attachment_results,
            "Inbox/New/Artwork/tie.txt",
            "Library/Record/Artwork/tie.txt",
            "kept_target",
        );
        assert!(!target.join("Artwork/tie (2).txt").exists());
    }
    assert_eq!(fs::read(target.join("Artwork/tie.txt"))?, b"old");
    assert_eq!(fs::read(target.join("Artwork/equal.log"))?, b"same bytes");
    assert!(!target.join("Artwork/equal (2).log").exists());
    assert_eq!(fs::read(target.join("Artwork/move.txt"))?, b"source only");
    assert_eq!(
        fs::read(target.join("Artwork/foreign.bin"))?,
        b"unknown target"
    );
    assert_eq!(
        fs::read(source.join("Artwork/opaque.bin"))?,
        b"unknown source"
    );
    assert_eq!(fs::read_dir(source.join("Artwork"))?.count(), 1);
    assert_eq!(fs::read_dir(source)?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn cue_reference_outside_album_is_retained_and_cannot_redirect_a_merge() -> Result<()> {
    let fixture = Fixture::new().await?;
    let source = "Inbox/New/song.wav";
    let cue = "Inbox/New/Album.cue";
    let outside = fixture.root.join("Extras/song.wav");
    track(&fixture.root.join(source), "Record", 1, RELEASE)?;
    track(
        &fixture.root.join("Library/Record/song.wav"),
        "Record",
        2,
        RELEASE,
    )?;
    track(&outside, "Another release", 1, OTHER_RELEASE)?;
    let original_outside = (identity(&outside)?, fs::read(&outside)?);
    let cue_bytes =
        b"FILE \"../../Extras/song.wav\" WAVE\r\n  TRACK 01 AUDIO\r\n    INDEX 01 00:00:00\r\n";
    fs::write(fixture.root.join(cue), cue_bytes)?;

    let (job, rows) = fixture.submit(merge_request()).await?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((identity(&outside)?, fs::read(&outside)?), original_outside);
    assert_eq!(fs::read(fixture.root.join(cue))?, cue_bytes);
    assert!(!fixture.root.join("Library/Record/Album.cue").exists());
    let details = fixture.details_json(&job, source).await?;
    assert!(
        details["attachments"]
            .as_array()
            .is_some_and(|attachments| {
                attachments.iter().any(|attachment| {
                    attachment["source"] == cue
                        && attachment["action"] == "retained"
                        && attachment["message"]
                            .as_str()
                            .is_some_and(|message| !message.is_empty())
                })
            }),
        "{details:#}"
    );
    Ok(())
}

#[tokio::test]
async fn best_image_policy_uses_decodability_then_pixels_then_bytes_and_keeps_target_on_tie()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let source = fixture.root.join("Inbox/New");
    let target = fixture.root.join("Library/Record");
    track(&source.join("song.wav"), "Record", 1, RELEASE)?;
    track(&target.join("existing.wav"), "Record", 2, RELEASE)?;
    // Plain RGB PNGs. The larger encodings include a tEXt chunk.
    let one_pixel = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAACXRFWHRDb21tZW50AHjX9HQIAAAADElEQVR4nGPg5+cHAABeAC5T8sYiAAAAAElFTkSuQmCC")?;
    let four_pixels = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAADklEQVR4nGPQBQMGCAUADtICHc1ReyMAAAAASUVORK5CYII=")?;
    let padded = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAACXRFWHRDb21tZW50AHjX9HQIAAAADklEQVR4nGPwBAMGCAUAGAIDbRXq4sQAAAAASUVORK5CYII=")?;
    let equal_dimensions_and_size = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAADklEQVR4nGPwAgMGCAUAGFYDeWmbwJIAAAAASUVORK5CYII=")?;
    let invalid = vec![0; 128];
    assert!(one_pixel.len() > four_pixels.len());
    assert!(padded.len() > four_pixels.len());
    assert_eq!(equal_dimensions_and_size.len(), four_pixels.len());
    assert_ne!(equal_dimensions_and_size, four_pixels);

    let webp = |width, height, rgb| -> Result<Vec<u8>> {
        let mut bytes = Cursor::new(Vec::new());
        image::RgbImage::from_pixel(width, height, image::Rgb(rgb))
            .write_to(&mut bytes, image::ImageFormat::WebP)?;
        Ok(bytes.into_inner())
    };
    let small_webp = webp(1, 1, [255, 0, 0])?;
    let large_webp = webp(3, 2, [0, 0, 255])?;
    let images = [
        ("Decode.png", &invalid, &four_pixels, "kept_target"),
        ("Pixels.png", &four_pixels, &one_pixel, "replaced_target"),
        ("Bytes.png", &padded, &four_pixels, "replaced_target"),
        (
            "Tie.png",
            &four_pixels,
            &equal_dimensions_and_size,
            "kept_target",
        ),
        ("Cover.webp", &large_webp, &small_webp, "replaced_target"),
    ];
    for (filename, incoming, existing, _) in images {
        fs::write(source.join(filename), incoming)?;
        fs::write(target.join(filename), existing)?;
    }

    let (job, rows) = fixture.submit(merge_request()).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let details = fixture.details_json(&job, "Inbox/New/song.wav").await?;
    let results = details["attachments"]
        .as_array()
        .context("image decisions")?;
    for (filename, incoming, existing, action) in images {
        let original = format!("Inbox/New/{filename}");
        assert_attachment(
            results,
            &original,
            &format!("Library/Record/{filename}"),
            action,
        );
        let winner = if action == "kept_target" {
            existing
        } else {
            incoming
        };
        assert_eq!(&fs::read(target.join(filename))?, winner, "{filename}");
    }
    assert!(!source.exists());
    assert_eq!(fs::read_dir(target)?.count(), 7);
    Ok(())
}

#[tokio::test]
async fn managed_alias_follows_the_disambiguated_audio_during_archive_merge() -> Result<()> {
    let fixture = Fixture::new().await?;
    track(&fixture.root.join("Inbox/song.wav"), "Record", 1, RELEASE)?;
    let (_, grouped) = fixture.submit(json!({
        "kind":"group_albums",
        "directory":"Inbox",
        "group_albums":{"destination":"Grouped","release_mode":"link","additional_directory":"Extras"}
    })).await?;
    let original = row(&grouped, "Inbox/song.wav");
    let [alias] = original.links.as_slice() else {
        anyhow::bail!("expected a managed alias: {original:?}");
    };
    let alias = fixture.root.join(alias);
    let original_id = identity(&alias)?;
    let existing = fixture
        .root
        .join("Library/Album Artist/Record/1-01 - Song 1.wav");
    track(&existing, "Record", 2, RELEASE)?;
    let occupied_before = (identity(&existing)?, fs::read(&existing)?);

    let (job, rows) = fixture.submit(archive("Grouped")).await?;
    assert_eq!((job.updated, job.failed), (1, 0), "{rows:?}");
    let merged = row(&rows, &original.actual_path);
    assert_reason(merged, "album_collision_kept");
    assert_eq!(
        merged.actual_path,
        "Library/Album Artist/Record/1-01 - Song 1 (2).wav"
    );
    assert!(fs::read_link(&alias)?.is_relative());
    assert_eq!(
        alias.canonicalize()?,
        fixture.root.join(&merged.actual_path)
    );
    assert_eq!(identity(&alias)?, original_id);
    assert_eq!(
        (identity(&existing)?, fs::read(&existing)?),
        occupied_before
    );
    Ok(())
}
