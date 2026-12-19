use std::{collections::BTreeMap, fs, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::{
    application::queued,
    domain::{
        diagnostics::FileErrorStage,
        inventory::{JobOutcome, JobOutcomeCount},
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, WorkflowStep},
    },
    infrastructure::{providers::Providers, storage::Store},
};

const WAV: &[u8] =
    b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
      data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";

async fn request(
    app: &Router,
    path: &str,
    body: Option<Value>,
    expected: StatusCode,
) -> Result<(Value, Option<String>)> {
    let request = match body {
        Some(body) => Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))?,
        None => Request::get(path).body(Body::empty())?,
    };
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    let snapshot = response
        .headers()
        .get("x-diagnostics-snapshot")
        .map(|header| header.to_str().map(str::to_owned))
        .transpose()?;
    let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
    ensure!(
        status == expected,
        "{path}: {status}: {}",
        String::from_utf8_lossy(&bytes)
    );
    Ok((serde_json::from_slice(&bytes)?, snapshot))
}

async fn scan(app: &Router, path: &str) -> Result<String> {
    let (scan, _) = request(
        app,
        "/api/library/scan-file",
        Some(json!({"path": path})),
        StatusCode::OK,
    )
    .await?;
    Ok(scan["file"]["id"]
        .as_str()
        .context("scan inventory ID")?
        .to_owned())
}

async fn source(store: &Store, root: &str, kind: JobKind, status: JobStatus) -> Result<Job> {
    let mut job = queued(kind, String::new())?;
    job.status = status;
    if kind == JobKind::ArchiveMusic {
        job.archive_music = Some(serde_json::from_value(json!({"tracks": {}}))?);
    }
    store.create_scoped(&job, root).await?;
    Ok(job)
}

async fn setup(base: &Path) -> Result<(Application, Router)> {
    let url = std::env::var("MUSICDRAWER_TEST_POSTGRES_URL")
        .unwrap_or_else(|_| format!("sqlite://{}", base.join("jobs.db").display()));
    let root = base.join("music");
    fs::create_dir(&root)?;
    let app = Application::start(root, Store::connect(&url).await?, Providers::new()?);
    let router = crate::http::router(app.clone(), base.join("assets"));
    Ok((app, router))
}

#[tokio::test]
async fn cleanup_diagnostics_resolve_a_legacy_recovery_record_from_the_database() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (app, http) = setup(&temp.path().canonicalize()?).await?;
    let root = app.inventory_root_key()?;
    let prior = source(
        &app.store,
        root,
        JobKind::ArchiveMusic,
        JobStatus::Interrupted,
    )
    .await?;
    let mut scan = queued(JobKind::CleanupScan, String::new())?;
    scan.status = JobStatus::Completed;
    scan.cleanup_scan = Some(Default::default());
    app.store.create_scoped(&scan, root).await?;

    let path = "Album \"Deluxe\"/CD1";
    let diagnostic = format!("Unresolved file changes at {path:?} from task {}", prior.id);
    let legacy = JobItem::failed(path.into(), "recovery_unavailable")
        .with_file_error(FileErrorStage::Verify, diagnostic.clone());
    assert!(
        serde_json::to_value(&legacy.details)?
            .get("recovery_sources")
            .is_none()
    );
    app.store.put_item(&scan.id, &legacy).await?;

    let (rows, _) = request(
        &http,
        &format!("/api/jobs/{}/diagnostics?outcomes=needs_review", scan.id),
        None,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(rows[0]["details"]["recovery_sources"], json!([prior.id]));
    assert_eq!(rows[0]["details"]["file_errors"][0]["message"], diagnostic);
    let (operation, _) = request(
        &http,
        &format!(
            "/api/jobs/{}/cleanup/recovery/{}?path=Album%20%22Deluxe%22%2FCD1",
            scan.id, prior.id
        ),
        None,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(operation["kind"], "task");
    assert_eq!(operation["job_id"], prior.id);
    let run = queued(JobKind::Workflow, String::new())?;
    let step = queued(JobKind::Scan, String::new())?;
    app.store
        .create_workflow(
            &run,
            root,
            &[WorkflowStep {
                key: "scan".into(),
                job: step.clone(),
                files: None,
            }],
        )
        .await?;
    let (operation, _) = request(
        &http,
        &format!(
            "/api/jobs/{}/cleanup/recovery/{}?path=Album",
            scan.id, step.id
        ),
        None,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(operation["job_id"], step.id);
    assert_eq!(
        operation["workflow_step"],
        json!({ "run_id": run.id, "ordinal": 1 })
    );
    app.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn t08_diagnostic_pages_and_bound_retry_use_the_same_results() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (app, http) = setup(&temp.path().canonicalize()?).await?;
    let store = &app.store;
    let root = app.inventory_root_key()?;
    let mut ids = BTreeMap::new();
    for path in [
        "blocked.wav",
        "cause.wav",
        "review.wav",
        "success.wav",
        "intent.wav",
    ] {
        fs::write(app.root.join(path), WAV)?;
        ids.insert(path, scan(&http, path).await?);
    }

    let archive = source(
        store,
        root,
        JobKind::ArchiveMusic,
        JobStatus::PartiallyFailed,
    )
    .await?;
    let mut blocked = JobItem::failed("blocked.wav".into(), "archive_dependency_failed")
        .with_file_error(
            FileErrorStage::Plan,
            "Archive comparison was withheld".into(),
        );
    blocked.status = ItemStatus::Skipped;
    blocked
        .details
        .as_mut()
        .unwrap()
        .archive_blocked_by
        .push("cause.wav".into());
    let failed = JobItem::failed("cause.wav".into(), "lyrics_conflict").with_file_error(
        FileErrorStage::Read,
        "Two lyrics have different contents".into(),
    );
    let review = JobItem::failed("review.wav".into(), "recovery_unavailable").with_file_error(
        FileErrorStage::Verify,
        "Saved file identity is unverified".into(),
    );
    let mut success = JobItem::failed("success.wav".into(), "tagged");
    success.status = ItemStatus::Updated;
    let pending = JobItem::failed("intent.wav".into(), "read_failed");
    for item in [&blocked, &failed, &review, &success, &pending] {
        store
            .put_file_item(&archive.id, Some(&ids[item.path.as_str()]), item)
            .await?;
    }
    store.save_intent(&archive.id, &pending.path, "{}").await?;

    let base = format!("/api/jobs/{}", archive.id);
    let outcome_filter = "outcomes=blocked,needs_review";
    let (page_one, snapshot) = request(
        &http,
        &format!("{base}/diagnostics?{outcome_filter}&limit=1"),
        None,
        StatusCode::OK,
    )
    .await?;
    let (page_two, snapshot_two) = request(
        &http,
        &format!("{base}/diagnostics?{outcome_filter}&limit=1&offset=1"),
        None,
        StatusCode::OK,
    )
    .await?;
    assert!(snapshot.is_some());
    assert_eq!(snapshot, snapshot_two);
    let [blocked_row]: [JobDiagnostic; 1] = serde_json::from_value(page_one)?;
    let [review_row]: [JobDiagnostic; 1] = serde_json::from_value(page_two)?;
    assert_eq!(blocked_row.file.result.outcome, JobOutcome::Blocked);
    assert_eq!(review_row.file.result.outcome, JobOutcome::NeedsReview);
    assert_eq!(
        review_row.details.file_errors[0].stage,
        FileErrorStage::Verify
    );
    let [cause] = blocked_row.details.archive_root_causes.as_slice() else {
        anyhow::bail!("expected one archive root cause");
    };
    assert_eq!(cause.file_id.as_deref(), Some(ids["cause.wav"].as_str()));
    let details_path = format!("{base}/items/{}/details", blocked_row.file.id);
    let (details, _) = request(&http, &details_path, None, StatusCode::OK).await?;
    assert_eq!(details, serde_json::to_value(&blocked_row.details)?);
    let cause_path = format!(
        "{base}/items/{}/details",
        cause.row_id.as_deref().context("cause row ID")?
    );
    let (cause_details, _) = request(&http, &cause_path, None, StatusCode::OK).await?;
    assert_eq!(cause_details["file_errors"][0]["stage"], "read");
    let (items, _) = request(
        &http,
        &format!("{base}/items?{outcome_filter}"),
        None,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(items, json!([blocked_row.file, review_row.file]));
    let (selection, _) = request(
        &http,
        &format!("{base}/selection"),
        Some(json!({"outcomes":"blocked,needs_review"})),
        StatusCode::OK,
    )
    .await?;
    assert_eq!(
        selection["ids"],
        json!([ids["blocked.wav"], ids["review.wav"]])
    );
    let (counts, _) = request(&http, &format!("{base}/outcomes"), None, StatusCode::OK).await?;
    let counts: Vec<JobOutcomeCount> = serde_json::from_value(counts)?;
    for outcome in [JobOutcome::Blocked, JobOutcome::NeedsReview] {
        assert_eq!(
            counts
                .iter()
                .find(|count| count.outcome == outcome)
                .unwrap()
                .count,
            1
        );
    }
    assert_eq!(store.snapshot(&archive.id).await?.unwrap().failed, 3);

    let retry_path = format!("{base}/retry-selection");
    let selected = json!({"ids":[ids["cause.wav"], ids["blocked.wav"]]});
    let (approved, _) = request(&http, &retry_path, Some(selected.clone()), StatusCode::OK).await?;
    assert_eq!(approved, selected);
    for ineligible in [
        vec![&ids["blocked.wav"]],
        vec![&ids["review.wav"]],
        vec![&ids["intent.wav"]],
        vec![&ids["cause.wav"], &ids["success.wav"]],
    ] {
        let (error, _) = request(
            &http,
            &retry_path,
            Some(json!({"ids":ineligible})),
            StatusCode::CONFLICT,
        )
        .await?;
        assert_eq!(error["code"], "selection_changed");
    }
    for malformed in [
        json!({"ids":[]}),
        json!({"ids":[ids["cause.wav"], ids["cause.wav"]]}),
        json!({"ids":["invalid"]}),
    ] {
        let (error, _) =
            request(&http, &retry_path, Some(malformed), StatusCode::BAD_REQUEST).await?;
        assert_eq!(error["code"], "invalid_selection");
    }
    let foreign = source(store, "foreign-root", JobKind::Tag, JobStatus::Failed).await?;
    request(
        &http,
        &format!("/api/jobs/{}/retry-selection", foreign.id),
        Some(selected.clone()),
        StatusCode::NOT_FOUND,
    )
    .await?;
    let unsupported = source(store, root, JobKind::Scan, JobStatus::Failed).await?;
    request(
        &http,
        &format!("/api/jobs/{}/retry-selection", unsupported.id),
        Some(selected),
        StatusCode::CONFLICT,
    )
    .await?;

    let duplicates = source(store, root, JobKind::FindDuplicates, JobStatus::Failed).await?;
    store
        .put_file_item(&duplicates.id, Some(&ids["cause.wav"]), &failed)
        .await?;
    let check_duplicates = format!("/api/jobs/{}/retry-selection", duplicates.id);
    request(
        &http,
        &check_duplicates,
        Some(json!({"ids":[ids["cause.wav"]]})),
        StatusCode::OK,
    )
    .await?;
    let retry = json!({"mode":"retry_items", "job_id":duplicates.id, "ids":[ids["cause.wav"]]});
    request(
        &http,
        "/api/jobs",
        Some(json!({"kind":"tag","selection":retry})),
        StatusCode::CONFLICT,
    )
    .await?;
    request(
        &http,
        "/api/jobs",
        Some(json!({"kind":"find_duplicates","directory":"other","selection":retry})),
        StatusCode::BAD_REQUEST,
    )
    .await?;
    let (new_job, _) = request(
        &http,
        "/api/jobs",
        Some(
            json!({"kind":"find_duplicates","duplicates":{"include_weak":false},
                "selection":retry,"remember_configuration":true}),
        ),
        StatusCode::ACCEPTED,
    )
    .await?;
    assert!(
        store
            .manual_job_config(root, JobKind::FindDuplicates, "")
            .await?
            .is_none()
    );
    let new_id = new_job["id"].as_str().context("new job")?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !store
            .snapshot(new_id)
            .await?
            .context("queued retry")?
            .status
            .is_terminal()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    let new_files = store
        .job_files(
            root,
            new_id,
            &crate::domain::inventory::FileFilter {
                include_normal: true,
                ..Default::default()
            },
            0,
            10,
        )
        .await?;
    assert_eq!(new_files.len(), 1);
    assert_eq!(
        new_files[0].file_id.as_deref(),
        Some(ids["cause.wav"].as_str())
    );

    let changed = review
        .clone()
        .with_file_error(FileErrorStage::Verify, "More evidence".into());
    store
        .put_file_item(&archive.id, Some(&ids["review.wav"]), &changed)
        .await?;
    let (_, changed_details_snapshot) = request(
        &http,
        &format!("{base}/diagnostics?offset=99"),
        None,
        StatusCode::OK,
    )
    .await?;
    assert_ne!(changed_details_snapshot, snapshot);
    fs::write(app.root.join("replacement.wav"), WAV)?;
    fs::rename(app.root.join("replacement.wav"), app.root.join("cause.wav"))?;
    let replacement = scan(&http, "cause.wav").await?;
    assert_ne!(replacement, ids["cause.wav"]);
    let (_, changed_inventory_snapshot) =
        request(&http, &format!("{base}/diagnostics"), None, StatusCode::OK).await?;
    assert_ne!(changed_inventory_snapshot, changed_details_snapshot);
    request(
        &http,
        "/api/jobs",
        Some(json!({"kind":"find_duplicates","selection":retry})),
        StatusCode::CONFLICT,
    )
    .await?;
    request(
        &http,
        &check_duplicates,
        Some(json!({"ids":[replacement]})),
        StatusCode::CONFLICT,
    )
    .await?;
    app.shutdown().await;
    Ok(())
}
