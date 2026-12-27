use std::fs::File;

use axum::http::header::CACHE_CONTROL;
use rustix::fs::{FlockOperation, flock};

use super::*;

async fn configuration(app: &Router, scope: Value) -> Result<Value> {
    let response = app
        .clone()
        .oneshot(
            Request::post("/api/jobs/preferences")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&scope)?))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK, "{scope}");
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok(serde_json::from_slice::<Value>(&bytes)?["config"].clone())
}

#[tokio::test]
async fn large_job_selections_reach_inventory_validation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let providers = Providers::with_endpoints(
        "http://127.0.0.1:1",
        "http://127.0.0.1:1",
        "http://127.0.0.1:1",
    )?;
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            providers,
        ),
        root,
    );
    let ids: Vec<_> = (1..=100_000)
        .map(|number| uuid::Uuid::from_u128(number).to_string())
        .collect();
    let body = json!({"kind":"tag", "selection":{"mode":"files", "ids":ids}});
    for path in ["/api/jobs/preferences", "/api/jobs"] {
        let (status, error) = request(&app, "POST", path, body.clone()).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {error}");
        assert_eq!(error["code"], "selection_changed");
    }
    Ok(())
}

#[tokio::test]
async fn archive_configuration_follows_accepted_manual_submissions() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?.join("music");
    for directory in ["A", "B", "C", "Library"] {
        fs::create_dir_all(root.join(directory))?;
    }
    let song = root.join("A/song.wav");
    write_wav(&song, Some("Song"))?;
    let url = format!("sqlite://{}", temp.path().join("jobs.db").display());
    let providers = Providers::with_endpoints(
        "http://127.0.0.1:1",
        "http://127.0.0.1:1",
        "http://127.0.0.1:1",
    )?;
    let app = router(
        Application::start(root.clone(), Store::connect(&url).await?, providers.clone()),
        root.join("web"),
    );
    let scope = |directory: &str| json!({"kind":"archive_music", "directory":directory});
    let manual = |directory: &str, template: &str, remember| {
        json!({
            "kind":"archive_music", "directory":directory, "remember_configuration":remember,
            "archive_music": {
                "mode":"scan", "include_target_extras":true, "update_cue":false,
                "tracks": {
                    "destination":"Library", "output":"copy", "custom_directory":true,
                    "directory_template":template, "fallback_directory":"Unknown/{artist}",
                    "custom_filename":true, "filename_template":"Filed {title}",
                    "skip_missing_filename":false, "include_album_tracks":false
                }
            }
        })
    };
    assert!(configuration(&app, scope("A")).await?.is_null());

    let locked = File::open(&song)?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;
    let (status, accepted) = request(
        &app,
        "POST",
        "/api/jobs",
        manual("A", "First/{artist}", true),
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let a = configuration(&app, scope("A")).await?;
    assert_eq!(
        a,
        json!({"kind":"archive_music", "archive_music":accepted["archive_music"]})
    );
    assert_eq!(a["archive_music"]["update_cue"], false);
    assert_eq!(a["archive_music"]["include_target_extras"], true);
    assert_eq!(
        a["archive_music"]["tracks"]["fallback_directory"],
        "Unknown/{artist}"
    );
    assert_eq!(configuration(&app, scope("B")).await?, a);
    flock(&locked, FlockOperation::Unlock)?;
    finish(&app, accepted["id"].as_str().unwrap()).await?;

    submit_job(&app, manual("B", "Second/{artist}", true)).await?;
    let b = configuration(&app, scope("B")).await?;
    assert_ne!(a, b);
    assert_eq!(configuration(&app, scope("A")).await?, a);
    assert_eq!(configuration(&app, scope("C")).await?, b);
    for (directory, source) in [("A", "A"), ("C", "B")] {
        let (_, response) =
            request(&app, "POST", "/api/jobs/preferences", scope(directory)).await?;
        assert_eq!(response["source_directory"], source);
    }
    let temporary = submit_job(&app, manual("A", "One-off/{artist}", false)).await?;
    assert_eq!(
        temporary
            .archive_music
            .unwrap()
            .tracks
            .unwrap()
            .directory_template,
        "One-off/{artist}"
    );

    for body in [
        manual("C", "{unknown}", true),
        manual("C", "", true),
        manual("Missing", "Unknown/{artist}", true),
    ] {
        assert_eq!(
            request(&app, "POST", "/api/jobs", body).await?.0,
            StatusCode::BAD_REQUEST
        );
    }
    let mut invalid = manual("A", "Tracks/{artist}", true);
    invalid["archive_music"]["tracks"]["filename_template"] = "{unknown}".into();
    assert_eq!(
        request(&app, "POST", "/api/jobs", invalid).await?,
        (StatusCode::BAD_REQUEST, json!({"code":"invalid_template"}))
    );
    assert_eq!(configuration(&app, scope("A")).await?, a);
    assert_eq!(configuration(&app, scope("C")).await?, b);

    submit_job(&app, manual("A", "Updated/{artist}", true)).await?;
    let updated = configuration(&app, scope("A")).await?;
    assert_eq!(
        updated["archive_music"]["tracks"]["directory_template"],
        "Updated/{artist}"
    );
    let reopened = router(
        Application::start(root.clone(), Store::connect(&url).await?, providers),
        root.join("web"),
    );
    assert_eq!(configuration(&reopened, scope("C")).await?, updated);
    assert_eq!(configuration(&reopened, scope("B")).await?, b);
    assert!(song.is_file(), "copy retains the selected source");

    let original_root = temp.path().join("original-music");
    fs::rename(&root, &original_root)?;
    for directory in ["A", "Library"] {
        fs::create_dir_all(root.join(directory))?;
    }
    let expected = (StatusCode::CONFLICT, json!({"code":"music_root_changed"}));
    assert_eq!(
        request(&reopened, "POST", "/api/jobs/preferences", scope("A")).await?,
        expected
    );
    assert_eq!(
        request(
            &reopened,
            "POST",
            "/api/jobs",
            manual("A", "Wrong library/{artist}", true)
        )
        .await?,
        expected
    );
    fs::rename(&root, temp.path().join("replacement-music"))?;
    fs::rename(&original_root, &root)?;
    assert_eq!(configuration(&reopened, scope("A")).await?, updated);
    Ok(())
}

#[tokio::test]
async fn manual_archive_and_tagging_configuration_stay_independent_of_automation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?.join("music");
    for directory in ["Inbox", "Library"] {
        fs::create_dir_all(root.join(directory))?;
    }
    let endpoint = "http://127.0.0.1:1";
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::with_endpoints(endpoint, endpoint, endpoint)?.with_netease(endpoint)?,
        ),
        root.join("web"),
    );
    let tag_scope = json!({"kind":"tag", "directory":"Inbox"});
    let archive_scope = json!({"kind":"archive_music", "directory":"Inbox"});
    let manual_archive = |albums| {
        json!({
            "kind":"archive_music", "directory":"Inbox", "remember_configuration":true,
            "archive_music":{"albums":albums}
        })
    };
    let manual_tag = json!({"kind":"tag", "directory":"Inbox", "remember_configuration":true,
        "tagging":{"catalogs":["musicbrainz", "netease"], "fields":["title"], "match_mode":"strict",
            "overwrite":false, "prefer_cache":false}});
    let automated_tag =
        json!({"catalogs":["netease"], "fields":["artist"], "match_mode":"relaxed"});
    let automation = |albums: Value| {
        let plan = |kind: &str, mode: &str, config: Value| {
            json!({
                "id":kind, "name":kind, "steps":[{"id":"step","mode":mode,"task":{"kind":"inline","config":config}}],
                "triggers":[{"id":"daily","schedule":{"kind":"daily","time":"03:00","timezone":"UTC"}}]
            })
        };
        json!({"directory":"Inbox", "plans":[
            plan("archive_music", "scan", json!({"kind":"archive_music", "archive_music":{"albums":albums}})),
            plan("tag", "incremental", json!({"kind":"tag", "tagging":automated_tag}))
        ]})
    };

    let archive = json!({"destination":"Library", "directory_template":"{date}/{album}", "lookup_release_date":true,
        "catalogs":["netease", "musicbrainz"], "match_mode":"relaxed", "prefer_cache":false});
    submit_job(&app, manual_archive(archive.clone())).await?;
    assert!(configuration(&app, tag_scope.clone()).await?.is_null());
    let saved_archive = configuration(&app, archive_scope.clone()).await?;
    assert_eq!(
        saved_archive["archive_music"]["albums"]["catalogs"],
        archive["catalogs"]
    );
    assert_eq!(
        saved_archive["archive_music"]["albums"]["match_mode"],
        "relaxed"
    );

    submit_job(&app, manual_tag.clone()).await?;
    let saved_tag = configuration(&app, tag_scope.clone()).await?;
    assert_eq!(saved_tag["tagging"], manual_tag["tagging"]);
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
        let mut invalid = archive.clone();
        invalid["catalogs"] = catalogs;
        for (path, body) in [
            ("/api/jobs", manual_archive(invalid.clone())),
            ("/api/sources", automation(invalid)),
        ] {
            assert_eq!(
                request(&app, "POST", path, body).await?,
                (status, json!({"code":code}))
            );
        }
    }

    let mut automated_archive = archive.clone();
    automated_archive["catalogs"] = json!(["musicbrainz"]);
    automated_archive["match_mode"] = "strict".into();
    automated_archive["output"] = "move".into();
    let (status, source) = request(
        &app,
        "POST",
        "/api/sources",
        automation(automated_archive.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{source}");
    let id = source["id"].as_str().unwrap();
    let mut invalid = automated_archive.clone();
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
    let (status, source) = request(
        &app,
        "PUT",
        &format!("/api/sources/{id}"),
        json!({"revision":1,"config":automation(automated_archive.clone())}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{source}");
    for kind in ["archive_music", "tag"] {
        let (status, job) = request(
            &app,
            "POST",
            &format!("/api/sources/{id}/plans/{kind}/triggers/daily/run?revision=2"),
            Value::Null,
        )
        .await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{job}");
        let finished = serde_json::to_value(finish(&app, job["id"].as_str().unwrap()).await?)?;
        if kind == "tag" {
            assert_eq!(finished["tagging"]["catalogs"], automated_tag["catalogs"]);
            assert_eq!(finished["tagging"]["match_mode"], "relaxed");
        } else {
            assert_eq!(
                finished["archive_music"]["albums"]["catalogs"],
                automated_archive["catalogs"]
            );
            assert_eq!(finished["archive_music"]["albums"]["match_mode"], "strict");
            assert_eq!(finished["archive_music"]["albums"]["output"], "move");
        }
    }
    assert_eq!(configuration(&app, tag_scope).await?, saved_tag);
    assert_eq!(configuration(&app, archive_scope).await?, saved_archive);
    Ok(())
}

#[tokio::test]
async fn selected_configuration_uses_current_paths_and_the_nearest_common_parent() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?.join("music");
    for directory in ["A/x", "A/y", "AB", "New"] {
        fs::create_dir_all(root.join(directory))?;
    }
    for (path, title) in [
        ("A/x/first.wav", "First"),
        ("A/y/second.wav", "Second"),
        ("AB/third.wav", "Third"),
    ] {
        write_wav(&root.join(path), Some(title))?;
    }
    let endpoint = "http://127.0.0.1:1";
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::with_endpoints(endpoint, endpoint, endpoint)?,
        ),
        root.join("web"),
    );
    let folder = |directory: &str| json!({"kind":"tag", "directory":directory});
    let tag = |directory: &str, mode: &str, prefer_cache: bool| {
        json!({"kind":"tag", "directory":directory, "remember_configuration":true,
            "tagging":{"catalogs":["musicbrainz"], "fields":["title"], "match_mode":mode,
                "overwrite":false, "prefer_cache":prefer_cache}})
    };
    let files = |ids: &[&str]| json!({"mode":"files", "ids":ids});
    let selected = |ids: &[&str]| json!({"kind":"tag", "selection":files(ids)});
    submit_job(&app, json!({"kind":"scan"})).await?;
    let first = library_ids(&app, json!({"q":"first.wav"})).await?.remove(0);
    let second = library_ids(&app, json!({"q":"second.wav"}))
        .await?
        .remove(0);
    let third = library_ids(&app, json!({"q":"third.wav"})).await?.remove(0);

    submit_job(&app, tag("", "strict", true)).await?;
    submit_job(&app, tag("A", "relaxed", true)).await?;
    submit_job(&app, tag("A/x", "strict", false)).await?;
    submit_job(&app, tag("AB", "relaxed", false)).await?;
    assert_eq!(
        configuration(&app, selected(&[&first])).await?,
        configuration(&app, folder("A/x")).await?
    );
    assert_eq!(
        configuration(&app, selected(&[&first, &second])).await?,
        configuration(&app, folder("A")).await?
    );
    assert_eq!(
        configuration(&app, selected(&[&first, &third])).await?,
        configuration(&app, folder("")).await?
    );

    let mut submit = tag("", "strict", false);
    submit["selection"] = files(&[&first, &second]);
    submit_job(&app, submit).await?;
    let saved = configuration(&app, folder("A")).await?;
    assert_eq!(saved["tagging"]["match_mode"], "strict");
    assert_eq!(saved["tagging"]["prefer_cache"], false);
    assert_eq!(configuration(&app, folder("New")).await?, saved);

    fs::rename(root.join("A/x/first.wav"), root.join("AB/first.wav"))?;
    submit_job(&app, json!({"kind":"scan"})).await?;
    assert_eq!(
        library_ids(&app, json!({"q":"first.wav"}))
            .await?
            .as_slice(),
        std::slice::from_ref(&first)
    );
    assert_eq!(
        configuration(&app, selected(&[&first])).await?,
        configuration(&app, folder("AB")).await?
    );
    let mut wrong_scope = tag("A", "relaxed", true);
    wrong_scope["selection"] = files(&[&first]);
    assert_eq!(
        request(&app, "POST", "/api/jobs", wrong_scope).await?,
        (StatusCode::CONFLICT, json!({"code":"selection_changed"}))
    );

    fs::rename(root.join("AB/first.wav"), temp.path().join("original.wav"))?;
    write_wav(&root.join("AB/first.wav"), Some("Replacement"))?;
    let expected = (StatusCode::CONFLICT, json!({"code":"selection_changed"}));
    assert_eq!(
        request(&app, "POST", "/api/jobs/preferences", selected(&[&first])).await?,
        expected
    );
    let stale_config = tag("", "relaxed", true);
    for remember in [true, false] {
        let mut stale = stale_config.clone();
        stale["remember_configuration"] = remember.into();
        stale["selection"] = files(&[&first]);
        let job = submit_job(&app, stale).await?;
        assert_eq!(job.skipped, 1);
        assert_eq!(configuration(&app, folder("New")).await?, saved);
    }

    let root_config = configuration(&app, folder("")).await?;
    assert_eq!(
        configuration(&app, selected(&[&first, &second])).await?,
        configuration(&app, folder("A/y")).await?
    );
    let mut partial = tag("", "relaxed", true);
    partial["selection"] = files(&[&first, &second]);
    let job = submit_job(&app, partial).await?;
    assert_eq!((job.unchanged, job.skipped), (1, 1));
    let saved_partial = configuration(&app, folder("A/y")).await?;
    assert_eq!(saved_partial["tagging"]["match_mode"], "relaxed");
    assert_eq!(saved_partial["tagging"]["prefer_cache"], true);
    assert_eq!(configuration(&app, folder("")).await?, root_config);

    submit_job(&app, json!({"kind":"scan"})).await?;
    assert_eq!(
        request(&app, "POST", "/api/jobs/preferences", selected(&[&first])).await?,
        expected
    );
    assert_eq!(configuration(&app, folder("A")).await?, saved);
    assert_eq!(configuration(&app, folder("New")).await?, saved_partial);
    Ok(())
}

#[tokio::test]
async fn selected_configuration_normalizes_each_parent_after_a_case_only_rename() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?.join("music");
    for directory in ["Album/x", "Album/y"] {
        fs::create_dir_all(root.join(directory))?;
    }
    if !root.join("album").is_dir() {
        return Ok(());
    }
    write_wav(&root.join("Album/x/first.wav"), Some("First"))?;
    write_wav(&root.join("Album/y/second.wav"), Some("Second"))?;
    let endpoint = "http://127.0.0.1:1";
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::with_endpoints(endpoint, endpoint, endpoint)?,
        ),
        root.join("web"),
    );
    let tag = |prefer_cache: bool| {
        json!({"kind":"tag", "remember_configuration":true,
            "tagging":{"catalogs":["musicbrainz"], "fields":["title"], "prefer_cache":prefer_cache}})
    };
    let folder = |directory: &str| json!({"kind":"tag", "directory":directory});
    submit_job(&app, json!({"kind":"scan"})).await?;
    submit_job(&app, tag(true)).await?;
    let root_config = configuration(&app, folder("")).await?;
    let ids = library_ids(&app, json!({})).await?;
    assert_eq!(ids.len(), 2);

    fs::rename(root.join("Album"), root.join("intermediate"))?;
    fs::rename(root.join("intermediate"), root.join("album"))?;
    submit_job(&app, json!({"kind":"scan", "directory":"album/x"})).await?;
    let mut body = tag(false);
    body["selection"] = json!({"mode":"files", "ids":ids});
    submit_job(&app, body).await?;

    let saved = configuration(&app, folder("album")).await?;
    assert_eq!(saved["tagging"]["prefer_cache"], false);
    assert_eq!(configuration(&app, folder("")).await?, root_config);
    assert_eq!(
        configuration(
            &app,
            json!({"kind":"tag", "selection":{"mode":"files", "ids":ids}})
        )
        .await?,
        saved
    );
    Ok(())
}
