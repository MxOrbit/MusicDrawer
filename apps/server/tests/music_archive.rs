#[path = "music_archive/albums.rs"]
mod albums;
#[path = "music_archive/deletion_preview.rs"]
mod deletion_preview;
#[path = "music_archive/dependencies.rs"]
mod dependencies;
#[path = "music_archive/disposition.rs"]
mod disposition;
#[path = "console_refactor/fixture.rs"]
mod fixture;
#[path = "music_archive/incremental.rs"]
mod incremental;
#[path = "music_archive/media.rs"]
mod media;
#[path = "music_archive/metadata.rs"]
mod metadata;
#[path = "music_archive/occupants.rs"]
mod occupants;
#[path = "music_archive/receipts.rs"]
mod receipts;
#[path = "music_archive/routing.rs"]
mod routing;
#[path = "music_archive/selection.rs"]
mod selection;

use std::fs;

use anyhow::{Context, Result};
use fixture::{Console, Library};
use musicdrawer::domain::{
    inventory::JobFile,
    jobs::{ItemStatus, Job, JobKind, JobStatus},
    stats::JobStatistics,
};
use serde_json::{Value, json};

fn library() -> Result<Library> {
    let library = Library::new()?;
    for directory in ["Inbox", "Albums", "Singles"] {
        fs::create_dir(library.root.join(directory))?;
    }
    Ok(library)
}

fn album_rule() -> Value {
    json!({
        "destination": "Albums",
        "directory_template": "{album}",
        "lookup_release_date": false
    })
}

fn archive(directory: &str, rules: Value) -> Value {
    json!({"kind":"archive_music", "directory":directory, "archive_music":rules})
}

fn selected(ids: &[String], rules: Value) -> Value {
    let mut request = archive("", rules);
    request["selection"] = json!({"mode":"files", "ids":ids});
    request
}

impl Console {
    async fn run(&self, request: Value) -> Result<Job> {
        self.run_with_status(request, JobStatus::Completed).await
    }

    async fn run_with_status(&self, request: Value, expected: JobStatus) -> Result<Job> {
        let job = self.submit(request).await?;
        let job = self.finished(&job, expected).await?;
        assert_eq!(job.kind, JobKind::ArchiveMusic);
        assert!(job.archive_music.is_some(), "{job:?}");
        let stats = self.stats(&job).await?;
        assert_eq!(stats.network_requests, 0, "{stats:?}");
        assert_eq!(stats.cache_hits, 0, "{stats:?}");
        Ok(job)
    }

    async fn stats(&self, job: &Job) -> Result<JobStatistics> {
        self.get(&format!("/api/jobs/{}/stats", job.id)).await
    }

    async fn rows(&self, job: &Job) -> Result<Vec<JobFile>> {
        self.items(job, &[("include_unchanged", "true"), ("limit", "200")])
            .await
    }

    async fn by_reason(&self, job: &Job, reason: &str) -> Result<Vec<JobFile>> {
        self.items(job, &[("include_unchanged", "true"), ("reason", reason)])
            .await
    }
}

fn result<'a>(rows: &'a [JobFile], path: &str) -> Result<&'a JobFile> {
    rows.iter()
        .find(|row| row.result.path == path)
        .with_context(|| format!("missing input {path} in {rows:?}"))
}

fn moved<'a>(rows: &'a [JobFile], path: &str) -> Result<&'a str> {
    let row = result(rows, path)?;
    assert_eq!(row.result.status, ItemStatus::Updated, "{row:?}");
    let current = row.current.as_ref().context("missing inventory output")?;
    assert_eq!(row.file_id.as_ref(), Some(&current.id), "{row:?}");
    assert_eq!(row.result.actual_path, current.path, "{row:?}");
    Ok(&row.result.actual_path)
}
