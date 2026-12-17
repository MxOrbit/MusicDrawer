#[allow(dead_code)]
#[path = "console_refactor/fixture.rs"]
mod fixture;

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

use anyhow::{Context, Result, bail};
use axum::http::StatusCode;
use fixture::{Console, Library, until, write_wav};
use lofty::{
    config::WriteOptions,
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};
use musicdrawer::domain::jobs::RunResult;
use musicdrawer::{
    domain::{
        inventory::FileRecord,
        jobs::{Job, JobKind, JobPhase, JobStatus, RunState, StageState},
    },
    infrastructure::{
        filesystem::{identity, links},
        storage::{ManagedLink, Store},
    },
};
use serde_json::{Value, json};

async fn preview(app: &Console, scope: &Value) -> Result<Value> {
    app.post(
        "/api/library/deletions/preview",
        scope.clone(),
        StatusCode::OK,
    )
    .await
}

fn confirmation(scope: &Value, preview: &Value) -> Value {
    json!({
        "scope": scope,
        "confirmation_id": preview["confirmation_id"],
        "fingerprint": preview["fingerprint"],
    })
}

async fn confirm(app: &Console, body: &Value) -> Result<Job> {
    app.post("/api/library/deletions", body.clone(), StatusCode::ACCEPTED)
        .await
}

#[tokio::test]
async fn a_large_library_delete_confirmation_reaches_scope_validation() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let ids: Vec<_> = (1..=100_000)
        .map(|number| uuid::Uuid::from_u128(number).to_string())
        .collect();
    let scope = json!({"kind": "tracks", "ids": ids});
    let response: Value = app
        .post(
            "/api/library/deletions",
            json!({
                "scope": scope,
                "confirmation_id": "00000000-0000-0000-0000-000000000001",
                "fingerprint": "0".repeat(64)
            }),
            StatusCode::CONFLICT,
        )
        .await?;
    assert_eq!(response["code"], "library_delete_changed");
    let queue: Vec<Value> = app.get("/api/queue").await?;
    assert!(queue.is_empty());
    Ok(())
}

#[tokio::test]
async fn library_delete_can_confirm_a_preview_at_the_selection_body_limit() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let target = library.wav("Music/Target.wav", Some("Target"))?;
    let retained = library.wav("Music/Retained.wav", Some("Retained"))?;
    let retained_bytes = fs::read(&retained)?;
    app.scan("Music").await?;

    let id = app.file("Music/Target.wav").await?.id;
    let scope = json!({"kind": "tracks", "ids": vec![id; 215_091]});
    let preview_bytes = serde_json::to_vec(&scope)?.len();
    assert!((8 * 1024 * 1024 - 128..=8 * 1024 * 1024).contains(&preview_bytes));
    let reviewed = preview(&app, &scope).await?;
    assert_eq!(
        paths(&reviewed["items"]),
        BTreeSet::from(["Music/Target.wav"])
    );
    let body = confirmation(&scope, &reviewed);
    assert!(serde_json::to_vec(&body)?.len() > 8 * 1024 * 1024);
    let job = confirm(&app, &body).await?;
    app.finished(&job, JobStatus::Completed).await?;
    assert!(!target.exists());
    assert_eq!(fs::read(retained)?, retained_bytes);
    Ok(())
}

fn paths(list: &Value) -> BTreeSet<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| item["path"].as_str().unwrap())
        .collect()
}

fn write_disc(path: &Path, title: &str, disc: u32) -> Result<()> {
    write_wav(path, None, None)?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.into());
    tag.set_album("Invisible Album".into());
    tag.set_artist("Test Artist".into());
    tag.insert_text(ItemKey::AlbumArtist, "Test Artist".into());
    tag.insert_text(
        ItemKey::MusicBrainzReleaseId,
        "efad995a-70e6-4a4f-8128-01731137e367".into(),
    );
    tag.set_disk(disc);
    tag.set_track(1);
    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

fn write_other_audio(path: &Path) -> Result<()> {
    // A short silent FLAC with a STREAMINFO block and one audio frame.
    const FLAC: &[u8] = b"fLaC\x00\x00\x00\x22\x00\x50\x00\x50\x00\x00\x00\x00\x00\xb5\x01\xf4\x00\xf0\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x84\x00\x00\x0e\x06\x00\x00\x00ffmpeg\x00\x00\x00\x00\xff\xf8\x64\x08\x00\x4f\x09\x00\x00\x00\x7c\xa7";
    fs::write(path, FLAC)?;
    let mut tag = Tag::new(TagType::VorbisComments);
    tag.set_title("Other track".into());
    tag.set_album("Another Album".into());
    tag.set_artist("Other artist".into());
    tag.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

async fn create_link(
    root: &Path,
    store: &Store,
    root_id: &str,
    path: &str,
    target: &str,
) -> Result<()> {
    let links::Preparation::Ready(mut intent) =
        links::prepare_create(root, path, "Links", target, &identity(root, target)?)?
    else {
        bail!("expected a new managed link");
    };
    let receipt = loop {
        match links::advance(root, &intent)? {
            links::Step::Checkpoint(next) => intent = next,
            links::Step::Done(receipt) => break receipt,
            step => bail!("creating fixture link: {step:?}"),
        }
    };
    assert!(
        store
            .save_managed_link(
                root_id,
                &ManagedLink {
                    link_path: path.into(),
                    target_path: target.into(),
                    receipt: serde_json::to_string(&receipt)?,
                },
                None
            )
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn album_confirm_removes_the_selected_physical_copy_and_updates_search() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let first = "A/CD1/one.wav";
    let second = "A/CD2/two.wav";
    let other_copy = "B/one.wav";
    write_disc(&root.join(first), "Unique Title", 1)?;
    write_disc(&root.join(second), "Track Two", 2)?;
    write_disc(&root.join(other_copy), "Unique Title", 1)?;
    fs::create_dir(root.join("Links"))?;
    fs::write(root.join("A/CD1/one.zh.lrc"), "[00:01.00]Synthetic lyric\n")?;
    fs::write(
        root.join("A/CD2/two.en.vtt"),
        "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nSynthetic subtitle\n",
    )?;
    fs::write(root.join("A/cover.jpg"), b"cover bytes")?;
    fs::create_dir(root.join("A/Artwork"))?;
    fs::write(root.join("A/Artwork/Manual.pdf"), b"manual bytes")?;
    fs::write(root.join("A/rip.log"), b"rip log")?;
    fs::write(
        root.join("Album.cue"),
        "FILE \"A/CD1/one.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
    )?;
    fs::write(root.join("B/keep.txt"), b"independent copy")?;
    let scan = app.scan("").await?;
    let store = Store::connect(&library.database).await?;
    let root_id = store.root_key(&scan.id).await?.context("music root key")?;
    create_link(root, &store, &root_id, "Links/owned.wav", first).await?;
    create_link(
        root,
        &store,
        &root_id,
        "Links/owned.lrc",
        "A/CD1/one.zh.lrc",
    )
    .await?;
    create_link(root, &store, &root_id, "Links/retargeted.wav", second).await?;
    fs::remove_file(root.join("Links/retargeted.wav"))?;
    symlink("../B/one.wav", root.join("Links/retargeted.wav"))?;
    symlink("../A/CD2/two.wav", root.join("Links/user.wav"))?;

    assert_eq!(app.files(&[("q", "Invisible Album")]).await?.len(), 3);
    let anchor = app.file(first).await?;
    let album: Value = app
        .get(&format!("/api/library/albums/{}", anchor.id))
        .await?;
    let tracks: Vec<FileRecord> = serde_json::from_value(album["tracks"].clone())?;
    assert_eq!(
        tracks
            .iter()
            .map(|track| track.path.as_str())
            .collect::<Vec<_>>(),
        [first, second]
    );
    let scope = json!({"kind":"album", "track_id":anchor.id});
    let review = preview(&app, &scope).await?;
    assert_eq!(
        paths(&review["items"]),
        BTreeSet::from([
            "A",
            "A/Artwork",
            "A/Artwork/Manual.pdf",
            "A/CD1",
            "A/CD1/one.zh.lrc",
            first,
            "A/CD2",
            "A/CD2/two.en.vtt",
            second,
            "A/cover.jpg",
            "A/rip.log",
            "Album.cue",
            "Links/owned.wav",
            "Links/owned.lrc",
        ])
    );
    assert_eq!(
        paths(&review["retained"]),
        BTreeSet::from(["Links/retargeted.wav"])
    );
    let request = confirmation(&scope, &review);
    let (left, right) = tokio::try_join!(confirm(&app, &request), confirm(&app, &request))?;
    assert_eq!(left.id, right.id);
    assert_eq!(left.kind, JobKind::LibraryDelete);
    let terminal = until("library deletion to settle", || async {
        let snapshot = app.job(&left.id).await?;
        Ok(snapshot.run_status.state.is_terminal().then_some(snapshot))
    })
    .await?;
    assert_eq!(confirm(&app, &request).await?.id, left.id);

    let items: Value = app
        .get(&format!("/api/library/deletions/{}/items", left.id))
        .await?;
    assert_eq!(
        terminal.run_status.result,
        Some(RunResult::Succeeded),
        "{items:#}"
    );
    assert_eq!(paths(&items["items"]), paths(&review["items"]));
    assert!(
        items["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["result"]["outcome"] == "cleaned")
    );
    for path in paths(&review["items"]) {
        assert!(
            fs::symlink_metadata(root.join(path)).is_err(),
            "still present: {path}"
        );
    }
    assert_eq!(
        fs::read_link(root.join("Links/user.wav"))?,
        Path::new("../A/CD2/two.wav")
    );
    assert_eq!(
        fs::read_link(root.join("Links/retargeted.wav"))?,
        Path::new("../B/one.wav")
    );
    assert!(
        store
            .managed_link(&root_id, "Links/retargeted.wav")
            .await?
            .is_none()
    );
    assert!(root.join("B/keep.txt").exists());
    let found = app.files(&[("q", "Invisible Album")]).await?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, other_copy);
    Ok(())
}

#[tokio::test]
async fn mixed_album_and_track_preview_keep_shared_files_and_require_reconfirmation() -> Result<()>
{
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let selected = "Mixed/Song.wav";
    let other = "Mixed/Song.flac";
    write_wav(
        &root.join(selected),
        Some("Match Only This"),
        Some("One Album"),
    )?;
    write_other_audio(&root.join(other))?;
    fs::write(root.join("Mixed/Song.lrc"), "[00:01.00]Shared\n")?;
    fs::write(root.join("Mixed/cover.jpg"), b"shared artwork")?;
    let shared = "Sheets/mixed.cue";
    fs::create_dir(root.join("Sheets"))?;
    fs::write(
        root.join(shared),
        "FILE \"../Mixed/Song.wav\" WAVE\nFILE \"../Mixed/Song.flac\" WAVE\n",
    )?;
    app.scan("").await?;
    let id = app.file(selected).await?.id;
    let tracks = json!({"kind":"tracks","ids":[id]});
    let original = preview(&app, &tracks).await?;
    assert_eq!(paths(&original["items"]), BTreeSet::from([selected]));
    assert_eq!(
        paths(&original["retained"]),
        BTreeSet::from(["Mixed/Song.lrc"])
    );

    fs::rename(root.join(other), root.join("Mixed/Other.flac"))?;
    let refusal: Value = app
        .post(
            "/api/library/deletions",
            confirmation(&tracks, &original),
            StatusCode::CONFLICT,
        )
        .await?;
    assert_eq!(refusal["code"], "library_delete_changed");
    assert!(root.join(selected).exists());
    fs::rename(root.join("Mixed/Other.flac"), root.join(other))?;
    let album = json!({"kind":"album", "track_id":id});
    let reviewed = preview(&app, &album).await?;
    assert_eq!(paths(&reviewed["items"]), BTreeSet::from([selected]));
    assert_eq!(
        paths(&reviewed["retained"]),
        BTreeSet::from(["Mixed", "Mixed/Song.lrc", shared])
    );
    let job = confirm(&app, &confirmation(&album, &reviewed)).await?;
    app.finished(&job, JobStatus::Completed).await?;
    assert!(!root.join(selected).exists());
    for path in [other, "Mixed/Song.lrc", "Mixed/cover.jpg", shared] {
        assert!(root.join(path).exists(), "lost shared path {path}");
    }
    assert!(app.files(&[("q", "Match Only This")]).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn album_deletion_checks_sibling_cues_against_every_file_reference() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let selected = "Control/Album/one.wav";
    let remaining = "Control/other.wav";
    write_disc(&root.join(selected), "Selected", 1)?;
    library.wav(remaining, Some("Remaining"))?;
    fs::create_dir(root.join("Control/Sheets"))?;
    for (folder, prefix) in [("Control", ""), ("Control/Sheets", "../")] {
        let own = format!(
            "FILE \"{prefix}Album/one.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n"
        );
        let shared = format!(
            "{own}FILE \"{prefix}other.wav\" WAVE\n  TRACK 02 AUDIO\n    INDEX 01 00:00:00\n"
        );
        fs::write(root.join(folder).join("own.cue"), own)?;
        fs::write(root.join(folder).join("shared.cue"), shared)?;
    }
    let own = "Control/Sheets/own.cue";
    let unknown = "Control/Sheets/unknown.cue";
    let unrelated = "Control/Sheets/other.cue";
    let staged = "Control/.musicdrawer-cue-test.tmp";
    fs::write(
        root.join(unknown),
        "FILE \"../Album/one.wav\" WAVE\nFILE \"../../../outside.wav\" WAVE\n",
    )?;
    fs::write(root.join(unrelated), "FILE \"../other.wav\" WAVE\n")?;
    fs::create_dir(root.join(staged))?;
    fs::copy(root.join(own), root.join(staged).join("pending.cue"))?;
    symlink("own.cue", root.join("Control/Sheets/link.cue"))?;
    symlink("Sheets", root.join("Control/Alias"))?;
    app.scan("Control").await?;
    let id = app.file(selected).await?.id;
    let track = preview(&app, &json!({"kind":"tracks", "ids":[id]})).await?;
    assert_eq!(paths(&track["items"]), BTreeSet::from([selected]));
    let scope = json!({"kind":"album", "track_id":id});
    let review = preview(&app, &scope).await?;
    assert_eq!(
        paths(&review["items"]),
        BTreeSet::from(["Control/Album", selected, "Control/own.cue", own])
    );
    assert_eq!(
        paths(&review["retained"]),
        BTreeSet::from(["Control/shared.cue", "Control/Sheets/shared.cue"])
    );
    let job = confirm(&app, &confirmation(&scope, &review)).await?;
    app.finished(&job, JobStatus::Completed).await?;
    let items: Value = app
        .get(&format!("/api/library/deletions/{}/items", job.id))
        .await?;
    assert_eq!(paths(&items["items"]), paths(&review["items"]));
    for path in paths(&review["items"]) {
        assert!(!root.join(path).exists(), "still present: {path}");
    }
    for path in paths(&review["retained"])
        .into_iter()
        .chain([unknown, unrelated])
    {
        assert!(root.join(path).is_file(), "lost {path}");
    }
    assert!(root.join(staged).join("pending.cue").is_file());
    assert!(root.join("Control/Sheets/link.cue").is_symlink());
    assert_eq!(app.file(remaining).await?.path, remaining);
    Ok(())
}

#[tokio::test]
async fn album_deletion_finds_deep_and_ancestor_cues_by_reference() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let selected = "Deep/Album/one.wav";
    let deep = "Deep/Sheets/Disc/only.cue";
    let ancestor = "outside-container.cue";
    let distant = "Elsewhere/Notes/Extras/track.CUE";
    let shared = "Deep/Sheets/Disc/shared.cue";
    write_disc(&root.join(selected), "Selected", 1)?;
    library.wav("Deep/other.wav", Some("Remaining"))?;
    app.scan("Deep").await?;
    fs::create_dir_all(root.join("Deep/Sheets/Disc"))?;
    fs::create_dir_all(root.join("Elsewhere/Notes/Extras"))?;
    let own = "FILE \"../../Album/one.wav\" WAVE\n";
    fs::write(root.join(deep), own)?;
    fs::write(root.join(ancestor), "FILE \"Deep/Album/one.wav\" WAVE\n")?;
    fs::write(
        root.join(distant),
        "FILE \"../../../Deep/Album/one.wav\" WAVE\n",
    )?;
    fs::write(
        root.join(shared),
        format!("{own}FILE \"../../other.wav\" WAVE\n"),
    )?;
    symlink("../..", root.join("Deep/Sheets/Disc/loop"))?;
    let scope = json!({"kind":"album", "track_id":app.file(selected).await?.id});
    let review = preview(&app, &scope).await?;
    assert_eq!(
        paths(&review["items"]),
        BTreeSet::from(["Deep/Album", selected, deep, ancestor, distant])
    );
    assert_eq!(paths(&review["retained"]), BTreeSet::from([shared]));
    fs::write(root.join(deep), fs::read(root.join(shared))?)?;
    let refusal: Value = app
        .post(
            "/api/library/deletions",
            confirmation(&scope, &review),
            StatusCode::CONFLICT,
        )
        .await?;
    assert_eq!(refusal["code"], "library_delete_changed");
    assert!(root.join(selected).is_file());
    fs::write(root.join(deep), own)?;
    let refreshed = preview(&app, &scope).await?;
    assert_eq!(paths(&refreshed["items"]), paths(&review["items"]));
    let job = confirm(&app, &confirmation(&scope, &refreshed)).await?;
    app.finished(&job, JobStatus::Completed).await?;
    for path in paths(&refreshed["items"]) {
        assert!(!root.join(path).exists(), "still present: {path}");
    }
    assert!(root.join(shared).is_file());
    assert!(root.join("Deep/Sheets/Disc/loop").is_symlink());
    assert!(root.join("Deep/other.wav").is_file());
    Ok(())
}

#[tokio::test]
async fn album_deletion_skips_unreadable_folders_but_rechecks_confirmed_cues() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let selected = "Blocked/Album/one.wav";
    let sheet = "Blocked/Sheets/own.cue";
    let sheets = root.join("Blocked/Sheets");
    let unrelated = root.join("Blocked/Unrelated");
    write_disc(&root.join(selected), "Selected", 1)?;
    fs::create_dir(&sheets)?;
    fs::create_dir(&unrelated)?;
    fs::write(root.join(sheet), "FILE \"../Album/one.wav\" WAVE\n")?;
    app.scan("Blocked").await?;
    let scope = json!({"kind":"album", "track_id":app.file(selected).await?.id});
    let original = preview(&app, &scope).await?;
    assert!(paths(&original["items"]).contains(sheet));
    let request = confirmation(&scope, &original);
    let permissions = fs::metadata(&sheets)?.permissions();
    fs::set_permissions(&sheets, fs::Permissions::from_mode(0o000))?;
    if fs::read_dir(&sheets).is_ok() {
        fs::set_permissions(&sheets, permissions)?;
        return Ok(());
    }
    let refusal = app
        .post::<Value>(
            "/api/library/deletions",
            request.clone(),
            StatusCode::CONFLICT,
        )
        .await;
    fs::set_permissions(&sheets, permissions)?;
    assert_eq!(refusal?["code"], "library_delete_changed");
    assert!(root.join(selected).is_file());
    assert!(root.join(sheet).is_file());

    let permissions = fs::metadata(&unrelated)?.permissions();
    fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o000))?;
    let result = async {
        let reviewed = preview(&app, &scope).await?;
        assert_eq!(reviewed["fingerprint"], original["fingerprint"]);
        let job = confirm(&app, &request).await?;
        app.finished(&job, JobStatus::Completed).await
    }
    .await;
    fs::set_permissions(&unrelated, permissions)?;
    result?;
    assert!(unrelated.is_dir());
    assert!(!root.join(sheet).exists());
    assert!(!root.join(selected).exists());
    Ok(())
}

#[tokio::test]
async fn album_confirmation_rejects_a_replaced_sibling_cue() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let selected = "Foreign/Album/one.wav";
    let sheet = "Foreign/Sheets/external.CUE";
    write_disc(&root.join(selected), "Selected", 1)?;
    fs::create_dir(root.join("Foreign/Sheets"))?;
    fs::write(root.join(sheet), "FILE \"../Album/one.wav\" WAVE\n")?;
    app.scan("Foreign").await?;
    let scope = json!({"kind":"album", "track_id":app.file(selected).await?.id});
    let review = preview(&app, &scope).await?;
    let replacement = root.join("Foreign/Sheets/replacement");
    fs::copy(root.join(sheet), &replacement)?;
    fs::rename(replacement, root.join(sheet))?;
    let refusal: Value = app
        .post(
            "/api/library/deletions",
            confirmation(&scope, &review),
            StatusCode::CONFLICT,
        )
        .await?;
    assert_eq!(refusal["code"], "library_delete_changed");
    assert!(root.join(selected).is_file());
    assert!(root.join(sheet).is_file());
    let refreshed = preview(&app, &scope).await?;
    assert_eq!(
        paths(&refreshed["items"]),
        BTreeSet::from(["Foreign/Album", selected, sheet])
    );
    let job = confirm(&app, &confirmation(&scope, &refreshed)).await?;
    app.finished(&job, JobStatus::Completed).await?;
    assert!(!root.join(sheet).exists());
    assert!(root.join("Foreign/Sheets").is_dir());
    Ok(())
}

#[tokio::test]
async fn track_deletion_waits_to_delete_lyrics_until_its_audio_is_removed() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let track = "Music/Track.wav";
    let lyric = "Music/Track.lrc";
    let audio = library.wav(track, Some("Track"))?;
    let lyric_file = library.root.join(lyric);
    fs::write(&lyric_file, "[00:01.00]Owned lyric\n")?;
    app.scan("Music").await?;
    let scope = json!({"kind": "tracks", "ids": [app.file(track).await?.id]});
    let reviewed = preview(&app, &scope).await?;
    assert_eq!(paths(&reviewed["items"]), BTreeSet::from([track, lyric]));

    let guard = fs::File::open(&audio)?;
    rustix::fs::flock(&guard, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    let job = confirm(&app, &confirmation(&scope, &reviewed)).await?;
    let db = sqlx::SqlitePool::connect(&library.database).await?;
    until(
        "the deletion to release its claim while the audio is locked",
        || async {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM task_work WHERE step_id = $1 AND state = 'waiting')",
            )
            .bind(&job.id)
            .fetch_one(&db)
            .await?;
            Ok(waiting.then_some(()))
        },
    )
    .await?;
    let waiting = app.job(&job.id).await?;
    assert_eq!(waiting.run_status.state, RunState::Waiting);
    let phase = waiting
        .stages
        .iter()
        .find(|stage| stage.phase == JobPhase::Executing)
        .context("the waiting deletion has an execution stage")?;
    assert_eq!(phase.state, StageState::Waiting);
    assert_eq!((phase.completed, phase.total), (Some(0), Some(2)));
    let queue: Vec<Value> = app.get("/api/queue").await?;
    let node = queue
        .iter()
        .find(|node| node["id"] == job.id)
        .context("the waiting deletion is still queued")?;
    assert!(node["stages"].as_array().is_some_and(|stages| {
        stages
            .iter()
            .any(|stage| stage["phase"] == "executing" && stage["state"] == "waiting")
    }));
    let route = format!("/api/library/deletions/{}/items", job.id);
    let parked: Value = app.get(&route).await?;
    assert!(
        parked["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["result"].is_null()),
        "{parked:#}"
    );
    assert!(audio.exists() && lyric_file.exists());

    rustix::fs::flock(&guard, rustix::fs::FlockOperation::Unlock)?;
    app.finished(&job, JobStatus::Completed).await?;
    assert!(!audio.exists() && !lyric_file.exists());
    let results: Value = app.get(&route).await?;
    assert!(
        results["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["result"]["outcome"] == "cleaned"),
        "{results:#}"
    );
    Ok(())
}

#[tokio::test]
async fn album_queue_rechecks_new_contents_before_deleting_a_confirmed_directory() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let first = "Album/CD1/one.wav";
    let second = "Album/CD2/two.wav";
    let added = "Album/CD2/Added after confirmation.txt";
    let sheet = "Sheets/album.cue";
    write_disc(&root.join(first), "Disc One", 1)?;
    write_disc(&root.join(second), "Disc Two", 2)?;
    fs::write(root.join("Album/Booklet.pdf"), b"existing manual")?;
    fs::create_dir(root.join("Sheets"))?;
    fs::write(
        root.join(sheet),
        "FILE \"../Album/CD1/one.wav\" WAVE\nFILE \"../Album/CD2/two.wav\" WAVE\n",
    )?;
    app.scan("").await?;
    let anchor = app.file(first).await?;
    let scope = json!({"kind": "album", "track_id": anchor.id});
    let reviewed = preview(&app, &scope).await?;
    assert!(paths(&reviewed["items"]).contains(sheet));
    let guard = fs::File::open(root.join(first))?;
    rustix::fs::flock(&guard, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    let job = confirm(&app, &confirmation(&scope, &reviewed)).await?;
    until("deletion to wait for the first track", || async {
        let nodes: Vec<Value> = app.get("/api/queue").await?;
        Ok(nodes
            .iter()
            .any(|node| {
                node["id"] == job.id && node["file_waiting"].as_u64().unwrap_or_default() > 0
            })
            .then_some(()))
    })
    .await?;
    fs::write(root.join(added), b"the user added this file")?;
    rustix::fs::flock(&guard, rustix::fs::FlockOperation::Unlock)?;
    let finished = app.finished(&job, JobStatus::Failed).await?;
    assert!(finished.run_status.reminders.related_incomplete > 0);
    let items: Value = app
        .get(&format!("/api/library/deletions/{}/items", job.id))
        .await?;
    assert!(
        items["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["result"]["reason"] == "new_contents"),
        "{items:#}"
    );
    assert!(!paths(&items["items"]).contains(added));
    let sheet_result = items["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["path"] == sheet)
        .context("external CUE result")?;
    assert_eq!(sheet_result["result"]["reason"], "dependency_blocked");
    for path in [first, second, "Album/Booklet.pdf", added, sheet] {
        assert!(root.join(path).is_file(), "the changed scope lost {path}");
    }
    assert_eq!(app.files(&[("q", "Invisible Album")]).await?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn album_deletion_keeps_shared_nested_cue_and_removes_its_own_attachments() -> Result<()> {
    let library = Library::new()?;
    let app = library.start().await?;
    let root = &library.root;
    let selected = "A/one.wav";
    let remaining = "B/other.wav";
    let shared = "A/Artwork/shared.cue";
    write_disc(&root.join(selected), "First Copy", 1)?;
    write_disc(&root.join(remaining), "Second Copy", 1)?;
    fs::create_dir(root.join("A/Artwork"))?;
    fs::write(
        root.join(shared),
        "FILE \"../one.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\nFILE \"../../B/other.wav\" WAVE\n  TRACK 02 AUDIO\n    INDEX 01 00:00:00\n",
    )?;
    fs::write(root.join("A/cover.jpg"), b"owned cover")?;
    app.scan("").await?;
    let anchor = app.file(selected).await?;
    let scope = json!({"kind": "album", "track_id": anchor.id});
    let reviewed = preview(&app, &scope).await?;
    assert_eq!(
        paths(&reviewed["retained"]),
        BTreeSet::from(["A", "A/Artwork", shared])
    );
    assert_eq!(
        paths(&reviewed["items"]),
        BTreeSet::from([selected, "A/cover.jpg"])
    );
    let job = confirm(&app, &confirmation(&scope, &reviewed)).await?;
    app.finished(&job, JobStatus::Completed).await?;
    assert!(!root.join(selected).exists());
    assert!(!root.join("A/cover.jpg").exists());
    assert!(root.join(shared).is_file());
    assert_eq!(app.file(remaining).await?.path, remaining);
    Ok(())
}
