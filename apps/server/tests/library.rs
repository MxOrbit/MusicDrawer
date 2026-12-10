use std::{fs, os::unix::fs::symlink};

use anyhow::Result;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use musicdrawer::{
    application::Application,
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn get(app: &Router, uri: &str) -> Result<(StatusCode, Value)> {
    let response = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty())?)
        .await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

#[tokio::test]
async fn browses_audio_without_scanning_and_resumes_after_a_removed_cursor() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir_all(root.join("Intake/A/Disc"))?;
    // Empty supported files still appear in discovery without parsing metadata.
    for path in [
        "Intake/A/Beta.FLAC",
        "Intake/A/Disc/Encore.m4a",
        "Intake/A+.wav",
        "Intake/Z.ogg",
        "Intake/A/Disc/words.lrc",
        "Outside.wav",
    ] {
        fs::write(root.join(path), [])?;
    }
    symlink("../Outside.wav", root.join("Intake/escape.wav"))?;
    symlink("../", root.join("Intake/loop"))?;
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        ),
        root.join("web"),
    );

    let (status, first) = get(&app, "/api/library/files?directory=Intake&limit=1").await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        first,
        json!({"files":["Intake/A/Beta.FLAC"],"has_more":true,"next_cursor":"Intake/A/Beta.FLAC"})
    );

    fs::remove_file(root.join("Intake/A/Beta.FLAC"))?;
    let (status, second) = get(
        &app,
        "/api/library/files?directory=Intake&limit=2&after=Intake%2FA%2FBeta.FLAC",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        second,
        json!({"files":["Intake/A/Disc/Encore.m4a","Intake/A+.wav"],"has_more":true,"next_cursor":"Intake/A+.wav"})
    );

    let (status, last) = get(
        &app,
        "/api/library/files?directory=Intake&after=Intake%2FA%2B.wav",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        last,
        json!({"files":["Intake/Z.ogg"],"has_more":false,"next_cursor":null})
    );

    let (status, search) = get(&app, "/api/library/files?q=%20a%2FDISC%20").await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        search,
        json!({"files":["Intake/A/Disc/Encore.m4a"],"has_more":false,"next_cursor":null})
    );
    assert_eq!(get(&app, "/api/jobs").await?.1, json!([]));

    for (query, code) in [
        ("directory=Intake%2Floop", "directory_unavailable"),
        ("directory=%2E%2E", "directory_unavailable"),
        ("directory=Intake&after=Outside.wav", "invalid_query"),
        ("after=Intake%2F%2E%2E%2FOutside.wav", "invalid_query"),
        ("limit=201", "invalid_page_size"),
        ("limit=0", "invalid_page_size"),
    ] {
        let (status, error) = get(&app, &format!("/api/library/files?{query}")).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error, json!({"code":code}));
    }
    Ok(())
}

#[tokio::test]
async fn enumerates_a_large_unscanned_library_in_bounded_pages() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    const ARTISTS: usize = 4696;
    const FILES: usize = 6686;
    for index in 0..ARTISTS {
        let dir = root.join(format!("Artist {index:04}"));
        fs::create_dir(&dir)?;
        fs::write(dir.join("First.wav"), [])?;
        if index < FILES - ARTISTS {
            fs::write(dir.join("Second.flac"), [])?;
        }
    }
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        ),
        root.join("web"),
    );

    let mut paths = std::collections::HashSet::new();
    let mut after = String::new();
    let mut pages = 0;
    loop {
        let route = format!("/api/library/files?limit=200{after}");
        let (status, page) = get(&app, &route).await?;
        assert_eq!(status, StatusCode::OK);
        let files = page["files"].as_array().unwrap();
        assert!(files.len() <= 200);
        for file in files {
            assert!(
                paths.insert(file.as_str().unwrap().to_string()),
                "repeated file"
            );
        }
        pages += 1;
        assert!(pages <= FILES.div_ceil(200));
        let Some(cursor) = page["next_cursor"].as_str() else {
            assert_eq!(page["has_more"], false);
            break;
        };
        assert_eq!(page["has_more"], true);
        after = format!("&after={}", cursor.replace(' ', "%20"));
    }
    assert_eq!(paths.len(), FILES);
    assert_eq!(get(&app, "/api/jobs").await?.1, json!([]));
    Ok(())
}
