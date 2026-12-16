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
    let mut expected = json!({
        "album_directory_template": album,
        "track_directory_template": track,
        "track_filename_template": name,
    });
    if album.is_some() {
        expected["album_custom_directory"] = true.into();
    }
    if track.is_some() {
        expected["track_custom_directory"] = true.into();
    }
    if name.is_some() {
        expected["track_custom_filename"] = true.into();
        expected["track_skip_missing_filename"] = false.into();
    }
    assert_eq!(serde_json::from_slice::<Value>(&bytes)?, expected);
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
        json!({"kind":"archive_music", "directory":"Inbox", "remember_album_directory_template":true,
            "archive_music":{"albums":{"destination":"Library", "directory_template":ALBUM}}}),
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
        "kind":"archive_music", "selection":selection,
        "remember_track_directory_template":true, "remember_track_filename_template":true,
        "archive_music":{"tracks":{"destination":"Library", "directory_template":TRACK, "filename_template":NAME}}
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
            json!({"kind":"archive_music", "remember_album_directory_template":false,
            "archive_music":{"albums":{"destination":"Library", "directory_template":"{title}"}}}),
        ),
        (
            StatusCode::BAD_REQUEST,
            "invalid_template",
            json!({"kind":"archive_music", "remember_track_directory_template":false, "remember_track_filename_template":true,
            "archive_music":{"tracks":{"destination":"Library", "filename_template":"{unknown}"}}}),
        ),
        (
            StatusCode::BAD_REQUEST,
            "invalid_template",
            json!({"kind":"archive_music", "remember_track_directory_template":true,
            "archive_music":{"tracks":{"destination":"Library", "directory_template":""}}}),
        ),
        (
            StatusCode::BAD_REQUEST,
            "invalid_template",
            json!({"kind":"archive_music", "remember_track_filename_template":true,
            "archive_music":{"tracks":{"destination":"Library"}}}),
        ),
        (
            StatusCode::CONFLICT,
            "selection_changed",
            json!({"kind":"archive_music", "selection":{"mode":"files", "ids":[uuid::Uuid::nil().to_string()]},
            "remember_track_directory_template":true, "remember_track_filename_template":false,
            "archive_music":{"tracks":{"destination":"Library", "directory_template":"Replacement/{artist}", "filename_template":NAME}}}),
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

    for branch in ["album", "track"] {
        for field in ["directory", "filename"] {
            for save in [true, false] {
                let mut body = json!({
                    "kind":"archive_music", "directory":"Inbox",
                    "archive_music":{
                        "albums":{"destination":"Library", "directory_template":"{album_artist}/{album}", "filename_template":"{title}"},
                        "tracks":{"destination":"Library", "directory_template":"{artist}", "filename_template":"{title}"}
                    }
                });
                body[format!("remember_{branch}_{field}_template")] = save.into();
                assert_eq!(
                    request(&app, "POST", "/api/jobs", body).await?,
                    (StatusCode::BAD_REQUEST, json!({"code":"invalid_template"}))
                );
                assert_preferences(&app, remembered).await?;
            }
        }
    }

    for body in [
        json!({"kind":"archive_music", "directory":"Inbox",
            "archive_music":{"albums":{"destination":"Library", "directory_template":"Once/{album}"}}}),
        json!({"kind":"archive_music", "directory":"Inbox",
            "archive_music":{"tracks":{"destination":"Library", "directory_template":"Once", "filename_template":"Once {title}"}}}),
    ] {
        submit_job(&app, body).await?;
        assert_preferences(&app, remembered).await?;
    }

    let cleared = submit_job(&app, json!({"kind":"archive_music", "directory":"Inbox", "remember_track_filename_template":false,
        "archive_music":{"tracks":{"destination":"Library", "directory_template":"Keep", "filename_template":"Keep {title}"}}})).await?;
    assert_eq!(
        cleared
            .archive_music
            .unwrap()
            .tracks
            .unwrap()
            .filename_template
            .as_deref(),
        Some("Keep {title}")
    );
    assert_preferences(&app, [Some(ALBUM), Some(TRACK), None]).await?;

    let cleared = submit_job(&app, json!({"kind":"archive_music", "selection":selection,
        "remember_track_directory_template":false, "remember_track_filename_template":true,
        "archive_music":{"tracks":{"destination":"Library", "directory_template":"Direct", "filename_template":"Direct {title}"}}})).await?;
    assert_eq!(cleared.updated, 1);
    assert!(root.join("Library/Direct/Direct Song.wav").is_file());
    assert_preferences(&app, [Some(ALBUM), None, Some("Direct {title}")]).await?;

    let cleared = submit_job(
        &app,
        json!({"kind":"archive_music", "directory":"Inbox", "remember_album_directory_template":false,
        "archive_music":{"albums":{"destination":"Library", "directory_template":"One-off/{album}"}}}),
    )
    .await?;
    assert_eq!(
        cleared
            .archive_music
            .unwrap()
            .albums
            .unwrap()
            .directory_template,
        "One-off/{album}"
    );
    assert_preferences(&app, [None, None, Some("Direct {title}")]).await?;
    Ok(())
}

#[tokio::test]
async fn online_archive_and_manual_tagging_share_sources_and_remember_modes_independently()
-> Result<()> {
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
    let read_tagging = || request(&app, "GET", "/api/tagging/preferences", Value::Null);
    let read_archive = || request(&app, "GET", "/api/archive/preferences", Value::Null);
    let manual = |options| json!({"kind":"archive_music", "directory":"Inbox", "archive_music":{"albums":options}});
    let automation = |options| {
        let plan = |kind: &str, mode: &str, config: Value| {
            json!({
                "id":kind, "name":kind, "steps":[{"id":"step","mode":mode,"task":{"kind":"inline","config":config}}],
                "triggers":[{"id":"daily","schedule":{"kind":"daily","time":"03:00","timezone":"UTC"}}]
            })
        };
        json!({"directory":"Inbox", "plans":[
            plan("archive_music", "scan", json!({"kind":"archive_music", "archive_music":{"albums":options}})),
            plan("tag", "incremental", json!({"kind":"tag", "tagging":{
                "catalogs":["musicbrainz"], "fields":["title"], "match_mode":"relaxed"
            }}))
        ]})
    };
    let ordered = json!(["netease", "musicbrainz"]);
    let remembered = (StatusCode::OK, json!({"catalogs":ordered}));
    let empty = (StatusCode::OK, json!({"catalogs":null}));
    assert_eq!(read_tagging().await?, empty);
    assert_preferences(&app, [None; 3]).await?;

    let mut options = json!({"destination":"Library", "directory_template":"{date}/{album}"});
    let defaults = submit_job(&app, manual(options.clone())).await?;
    let defaults = serde_json::to_value(defaults.archive_music.unwrap().albums)?;
    assert_eq!(defaults["lookup_release_date"], true);
    assert_eq!(defaults["catalogs"], json!(["musicbrainz"]));
    assert_eq!(defaults["match_mode"], "strict");
    assert_preferences(&app, [None; 3]).await?;
    assert_eq!(read_tagging().await?, empty);

    options["directory_template"] = "Artists/{album_artist}/{album}".into();
    options["catalogs"] = ordered.clone();
    options["match_mode"] = "relaxed".into();
    let mut job = manual(options.clone());
    job["remember_sources"] = true.into();
    job["remember_match_mode"] = true.into();
    let (status, accepted) = request(&app, "POST", "/api/jobs", job).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(accepted["archive_music"]["albums"]["catalogs"], ordered);
    assert_eq!(accepted["archive_music"]["albums"]["match_mode"], "relaxed");
    assert_eq!(read_archive().await?.1["match_mode"], "relaxed");
    assert_eq!(read_tagging().await?, remembered);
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
        invalid["match_mode"] = "strict".into();
        let mut job = manual(invalid.clone());
        job["remember_sources"] = true.into();
        job["remember_match_mode"] = true.into();
        for (path, body) in [("/api/jobs", job), ("/api/sources", automation(invalid))] {
            assert_eq!(
                request(&app, "POST", path, body).await?,
                (status, json!({"code":code}))
            );
        }
        assert_eq!(read_tagging().await?, remembered);
        assert_eq!(read_archive().await?.1["match_mode"], "relaxed");
    }

    for inactive in [
        json!({"destination":"Library", "directory_template":"album_artist/{album}",
            "catalogs":[], "match_mode":"strict"}),
        json!({"destination":"Library", "directory_template":"{album_artist}/{album}",
            "lookup_release_date":false, "catalogs":["discogs"], "match_mode":"strict"}),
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
        assert_eq!(read_tagging().await?, remembered);
        assert_eq!(read_archive().await?.1["match_mode"], "relaxed");
    }

    let mut rejected = manual(options.clone());
    rejected["archive_music"]["albums"]["match_mode"] = "strict".into();
    rejected["remember_sources"] = false.into();
    rejected["remember_match_mode"] = false.into();
    rejected["selection"] = json!({"mode":"files", "ids":[uuid::Uuid::nil().to_string()]});
    assert_eq!(
        request(&app, "POST", "/api/jobs", rejected).await?,
        (StatusCode::CONFLICT, json!({"code":"selection_changed"}))
    );
    assert_eq!(read_tagging().await?, remembered);
    assert_eq!(read_archive().await?.1["match_mode"], "relaxed");

    submit_job(
        &app,
        json!({"kind":"tag", "directory":"Inbox", "remember_match_mode":true, "tagging":{
            "catalogs":["musicbrainz"], "fields":["title"]
        }}),
    )
    .await?;
    let tagged = (
        StatusCode::OK,
        json!({"catalogs":ordered, "match_mode":"strict"}),
    );
    assert_eq!(read_tagging().await?, tagged);
    assert_eq!(read_archive().await?.1["match_mode"], "relaxed");

    let rules = json!({"destination":"Library", "directory_template":"{album_artist}/{album}",
        "catalogs":["musicbrainz"]});
    submit_job(&app, manual(rules.clone())).await?;
    assert_eq!(read_archive().await?.1["match_mode"], "relaxed");
    let mut remember = manual(rules.clone());
    remember["remember_match_mode"] = true.into();
    submit_job(&app, remember).await?;
    assert_eq!(read_archive().await?.1["match_mode"], "strict");
    assert_eq!(read_tagging().await?, tagged);
    let (status, source) = request(&app, "POST", "/api/sources", automation(rules.clone())).await?;
    assert_eq!(status, StatusCode::CREATED, "{source}");
    assert_eq!(
        source["config"]["plans"][0]["steps"][0]["task"]["config"]["archive_music"]["albums"]["match_mode"],
        "strict"
    );
    assert_eq!(
        source["config"]["plans"][1]["steps"][0]["task"]["config"]["tagging"]["match_mode"],
        "relaxed"
    );
    let id = source["id"].as_str().unwrap();
    let mut invalid = rules.clone();
    invalid["catalogs"] = json!([]);
    assert_eq!(
        request(
            &app,
            "PUT",
            &format!("/api/sources/{id}"),
            json!({"revision":1,"config":automation(invalid)})
        )
        .await?,
        (
            StatusCode::BAD_REQUEST,
            json!({"code":"invalid_tagging_options"})
        )
    );
    let mut updated = rules;
    updated["match_mode"] = "relaxed".into();
    let (status, source) = request(
        &app,
        "PUT",
        &format!("/api/sources/{id}"),
        json!({"revision":1,"config":automation(updated)}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{source}");
    assert_eq!(
        source["config"]["plans"][0]["steps"][0]["task"]["config"]["archive_music"]["albums"]["match_mode"],
        "relaxed"
    );
    for kind in ["archive_music", "tag"] {
        let (status, job) = request(
            &app,
            "POST",
            &format!("/api/sources/{id}/plans/{kind}/triggers/daily/run?revision=2"),
            Value::Null,
        )
        .await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{job}");
        let options = |job: &Value| {
            if kind == "tag" {
                job["tagging"].clone()
            } else {
                job["archive_music"]["albums"].clone()
            }
        };
        assert_eq!(options(&job)["catalogs"], json!(["musicbrainz"]));
        assert_eq!(options(&job)["match_mode"], "relaxed");
        let finished = serde_json::to_value(finish(&app, job["id"].as_str().unwrap()).await?)?;
        assert_eq!(options(&finished)["match_mode"], "relaxed");
    }
    assert_eq!(read_tagging().await?, tagged);
    assert_eq!(read_archive().await?.1["match_mode"], "strict");

    fs::create_dir(root.join("Selected"))?;
    write_wav(&root.join("Selected/song.wav"), Some("Song"))?;
    write_wav(&root.join("Selected/other.wav"), Some("Other"))?;
    submit_job(&app, json!({"kind":"scan", "directory":"Selected"})).await?;
    let ids = library_ids(&app, json!({"q":"song.wav"})).await?;
    assert_eq!(ids.len(), 1);
    let mut clear = manual(options);
    clear["directory"] = "Selected".into();
    clear["remember_sources"] = false.into();
    clear["remember_match_mode"] = false.into();
    clear["selection"] = json!({"mode":"files", "ids":ids});
    let selected = submit_job(&app, clear).await?;
    let (status, rows) = request(
        &app,
        "GET",
        &format!("/api/jobs/{}/items", selected.id),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{rows}");
    let rows: Vec<JobFile> = serde_json::from_value(rows)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result.path, "Selected/song.wav");
    assert_eq!(
        json!(selected.archive_music.unwrap().albums.unwrap().match_mode),
        "relaxed"
    );
    assert_preferences(&app, [None; 3]).await?;
    assert_eq!(
        read_tagging().await?,
        (
            StatusCode::OK,
            json!({"catalogs":null, "match_mode":"strict"})
        )
    );
    Ok(())
}
