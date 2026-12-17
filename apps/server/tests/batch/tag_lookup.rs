use anyhow::Context;
use axum::{Json, extract::Request, response::IntoResponse};
use musicdrawer::domain::jobs::{RunResult, RunStatus};
use musicdrawer::{
    domain::{
        diagnostics::{FileErrorStage, JobFileDetails, LookupOutcome},
        inventory::{FileResult, JobOutcome},
        jobs::JobKind,
        refinement::Catalog,
        stats::{JobStatistics, Provider, WorkWaitReason},
        tagging::TagField,
    },
    infrastructure::audio,
};
use sqlx::{Connection, SqliteConnection};
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};

use super::*;

const RECORDING: &str = "12345678-1234-4abc-8abc-123456789012";
const RELEASE: &str = "87654321-1234-4abc-8abc-123456789012";
const LYRICS: &str = "Words from LRCLIB";
const NATIVE_LYRICS: &str = "Words from NetEase";
const PRIVATE_RESPONSE: &str = "upstream private response with credential=fixture-secret";

async fn tag_with_assets(
    catalogs: &[&str],
    fields: &[TagField],
    lrclib: StatusCode,
    native: StatusCode,
    recording_status: StatusCode,
) -> Result<(FileResult, JobFileDetails, Option<String>)> {
    let (providers, server) =
        asset_fixture(lrclib, native, recording_status, StatusCode::FORBIDDEN).await?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = root.join("Song.wav");
    write_wav(&path, Some("Song"))?;
    let original = fs::read(&path)?;
    let (result, details) = run_tag(&root, providers, catalogs, fields).await?;
    server.abort();
    if result.status != ItemStatus::Updated {
        assert_eq!(fs::read(&path)?, original);
    }
    let lyrics = audio::tagging::inspect_edit(&root, "Song.wav")?.tags.lyrics;
    Ok((result, details, lyrics))
}

async fn asset_fixture(
    lrclib: StatusCode,
    native: StatusCode,
    recording_status: StatusCode,
    artwork: StatusCode,
) -> Result<(Providers, JoinHandle<std::io::Result<()>>)> {
    let fixture =
        Router::new().fallback(move |request: Request| async move {
            let recording = json!({
                "id":RECORDING,"title":"Song","length":1,"artist-credit":[{"name":"Artist"}],
                "releases":[{"id":RELEASE,"title":"Record"}]
            });
            match request.uri().path() {
            "/ws/2/recording" if recording_status == StatusCode::NOT_FOUND => {
                Json(json!({"count":0,"recordings":[]})).into_response()
            }
            "/ws/2/recording" if recording_status != StatusCode::OK => {
                (recording_status, PRIVATE_RESPONSE).into_response()
            }
            "/ws/2/recording" => Json(json!({"count":1,"recordings":[recording]})).into_response(),
            "/ws/2/release" => Json(json!({
                "release-count":1,"release-offset":0,"releases":[{"id":RELEASE,"title":"Record"}]
            })).into_response(),
            path if path == format!("/ws/2/release/{RELEASE}") => Json(json!({
                "id":RELEASE,"title":"Record","date":"bad date!","media":[{"position":1,"tracks":[{
                    "title":"Song","position":1,"length":1,"recording":recording
                }]}]
            })).into_response(),
            "/api/get" if lrclib == StatusCode::OK => {
                Json(json!({"plainLyrics":LYRICS})).into_response()
            }
            "/api/get" => (lrclib, PRIVATE_RESPONSE).into_response(),
            path if path == format!("/release/{RELEASE}/front-500") => {
                artwork.into_response()
            }
            "/api/search/get" => Json(json!({"code":200,"result":{
                "songCount":1,"hasMore":false,"songs":[{"id":91,"name":"Song",
                    "artists":[{"name":"Artist"}],"album":{"id":12,"name":"Record"}}]
            }})).into_response(),
            "/api/album/12" => Json(json!({"code":200,"album":{
                "id":12,"name":"Record","size":1,"songs":[{"id":91,"name":"Song",
                    "no":1,"disc":"01","artists":[{"name":"Artist"}]}]
            }})).into_response(),
            "/api/song/lyric" if native == StatusCode::OK => {
                Json(json!({"code":200,"lrc":{"lyric":NATIVE_LYRICS}})).into_response()
            }
            "/api/song/lyric" => native.into_response(),
            path => panic!("unexpected fixture request {path}"),
        }
        });
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, fixture).await });
    let providers = Providers::with_endpoints(&base, &base, &base)?.with_netease(&base)?;
    Ok((providers, server))
}

async fn run_tag(
    root: &Path,
    providers: Providers,
    catalogs: &[&str],
    fields: &[TagField],
) -> Result<(FileResult, JobFileDetails)> {
    let app = router(
        Application::start(
            root.to_owned(),
            Store::connect("sqlite::memory:").await?,
            providers,
        ),
        root.join("web"),
    );
    let job = submit_job(
        &app,
        json!({"kind":"tag","tagging":{"catalogs":catalogs,"fields":fields}}),
    )
    .await?;
    let (result, details) = tag_result(&app, &job.id).await?;
    let expected = if result.status == ItemStatus::Failed {
        JobStatus::Failed
    } else {
        JobStatus::Completed
    };
    let expected_run = RunStatus::from(expected);
    assert_eq!(
        (job.run_status.state, job.run_status.result),
        (expected_run.state, expected_run.result),
        "{job:?} {result:?}"
    );
    Ok((result, details))
}

async fn tag_result(app: &Router, job_id: &str) -> Result<(FileResult, JobFileDetails)> {
    let (status, value) = request(
        app,
        "GET",
        &format!("/api/jobs/{job_id}/items?include_unchanged=true"),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let [row]: [JobFile; 1] = serde_json::from_value(value)?;
    let (status, value) = request(
        app,
        "GET",
        &format!("/api/jobs/{job_id}/items/{}/details", row.id),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let details: JobFileDetails = serde_json::from_value(value)?;
    assert!(!serde_json::to_string(&details)?.contains("fixture-secret"));
    Ok((row.result, details))
}

async fn tag_stats(app: &Router, job_id: &str) -> Result<JobStatistics> {
    let (status, stats) = request(
        app,
        "GET",
        &format!("/api/jobs/{job_id}/stats"),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    Ok(serde_json::from_value(stats)?)
}

#[tokio::test]
async fn tag_waits_on_a_503_then_keeps_usable_fields_after_retry_exhaustion() -> Result<()> {
    let (providers, server) = asset_fixture(
        StatusCode::OK,
        StatusCode::NOT_FOUND,
        StatusCode::OK,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    const PATH: &str = "Needs/Song.wav";
    fs::create_dir(root.join("Needs"))?;
    fs::create_dir(root.join("Ready"))?;
    write_wav(&root.join(PATH), Some("Song"))?;
    write_wav(&root.join("Ready/Already.wav"), Some("Already"))?;
    let original = fs::read(root.join(PATH))?;
    let store = Store::connect("sqlite::memory:").await?;
    let app = router(
        Application::start(root.clone(), store.clone(), providers),
        root.join("web"),
    );
    let (status, job) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({"kind":"tag","directory":"Needs","tagging":{
            "catalogs":["musicbrainz"],"fields":["lyrics","artwork"]
        }}),
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job: Job = serde_json::from_value(job)?;
    timeout(Duration::from_secs(10), async {
        while !store.deferred_file(&job.id, PATH).await? {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(store.items(&job.id, 0, 1, None).await?.is_empty());
    assert!(store.file_intent(&job.id, PATH).await?.is_none());
    assert_eq!(fs::read(root.join(PATH))?, original);
    let stats = tag_stats(&app, &job.id).await?;
    assert_eq!(
        stats
            .providers
            .iter()
            .find(|p| p.provider == Provider::CoverArt)
            .map(|p| (p.requests, p.failures)),
        Some((1, 1)),
    );

    let independent = submit_job(
        &app,
        json!({"kind":"tag","directory":"Ready","tagging":{
            "catalogs":["musicbrainz"],"fields":["title"]
        }}),
    )
    .await?;
    assert_eq!(independent.run_status.result, Some(RunResult::Succeeded));
    assert_eq!(independent.unchanged, 1);
    assert_eq!(tag_stats(&app, &independent.id).await?.network_requests, 0);
    assert!(store.items(&job.id, 0, 1, None).await?.is_empty());

    // Allow the real 5/15/30-second upstream backoffs to expire.
    timeout(Duration::from_secs(65), async {
        loop {
            let stats = tag_stats(&app, &job.id).await?;
            if stats
                .providers
                .iter()
                .any(|p| p.provider == Provider::CoverArt && p.failures >= 4)
            {
                break Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;
    let done = finish(&app, &job.id).await?;
    assert_eq!(done.run_status.result, Some(RunResult::Succeeded));
    let (result, details) = tag_result(&app, &job.id).await?;
    assert_eq!(result.status, ItemStatus::Updated);
    assert_eq!(result.updated_fields, [TagField::Lyrics]);
    assert_eq!(result.missing, ["artwork"]);
    assert_eq!(details.sources[0].errors[0].field, Some(TagField::Artwork));
    assert!(details.sources[0].errors[0].message.contains("503"));
    let stats = tag_stats(&app, &job.id).await?;
    assert_eq!(stats.processed_files, 1);
    assert_eq!(
        stats
            .providers
            .iter()
            .find(|p| p.provider == Provider::CoverArt)
            .map(|p| (p.requests, p.failures)),
        Some((4, 4)),
    );
    assert!(!store.deferred_file(&job.id, PATH).await?);
    server.abort();
    Ok(())
}

const DAMAGED_LYRIC: &[u8] = b"\xff\xfe\x61";

fn assert_damaged_lyrics(details: &JobFileDetails) {
    assert!(
        details.file_errors.iter().any(|error| {
            error.stage == FileErrorStage::Read
                && error.message.contains("b.zh.lrc")
                && error.message.contains("encoding")
        }),
        "{details:?}"
    );
}

#[tokio::test]
async fn damaged_lyrics_are_reported_by_scan_duplicates_and_fill_only_tag() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let audio = root.join("b.wav");
    write_wav(&audio, Some("Song"))?;
    let original = fs::read(&audio)?;
    fs::write(root.join("b.zh.lrc"), DAMAGED_LYRIC)?;
    let origin = "http://127.0.0.1:0";
    let app = router(
        Application::start(
            root.clone(),
            Store::connect("sqlite::memory:").await?,
            Providers::with_endpoints(origin, origin, origin)?,
        ),
        root.join("web"),
    );
    for body in [
        json!({"kind":"scan"}),
        json!({"kind":"find_duplicates", "duplicates":{"include_weak":false}}),
        json!({"kind":"tag", "tagging":{"catalogs":["musicbrainz"],"fields":["lyrics"]}}),
    ] {
        let job = submit_job(&app, body).await?;
        assert_eq!(job.run_status.result, Some(RunResult::Succeeded));
        assert_eq!((job.skipped, job.failed), (0, 0));
        let (result, details) = tag_result(&app, &job.id).await?;
        assert_eq!(result.reason.as_deref(), Some("lyrics_unverified"));
        assert_damaged_lyrics(&details);
        if job.kind == JobKind::Tag {
            assert_eq!(result.status, ItemStatus::Unchanged);
            assert_eq!(details.sources[0].outcome, LookupOutcome::NotQueried);
            assert_eq!(
                details.sources[0].reason.as_deref(),
                Some("lyrics_unverified")
            );
        }
        assert!(result.updated_fields.is_empty());
        assert_eq!(fs::read(&audio)?, original);
        assert_eq!(fs::read(root.join("b.zh.lrc"))?, DAMAGED_LYRIC);
    }

    // A usable lyric can coexist with one that could not be decoded.
    const VALID: &[u8] = b"[00:01]Verified words\n";
    fs::write(root.join("b.en.lrc"), VALID)?;
    fs::write(root.join("b.ja.lrc"), b"[00:01]\n")?;
    let body = json!({"kind":"tag", "tagging":{"catalogs":["musicbrainz"],"fields":["lyrics"]}});
    let job = submit_job(&app, body.clone()).await?;
    let (result, details) = tag_result(&app, &job.id).await?;
    assert_eq!(result.reason.as_deref(), Some("lyrics_unverified"));
    assert_damaged_lyrics(&details);
    let media = audio::read(&root, "b.wav")?;
    assert!(media.lyrics_unknown);
    assert_eq!(media.lyrics_bytes, Some(VALID.len() as u64));

    fs::remove_file(root.join("b.zh.lrc"))?;
    let job = submit_job(&app, body).await?;
    let (result, details) = tag_result(&app, &job.id).await?;
    assert_eq!(result.status, ItemStatus::Unchanged);
    assert_eq!(result.reason, None);
    assert!(details.file_errors.is_empty());
    assert_eq!(
        details.sources[0].reason.as_deref(),
        Some("tags_already_complete")
    );
    assert_eq!(fs::read(&audio)?, original);
    assert_eq!(fs::read(root.join("b.en.lrc"))?, VALID);
    Ok(())
}

#[tokio::test]
async fn damaged_lyrics_leave_other_tag_updates_missing_fields_and_failures_visible() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let audio = root.join("b.wav");
    write_wav(&audio, Some("Song"))?;
    fs::write(root.join("b.zh.lrc"), DAMAGED_LYRIC)?;
    let (providers, server) = asset_fixture(
        StatusCode::OK,
        StatusCode::OK,
        StatusCode::OK,
        StatusCode::FORBIDDEN,
    )
    .await?;
    let (result, details) = run_tag(
        &root,
        providers,
        &["musicbrainz"],
        &[TagField::Lyrics, TagField::Album, TagField::AlbumArtist],
    )
    .await?;
    server.abort();
    assert_eq!(result.status, ItemStatus::Updated, "{result:?} {details:?}");
    assert_eq!(result.reason.as_deref(), Some("lyrics_unverified"));
    assert_eq!(result.updated_fields, [TagField::Album]);
    assert_eq!(result.missing, ["album_artist"]);
    assert_damaged_lyrics(&details);
    assert_eq!(details.sources[0].fields, [TagField::Album]);
    assert!(
        audio::tagging::inspect_edit(&root, "b.wav")?
            .tags
            .lyrics
            .is_none()
    );

    let (providers, server) = asset_fixture(
        StatusCode::OK,
        StatusCode::OK,
        StatusCode::FORBIDDEN,
        StatusCode::FORBIDDEN,
    )
    .await?;
    let (result, details) = run_tag(
        &root,
        providers,
        &["musicbrainz"],
        &[TagField::Lyrics, TagField::AlbumArtist],
    )
    .await?;
    server.abort();
    assert_eq!(result.status, ItemStatus::Failed);
    assert_eq!(result.reason.as_deref(), Some("provider_failed"));
    assert_eq!(result.missing, ["album_artist"]);
    assert_damaged_lyrics(&details);
    assert_eq!(fs::read(root.join("b.zh.lrc"))?, DAMAGED_LYRIC);
    Ok(())
}

#[tokio::test]
async fn exact_match_distinguishes_absent_failed_and_found_lyrics() -> Result<()> {
    for (http, status, outcome, lookup, reason) in [
        (
            StatusCode::NOT_FOUND,
            ItemStatus::Skipped,
            JobOutcome::NoData,
            LookupOutcome::NoData,
            Some("tag_no_data"),
        ),
        (
            StatusCode::FORBIDDEN,
            ItemStatus::Failed,
            JobOutcome::Failed,
            LookupOutcome::Failed,
            Some("provider_failed"),
        ),
        (
            StatusCode::OK,
            ItemStatus::Updated,
            JobOutcome::Updated,
            LookupOutcome::Found,
            None,
        ),
    ] {
        let catalogs: &[_] = if http == StatusCode::OK {
            &["musicbrainz", "netease"]
        } else {
            &["musicbrainz"]
        };
        let (result, details, lyrics) = tag_with_assets(
            catalogs,
            &[TagField::Lyrics],
            http,
            StatusCode::NOT_FOUND,
            StatusCode::OK,
        )
        .await?;
        assert_eq!(
            (result.status, result.outcome, result.reason.as_deref()),
            (status, outcome, reason)
        );
        assert!(details.file_errors.is_empty());
        let source = &details.sources[0];
        assert_eq!(source.catalog, Catalog::Musicbrainz);
        assert_eq!(source.outcome, lookup);
        assert_eq!(source.reason.as_deref(), reason);
        if status == ItemStatus::Updated {
            assert_eq!(result.updated_fields, [TagField::Lyrics]);
            assert!(result.missing.is_empty());
            assert_eq!(lyrics.as_deref(), Some(LYRICS));
            assert_eq!(source.fields, [TagField::Lyrics]);
            assert!(source.errors.is_empty());
            assert_eq!(details.sources[1].catalog, Catalog::Netease);
            assert_eq!(details.sources[1].outcome, LookupOutcome::NotQueried);
            assert_eq!(
                details.sources[1].reason.as_deref(),
                Some("fields_filled_by_previous_sources")
            );
        } else {
            assert!(result.updated_fields.is_empty());
            assert_eq!(result.missing, ["lyrics"]);
            assert!(lyrics.is_none());
            assert!(source.fields.is_empty());
            if status == ItemStatus::Failed {
                assert_eq!(source.errors.len(), 1);
                assert_eq!(source.errors[0].field, Some(TagField::Lyrics));
                assert!(source.errors[0].message.contains("LRCLIB"));
                assert!(source.errors[0].message.contains("403"));
            } else {
                assert!(source.errors.is_empty());
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn asset_errors_preserve_verified_fields_and_catalog_fallback() -> Result<()> {
    let (partial, details, lyrics) = tag_with_assets(
        &["musicbrainz"],
        &[TagField::Lyrics, TagField::Artwork],
        StatusCode::OK,
        StatusCode::NOT_FOUND,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(partial.status, ItemStatus::Updated);
    assert_eq!(partial.updated_fields, [TagField::Lyrics]);
    assert_eq!(partial.missing, ["artwork"]);
    assert_eq!(lyrics.as_deref(), Some(LYRICS));
    let [source] = details.sources.as_slice() else {
        anyhow::bail!("expected a MusicBrainz diagnostic");
    };
    assert_eq!(source.outcome, LookupOutcome::Found);
    assert_eq!(source.fields, [TagField::Lyrics]);
    assert_eq!(source.errors.len(), 1);
    assert_eq!(source.errors[0].field, Some(TagField::Artwork));
    assert!(source.errors[0].message.contains("Cover Art Archive"));
    assert!(source.errors[0].message.contains("403"));

    let (unresolved, details, _) = tag_with_assets(
        &["netease"],
        &[TagField::Lyrics],
        StatusCode::NOT_FOUND,
        StatusCode::FORBIDDEN,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(unresolved.status, ItemStatus::Failed);
    assert_eq!(unresolved.reason.as_deref(), Some("provider_failed"));
    assert_eq!(details.sources[0].outcome, LookupOutcome::Failed);
    assert_eq!(details.sources[0].errors[0].field, Some(TagField::Lyrics));

    let (resolved, details, lyrics) = tag_with_assets(
        &["musicbrainz", "netease"],
        &[TagField::Lyrics],
        StatusCode::BAD_GATEWAY,
        StatusCode::OK,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(resolved.status, ItemStatus::Updated);
    assert_eq!(resolved.updated_fields, [TagField::Lyrics]);
    assert!(resolved.missing.is_empty());
    assert_eq!(lyrics.as_deref(), Some(NATIVE_LYRICS));
    assert_eq!(details.sources[0].outcome, LookupOutcome::Failed);
    assert_eq!(details.sources[1].outcome, LookupOutcome::Found);
    assert_eq!(details.sources[1].fields, [TagField::Lyrics]);
    Ok(())
}

#[tokio::test]
async fn core_lookup_failure_has_a_safe_message_and_no_match_has_no_error() -> Result<()> {
    for (http, status, outcome, reason) in [
        (
            StatusCode::FORBIDDEN,
            ItemStatus::Failed,
            LookupOutcome::Failed,
            "provider_failed",
        ),
        (
            StatusCode::NOT_FOUND,
            ItemStatus::Skipped,
            LookupOutcome::NoMatch,
            "no_match",
        ),
    ] {
        let (result, details, _) = tag_with_assets(
            &["musicbrainz"],
            &[TagField::Lyrics],
            StatusCode::NOT_FOUND,
            StatusCode::NOT_FOUND,
            http,
        )
        .await?;
        assert_eq!(result.status, status);
        assert!(details.file_errors.is_empty());
        let source = &details.sources[0];
        assert_eq!(source.outcome, outcome);
        assert_eq!(source.reason.as_deref(), Some(reason));
        if status == ItemStatus::Failed {
            assert_eq!(source.errors.len(), 1);
            assert_eq!(source.errors[0].field, None);
            assert!(source.errors[0].message.contains("403"));
            assert!(!source.errors[0].message.contains("http://"));
            assert!(
                !source.errors[0]
                    .message
                    .contains("upstream private response")
            );
        } else {
            assert!(source.errors.is_empty());
        }
    }
    Ok(())
}

#[tokio::test]
async fn unreadable_and_complete_files_show_all_catalogs_were_not_queried() -> Result<()> {
    const LOCAL: &str = "http://127.0.0.1:1";
    for readable in [false, true] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = root.join("Song.wav");
        if readable {
            write_wav(&path, Some("Song"))?;
        } else {
            fs::write(&path, b"invalid WAV")?;
        }
        let (result, details) = run_tag(
            &root,
            Providers::with_endpoints(LOCAL, LOCAL, LOCAL)?.with_netease(LOCAL)?,
            &["musicbrainz", "netease"],
            &[TagField::Title],
        )
        .await?;
        assert_eq!(details.sources.len(), 2);
        assert!(details.sources.iter().all(|source| {
            source.outcome == LookupOutcome::NotQueried
                && source.fields.is_empty()
                && source.errors.is_empty()
        }));
        if readable {
            assert_eq!(result.status, ItemStatus::Unchanged);
            assert!(details.file_errors.is_empty());
            assert!(
                details
                    .sources
                    .iter()
                    .all(|source| { source.reason.as_deref() == Some("tags_already_complete") })
            );
        } else {
            assert_eq!(result.status, ItemStatus::Failed);
            assert_eq!(result.reason.as_deref(), Some("read_failed"));
            assert_eq!(details.file_errors.len(), 1);
            assert_eq!(details.file_errors[0].stage, FileErrorStage::Read);
            assert!(
                details.file_errors[0]
                    .message
                    .contains("unsupported music format")
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn verification_failure_keeps_the_delivered_fields_and_the_codec_error() -> Result<()> {
    let (result, details, _) = tag_with_assets(
        &["musicbrainz", "netease"],
        &[TagField::Date],
        StatusCode::NOT_FOUND,
        StatusCode::NOT_FOUND,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(result.status, ItemStatus::Failed);
    assert_eq!(result.reason.as_deref(), Some("tag_failed"));
    assert!(result.updated_fields.is_empty());
    assert_eq!(details.sources[0].outcome, LookupOutcome::Found);
    assert_eq!(details.sources[0].fields, [TagField::Date]);
    assert_eq!(details.sources[1].outcome, LookupOutcome::NotQueried);
    assert_eq!(details.file_errors.len(), 1);
    assert_eq!(details.file_errors[0].stage, FileErrorStage::Verify);
    let message = &details.file_errors[0].message;
    assert!(message.contains("invalid timestamp"), "{message}");
    Ok(())
}

#[tokio::test]
async fn staging_permission_failure_reports_the_write_error() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let (providers, server) = asset_fixture(
        StatusCode::OK,
        StatusCode::NOT_FOUND,
        StatusCode::OK,
        StatusCode::FORBIDDEN,
    )
    .await?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let directory = root.join("Protected");
    fs::create_dir(&directory)?;
    let path = directory.join("Song.wav");
    write_wav(&path, Some("Song"))?;
    let original = fs::read(&path)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555))?;
    let outcome = run_tag(&root, providers, &["musicbrainz"], &[TagField::Lyrics]).await;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755))?;
    server.abort();
    let (result, details) = outcome?;
    assert_eq!(result.status, ItemStatus::Failed);
    assert_eq!(result.reason.as_deref(), Some("tag_failed"));
    assert_eq!(details.sources[0].outcome, LookupOutcome::Found);
    assert_eq!(details.file_errors.len(), 1);
    let error = &details.file_errors[0];
    assert_eq!(error.stage, FileErrorStage::Write);
    assert!(
        error.message.contains("Protected/Song.wav"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("reserve tag staging file"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("Permission denied"),
        "{}",
        error.message
    );
    assert_eq!(fs::read(path)?, original);
    Ok(())
}

#[tokio::test]
async fn published_tag_replays_its_diagnostics_when_the_result_transaction_rolls_back() -> Result<()>
{
    let (providers, server) = asset_fixture(
        StatusCode::OK,
        StatusCode::NOT_FOUND,
        StatusCode::OK,
        StatusCode::FORBIDDEN,
    )
    .await?;
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = "Song.wav";
    write_wav(&root.join(path), Some("Song"))?;
    let url = format!("sqlite://{}", root.join("jobs.sqlite").display());
    let store = Store::connect(&url).await?;
    let mut db = SqliteConnection::connect(&url).await?;
    sqlx::query(
        "CREATE TRIGGER fail_tag_details BEFORE INSERT ON job_file_details
         BEGIN SELECT RAISE(ABORT, 'interrupt diagnostics commit'); END",
    )
    .execute(&mut db)
    .await?;
    let app = router(
        Application::start(root.clone(), store.clone(), providers),
        root.join("web"),
    );
    let (status, job) = request(
        &app,
        "POST",
        "/api/jobs",
        json!({"kind":"tag","tagging":{"catalogs":["musicbrainz"],"fields":["lyrics","artwork"]}}),
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let job: Job = serde_json::from_value(job)?;
    timeout(Duration::from_secs(15), async {
        while !store.deferred_file(&job.id, path).await? {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(
        audio::tagging::inspect_edit(&root, path)?
            .tags
            .lyrics
            .as_deref(),
        Some(LYRICS)
    );
    assert!(store.items(&job.id, 0, 1, None).await?.is_empty());
    let saved = store.file_intent(&job.id, path).await?.unwrap();
    let checkpoint: Value = serde_json::from_str(&saved)?;
    let saved_details: JobFileDetails = serde_json::from_value(checkpoint["details"].clone())?;
    assert_eq!(
        saved_details.sources[0].errors[0].field,
        Some(TagField::Artwork)
    );
    let wait_detail = async |cause: &str| {
        timeout(Duration::from_secs(15), async {
            loop {
                let (status, stats) = request(
                    &app,
                    "GET",
                    &format!("/api/jobs/{}/stats", job.id),
                    Value::Null,
                )
                .await?;
                assert_eq!(status, StatusCode::OK);
                let stats = serde_json::from_value::<JobStatistics>(stats)?;
                let visible = stats.work_waiting.iter().any(|waiting| {
                    waiting.reason == WorkWaitReason::Reconciling
                        && waiting.paths.iter().any(|sample| {
                            sample.path == path
                                && sample.diagnostic.as_ref().is_some_and(|error| {
                                    error.stage == FileErrorStage::Verify
                                        && error.message.contains(path)
                                        && error.message.contains(cause)
                                })
                        })
                });
                if visible {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?
    };
    wait_detail("interrupt diagnostics commit").await?;
    server.abort();
    let token = checkpoint["token"]
        .as_str()
        .context("checkpoint token missing")?;
    let staged = root.join(format!(".musicdrawer-{token}.tmp"));
    fs::write(&staged, b"foreign staging occupant")?;
    wait_detail("staging entry is not the displaced source").await?;
    assert!(store.items(&job.id, 0, 1, None).await?.is_empty());
    assert_eq!(
        store.file_intent(&job.id, path).await?.as_deref(),
        Some(saved.as_str())
    );
    assert_eq!(fs::read(&staged)?, b"foreign staging occupant");
    fs::remove_file(&staged)?;
    sqlx::query("DROP TRIGGER fail_tag_details")
        .execute(&mut db)
        .await?;
    assert_eq!(
        finish(&app, &job.id).await?.run_status.result,
        Some(RunResult::Succeeded)
    );
    let (result, details) = tag_result(&app, &job.id).await?;
    assert_eq!(result.status, ItemStatus::Updated);
    assert_eq!(result.updated_fields, [TagField::Lyrics]);
    assert_eq!(details, saved_details);
    assert!(store.file_intent(&job.id, path).await?.is_none());
    Ok(())
}
