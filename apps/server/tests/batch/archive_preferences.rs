use std::fs::File;

use axum::http::header::CACHE_CONTROL;
use rustix::fs::{FlockOperation, flock};

use super::*;

const ALBUM: &str = "Albums/{album}";
const TRACK: &str = "Tracks/{artist}";
const NAME: &str = "Filed {title}";

async fn assert_preferences(app: &Router, [album, track, name]: [Option<&str>; 3]) -> Result<()> {
    let response = app
        .clone()
        .oneshot(Request::get("/api/archive/preferences").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes)?,
        json!({
            "album_directory_template": album,
            "track_directory_template": track,
            "track_filename_template": name,
        })
    );
    Ok(())
}

#[tokio::test]
async fn archive_preferences_follow_accepted_job_submissions() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?.join("music");
    for directory in ["Inbox", "Library"] {
        fs::create_dir_all(root.join(directory))?;
    }
    let song = root.join("song.wav");
    write_wav(&song, Some("Song"))?;

    let url = format!("sqlite://{}", temp.path().join("jobs.db").display());
    let app = router(
        Application::start(root.clone(), Store::connect(&url).await?, Providers::new()?),
        root.join("web"),
    );
    assert_preferences(&app, [None; 3]).await?;
    submit_job(
        &app,
        json!({"kind":"archive_albums", "directory":"Inbox", "remember_directory_template":true,
            "archive_albums":{"destination":"Library", "directory_template":ALBUM}}),
    )
    .await?;
    assert_preferences(&app, [Some(ALBUM), None, None]).await?;

    submit_job(&app, json!({"kind":"scan"})).await?;
    assert_preferences(&app, [Some(ALBUM), None, None]).await?;
    let ids = library_ids(&app, json!({"q":"song.wav"})).await?;
    assert_eq!(ids.len(), 1);
    let selection = json!({"mode":"files", "ids":ids});
    let remembered = [Some(ALBUM), Some(TRACK), Some(NAME)];

    let locked = File::open(&song)?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let (status, body) = request(&app, "POST", "/api/jobs", json!({
        "kind":"archive_tracks", "selection":selection,
        "remember_directory_template":true, "remember_filename_template":true,
        "archive":{"destination":"Library", "directory_template":TRACK, "filename_template":NAME}
    })).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let job: Job = serde_json::from_value(body)?;
    assert_preferences(&app, remembered).await?;
    assert!(song.is_file());
    flock(&locked, FlockOperation::Unlock)?;
    assert_eq!(finish(&app, &job.id).await?.updated, 1);

    let cases = [
        (
            StatusCode::BAD_REQUEST,
            "invalid_template",
            json!({"kind":"archive_albums", "remember_directory_template":false,
            "archive_albums":{"destination":"Library", "directory_template":"{title}"}}),
        ),
        (
            StatusCode::BAD_REQUEST,
            "invalid_template",
            json!({"kind":"archive_tracks", "remember_directory_template":false, "remember_filename_template":true,
            "archive":{"destination":"Library", "filename_template":"{unknown}"}}),
        ),
        (
            StatusCode::BAD_REQUEST,
            "invalid_template",
            json!({"kind":"archive_tracks", "remember_directory_template":true,
            "archive":{"destination":"Library", "directory_template":""}}),
        ),
        (
            StatusCode::BAD_REQUEST,
            "invalid_template",
            json!({"kind":"archive_tracks", "remember_filename_template":true,
            "archive":{"destination":"Library"}}),
        ),
        (
            StatusCode::CONFLICT,
            "selection_changed",
            json!({"kind":"archive_tracks", "selection":{"mode":"files", "ids":[uuid::Uuid::nil().to_string()]},
            "remember_directory_template":true, "remember_filename_template":false,
            "archive":{"destination":"Library", "directory_template":"Replacement/{artist}"}}),
        ),
        (
            StatusCode::BAD_REQUEST,
            "invalid_job",
            json!({"kind":"scan", "remember_directory_template":false}),
        ),
        (
            StatusCode::BAD_REQUEST,
            "invalid_job",
            json!({"kind":"scan", "remember_filename_template":true}),
        ),
        (
            StatusCode::BAD_REQUEST,
            "invalid_job",
            json!({"kind":"archive_albums", "remember_filename_template":false,
            "archive_albums":{"destination":"Library", "directory_template":ALBUM}}),
        ),
    ];
    for (expected_status, code, body) in cases {
        let (status, value) = request(&app, "POST", "/api/jobs", body.clone()).await?;
        assert_eq!(
            (status, &value["code"]),
            (expected_status, &json!(code)),
            "{body}: {value}"
        );
        assert_preferences(&app, remembered).await?;
    }

    for body in [
        json!({"kind":"archive_albums", "directory":"Inbox",
            "archive_albums":{"destination":"Library", "directory_template":"Once/{album}"}}),
        json!({"kind":"archive_tracks", "directory":"Inbox",
            "archive":{"destination":"Library", "directory_template":"Once", "filename_template":"Once {title}"}}),
    ] {
        submit_job(&app, body).await?;
        assert_preferences(&app, remembered).await?;
    }

    let cleared = submit_job(&app, json!({"kind":"archive_tracks", "directory":"Inbox", "remember_filename_template":false,
        "archive":{"destination":"Library", "directory_template":"Keep", "filename_template":"Keep {title}"}})).await?;
    assert_eq!(
        cleared.archive.unwrap().filename_template.as_deref(),
        Some("Keep {title}")
    );
    assert_preferences(&app, [Some(ALBUM), Some(TRACK), None]).await?;

    let cleared = submit_job(&app, json!({"kind":"archive_tracks", "selection":selection,
        "remember_directory_template":false, "remember_filename_template":true,
        "archive":{"destination":"Library", "directory_template":"Direct", "filename_template":"Direct {title}"}})).await?;
    assert_eq!(cleared.updated, 1);
    assert!(root.join("Library/Direct/Direct Song.wav").is_file());
    assert_preferences(&app, [Some(ALBUM), None, Some("Direct {title}")]).await?;

    let cleared = submit_job(
        &app,
        json!({"kind":"archive_albums", "directory":"Inbox", "remember_directory_template":false,
        "archive_albums":{"destination":"Library", "directory_template":"One-off/{album}"}}),
    )
    .await?;
    assert_eq!(
        cleared.archive_albums.unwrap().directory_template,
        "One-off/{album}"
    );
    assert_preferences(&app, [None, None, Some("Direct {title}")]).await?;
    Ok(())
}
