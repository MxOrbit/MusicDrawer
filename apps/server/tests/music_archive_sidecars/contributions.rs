use std::{
    fs::FileTimes,
    time::{Duration, UNIX_EPOCH},
};

use super::*;

fn track(library: &Library, path: &str, number: u32, modified: u64) -> Result<media::Original> {
    let title = format!("Track {number}");
    let original = Song {
        release: Some(media::FIRST),
        track: Some(number),
        disc: Some(1),
        ..Song::album("Edition", &title)
    }
    .write(library, path)?;
    fs::File::open(library.root.join(path))?
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(modified)))?;
    Ok(original)
}

fn request(mode: &str) -> Value {
    let mut request = archive();
    request["archive_music"]["albums"]["output"] = json!(mode);
    request["archive_music"]["albums"]["unit_selection"] = json!({"strategy": "best"});
    request
}

#[tokio::test]
async fn zero_winner_album_contributes_its_cover_to_move_copy_and_link() -> Result<()> {
    for mode in ["move", "copy", "link"] {
        let library = library()?;
        let root = &library.root;
        let mut chosen = Vec::new();
        for number in 1..=10 {
            let a = format!("Inbox/A/A{number}.wav");
            let a_rank = if number > 4 { 30 } else { 10 };
            let a_original = track(&library, &a, number, a_rank)?;
            if number > 4 {
                chosen.push((a, a_original, number));
            }
            if number <= 8 {
                let b = format!("Inbox/B/B{number}.wav");
                let original = track(&library, &b, number, 20)?;
                if number <= 4 {
                    chosen.push((b, original, number));
                }
            }
        }
        let peer_one = track(&library, "Inbox/C/first.wav", 1, 1)?;
        let peer_nine = track(&library, "Inbox/C/ninth.wav", 9, 1)?;
        let cover = root.join("Inbox/C/cover.png");
        image::RgbImage::from_pixel(4, 4, image::Rgb([0, 128, 0])).save(&cover)?;
        let cover_inode = fs::metadata(&cover)?.ino();
        let cue = b"FILE first.wav WAVE\nFILE ninth.wav WAVE\n";
        fs::write(root.join("Inbox/C/album.cue"), cue)?;
        fs::write(root.join("Inbox/C/ninth.png"), b"track-specific")?;
        fs::write(root.join("Inbox/C/extra.bin"), b"unrelated")?;

        let app = library.start().await?;
        let job = run(&app, request(mode)).await?;
        assert_eq!(job.skipped, 10, "{mode}: {job:?}");
        let album = root.join("Albums/Edition");
        let published = album.join("cover.png");
        assert_eq!(fs::read(&published)?, fs::read(&cover)?, "{mode}");
        assert_eq!(fs::metadata(&cover)?.ino(), cover_inode, "{mode}");
        assert_eq!(
            fs::symlink_metadata(&published)?.is_symlink(),
            mode == "link"
        );
        for (original, bytes, number) in chosen {
            if mode == "move" {
                let target = format!("Albums/Edition/Track {number}.wav");
                bytes.check(&library, &target)?;
            } else {
                bytes.check(&library, &original)?;
            }
        }
        peer_one.check(&library, "Inbox/C/first.wav")?;
        peer_nine.check(&library, "Inbox/C/ninth.wav")?;
        assert_eq!(fs::read(root.join("Inbox/C/album.cue"))?, cue);
        for name in ["album.cue", "ninth.png", "extra.bin"] {
            assert!(!album.join(name).exists(), "{mode}: {name}");
        }
        let rows = app
            .items(&job, &[("include_unchanged", "true"), ("limit", "200")])
            .await?;
        for winner in ["Inbox/B/B1.wav", "Inbox/A/A9.wav"] {
            let row = rows
                .iter()
                .find(|row| row.result.path == winner)
                .with_context(|| format!("missing winner {winner}"))?;
            let details: JobFileDetails = app
                .get(&format!("/api/jobs/{}/items/{}/details", job.id, row.id))
                .await?;
            assert!(
                details.attachments.iter().any(|attachment| {
                    attachment.source == "Inbox/C/cover.png"
                        && attachment.target == "Albums/Edition/cover.png"
                }),
                "{mode}: missing cover provenance for {winner}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn unselected_album_member_prevents_an_attachment_contribution() -> Result<()> {
    let library = library()?;
    track(&library, "Inbox/A/winner.wav", 1, 20)?;
    track(&library, "Inbox/C/loser.wav", 1, 10)?;
    let unselected = track(&library, "Inbox/C/unselected.wav", 2, 10)?;
    let cover = library.root.join("Inbox/C/cover.png");
    image::RgbImage::from_pixel(2, 2, image::Rgb([0, 128, 0])).save(&cover)?;
    let app = library.start().await?;
    run(&app, json!({"kind": "scan", "directory": "Inbox"})).await?;
    let ids = [
        app.file("Inbox/A/winner.wav").await?.id,
        app.file("Inbox/C/loser.wav").await?.id,
    ];
    let mut selected = request("move");
    selected["selection"] = json!({"mode": "files", "ids": ids});
    run(&app, selected).await?;
    assert!(library.root.join("Albums/Edition/Track 1.wav").is_file());
    assert!(!library.root.join("Albums/Edition/cover.png").exists());
    assert!(cover.is_file());
    unselected.check(&library, "Inbox/C/unselected.wav")?;
    Ok(())
}

#[tokio::test]
async fn completed_album_contribution_allows_unrelated_library_deletion() -> Result<()> {
    let library = library()?;
    track(&library, "Inbox/A/winner.wav", 1, 20)?;
    track(&library, "Inbox/C/loser.wav", 1, 10)?;
    let cover = library.root.join("Inbox/C/cover.png");
    image::RgbImage::from_pixel(2, 2, image::Rgb([0, 128, 0])).save(&cover)?;

    let app = library.start().await?;
    run(&app, request("move")).await?;
    let published = library.root.join("Albums/Edition/cover.png");
    assert_eq!(fs::read(&published)?, fs::read(&cover)?);

    let unrelated = library.wav("Other/Unrelated.wav", Some("Unrelated"))?;
    app.scan("Other").await?;
    let id = app.file("Other/Unrelated.wav").await?.id;
    let scope = json!({"kind": "tracks", "ids": [id]});
    let preview: Value = app
        .post(
            "/api/library/deletions/preview",
            scope.clone(),
            StatusCode::OK,
        )
        .await?;
    let deletion: Job = app
        .post(
            "/api/library/deletions",
            json!({
                "scope": scope,
                "confirmation_id": preview["confirmation_id"],
                "fingerprint": preview["fingerprint"],
            }),
            StatusCode::ACCEPTED,
        )
        .await?;
    app.finished(&deletion, JobStatus::Completed).await?;
    assert!(!unrelated.exists());
    assert_eq!(fs::read(&published)?, fs::read(&cover)?);
    assert!(library.root.join("Albums/Edition/Track 1.wav").is_file());
    Ok(())
}
