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

#[tokio::test]
async fn album_date_lookup_shares_the_manual_tagging_source_order() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?.join("music");
    for directory in ["Inbox", "Library"] {
        fs::create_dir_all(root.join(directory))?;
    }
    let url = format!("sqlite://{}", temp.path().join("jobs.db").display());
    let endpoint = "http://127.0.0.1:1";
    let app = router(
        Application::start(
            root.clone(),
            Store::connect(&url).await?,
            Providers::with_endpoints(endpoint, endpoint, endpoint)?.with_netease(endpoint)?,
        ),
        root.join("web"),
    );
    let read_sources = || request(&app, "GET", "/api/tagging/preferences", Value::Null);
    let manual =
        |options| json!({"kind":"archive_albums", "directory":"Inbox", "archive_albums":options});
    let automation = |options| {
        json!({"directory":"Inbox", "actions":[{"enabled":false, "action":{
            "kind":"archive_albums", "archive_albums":options
        }}]})
    };
    let ordered = json!(["netease", "musicbrainz"]);
    let remembered = (StatusCode::OK, json!({"catalogs":ordered}));
    let empty = (StatusCode::OK, json!({"catalogs":null}));
    assert_eq!(read_sources().await?, empty);

    let mut options = json!({"destination":"Library", "directory_template":"{date}/{album}"});
    let defaults = submit_job(&app, manual(options.clone())).await?;
    let defaults = serde_json::to_value(defaults.archive_albums)?;
    assert_eq!(defaults["lookup_release_date"], true);
    assert_eq!(defaults["catalogs"], json!(["musicbrainz"]));
    assert_eq!(read_sources().await?, empty);

    options["catalogs"] = ordered.clone();
    let mut job = manual(options.clone());
    job["remember_sources"] = true.into();
    let (status, accepted) = request(&app, "POST", "/api/jobs", job).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(accepted["archive_albums"]["catalogs"], ordered);
    assert_eq!(read_sources().await?, remembered);
    finish(&app, accepted["id"].as_str().unwrap()).await?;

    for (catalogs, status, code) in [
        (
            json!([]),
            StatusCode::BAD_REQUEST,
            "invalid_tagging_options",
        ),
        (
            json!(["musicbrainz", "musicbrainz"]),
            StatusCode::BAD_REQUEST,
            "invalid_tagging_options",
        ),
        (
            json!(["discogs"]),
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
        ),
    ] {
        let mut invalid = options.clone();
        invalid["catalogs"] = catalogs;
        let mut job = manual(invalid.clone());
        job["remember_sources"] = true.into();
        for (path, body) in [("/api/jobs", job), ("/api/sources", automation(invalid))] {
            assert_eq!(
                request(&app, "POST", path, body).await?,
                (status, json!({"code":code}))
            );
        }
        assert_eq!(read_sources().await?, remembered);
    }

    for inactive in [
        json!({"destination":"Library", "directory_template":ALBUM, "catalogs":[]}),
        json!({"destination":"Library", "directory_template":"{date}/{album}",
            "lookup_release_date":false, "catalogs":["discogs"]}),
    ] {
        submit_job(&app, manual(inactive.clone())).await?;
        for remember in [true, false] {
            let mut job = manual(inactive.clone());
            job["remember_sources"] = remember.into();
            assert_eq!(
                request(&app, "POST", "/api/jobs", job).await?,
                (StatusCode::BAD_REQUEST, json!({"code":"invalid_job"}))
            );
        }
        assert_eq!(read_sources().await?, remembered);
    }

    let mut rejected = manual(options.clone());
    rejected["remember_sources"] = false.into();
    rejected["selection"] = json!({"mode":"files", "ids":[uuid::Uuid::nil().to_string()]});
    assert_eq!(
        request(&app, "POST", "/api/jobs", rejected).await?,
        (StatusCode::CONFLICT, json!({"code":"selection_changed"}))
    );
    assert_eq!(read_sources().await?, remembered);

    let rules = json!({"destination":"Library", "directory_template":"{date}/{album}", "catalogs":["musicbrainz"]});
    submit_job(&app, manual(rules.clone())).await?;
    assert_eq!(read_sources().await?, remembered);
    let (status, source) = request(&app, "POST", "/api/sources", automation(rules.clone())).await?;
    assert_eq!(status, StatusCode::CREATED, "{source}");
    let id = source["id"].as_str().unwrap();
    let mut invalid = rules.clone();
    invalid["catalogs"] = json!([]);
    assert_eq!(
        request(
            &app,
            "PUT",
            &format!("/api/sources/{id}"),
            automation(invalid)
        )
        .await?,
        (
            StatusCode::BAD_REQUEST,
            json!({"code":"invalid_tagging_options"})
        )
    );
    let (status, job) = request(
        &app,
        "POST",
        &format!("/api/sources/{id}/run/archive_albums"),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    assert_eq!(job["archive_albums"]["catalogs"], rules["catalogs"]);
    finish(&app, job["id"].as_str().unwrap()).await?;
    assert_eq!(read_sources().await?, remembered);

    let mut clear = manual(options);
    clear["remember_sources"] = false.into();
    submit_job(&app, clear).await?;
    assert_eq!(read_sources().await?, empty);
    Ok(())
}
