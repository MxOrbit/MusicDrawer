use std::{
    fs::{self, File},
    future::Future,
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use musicdrawer::domain::jobs::{RunResult, RunState, RunStatus};
use musicdrawer::{
    application::Application,
    domain::{
        cleanup::CleanupCandidate,
        inventory::{InventoryChange, JobFile},
        jobs::{CancelPreview, Job, JobKind, JobStatus, JobTrigger},
        organization::ArchiveMode,
        sources::{Source, StepMode, Trigger},
        stats::JobStatistics,
    },
    http::router,
    infrastructure::{providers::Providers, storage::Store},
};
use reqwest::{Client, Method, StatusCode};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

use super::{
    OFFLINE, archive_step, in_place_archive, inline_step, item_paths, plan, run_path, scan_step,
    source_config, tag_step, write_wav,
};

#[derive(Debug, Deserialize)]
struct Listener {
    source_id: String,
    directory: String,
    enabled: bool,
    incident: Option<Value>,
    current: Option<Batch>,
    backlog: i64,
    latest: Option<Batch>,
    visible_until: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct Batch {
    job: Job,
    scan_id: Option<String>,
    input_count: i64,
    ended_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct Workflow {
    steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
struct Step {
    key: String,
    job: Job,
    attempts: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct QueueRow {
    job_id: String,
    listener_source_id: Option<String>,
    state: RunState,
    file_waiting: i64,
}

struct Fixture {
    root: PathBuf,
    client: Client,
    url: String,
    server: JoinHandle<()>,
    _temp: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("music");
        fs::create_dir_all(root.join("Inbox"))?;
        let store = Store::connect(&format!(
            "sqlite://{}?mode=rwc",
            base.join("listener.sqlite").display()
        ))
        .await?;
        let providers = Providers::with_endpoints(OFFLINE, OFFLINE, OFFLINE)?
            .with_qqmusic(OFFLINE)?
            .with_netease(OFFLINE)?
            .with_kugou(OFFLINE)?
            .with_migu(OFFLINE)?
            .with_kuwo(OFFLINE)?;
        let service = router(
            Application::start(root.clone(), store, providers),
            base.join("web"),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("bind listener test HTTP server to 127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()?;
        let server = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
        Ok(Self {
            root,
            client,
            url,
            server,
            _temp: temp,
        })
    }

    fn wav(&self, relative: &str, title: &str) -> Result<()> {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().context("fixture audio parent")?)?;
        write_wav(&path, Some(title))
    }

    fn lock(&self, relative: &str) -> Result<File> {
        let file = File::open(self.root.join(relative))?;
        flock(&file, FlockOperation::NonBlockingLockExclusive)?;
        Ok(file)
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Value,
        expected: StatusCode,
    ) -> Result<T> {
        let mut request = self
            .client
            .request(method.clone(), format!("{}{path}", self.url));
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("{method} {path}"))?;
        let status = response.status();
        let bytes = response.bytes().await?;
        ensure!(
            status == expected,
            "{method} {path}: {status} {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).with_context(|| format!("{method} {path}"))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request(Method::GET, path, Value::Null, StatusCode::OK)
            .await
    }

    async fn source(&self, config: Value) -> Result<Source> {
        self.request(Method::POST, "/api/sources", config, StatusCode::CREATED)
            .await
    }

    async fn update(&self, source: &Source, config: Value) -> Result<Source> {
        self.request(
            Method::PUT,
            &format!("/api/sources/{}", source.id),
            json!({"revision": source.revision, "config": config}),
            StatusCode::OK,
        )
        .await
    }

    async fn scan(&self, directory: &str) -> Result<Job> {
        let job: Job = self
            .request(
                Method::POST,
                "/api/jobs",
                json!({"kind":"scan", "directory":directory}),
                StatusCode::ACCEPTED,
            )
            .await?;
        self.finish(&job.id, JobStatus::Completed).await
    }

    async fn finish(&self, id: &str, status: JobStatus) -> Result<Job> {
        let path = format!("/api/jobs/{id}");
        let job: Job = eventually(&format!("job {id} to finish"), || async {
            let job: Job = self.get(&path).await?;
            Ok(job.run_status.state.is_terminal().then_some(job))
        })
        .await?;
        let expected_run = RunStatus::from(status);
        assert_eq!(job.run_status.state, expected_run.state, "{job:?}");
        if status != JobStatus::Cancelled {
            assert_eq!(job.run_status.result, expected_run.result, "{job:?}");
        }
        Ok(job)
    }

    async fn listener(&self, source: &Source) -> Result<Listener> {
        let rows: Vec<Listener> = self.get("/api/listeners").await?;
        let [row]: [Listener; 1] = rows.try_into().map_err(|rows: Vec<Listener>| {
            anyhow::anyhow!("expected one listener, got {rows:?}")
        })?;
        assert_eq!(row.source_id, source.id);
        assert_eq!(row.directory, source.config.directory);
        Ok(row)
    }

    async fn batches(&self, source: &Source, offset: u32, limit: u32) -> Result<Vec<Batch>> {
        self.get(&format!(
            "/api/listeners/{}/batches?offset={offset}&limit={limit}",
            source.id
        ))
        .await
    }

    async fn finished_batches(&self, source: &Source, count: usize) -> Result<Vec<Batch>> {
        eventually(&format!("{count} completed listener batches"), || async {
            let rows = self.batches(source, 0, 100).await?;
            assert!(rows.len() <= count, "unexpected listener batches: {rows:?}");
            for row in &rows {
                if row.job.run_status.state.is_terminal() {
                    assert_eq!(
                        row.job.run_status.result,
                        Some(RunResult::Succeeded),
                        "{row:?}"
                    );
                }
            }
            let finished = rows.iter().all(|row| {
                row.job.run_status.result == Some(RunResult::Succeeded) && row.ended_at.is_some()
            });
            Ok((rows.len() == count && finished).then_some(rows))
        })
        .await
    }

    async fn waiting_batch(&self, source: &Source) -> Result<QueueRow> {
        eventually("listener batch to wait on the held WAV", || async {
            let rows: Vec<QueueRow> = self.get("/api/queue").await?;
            let mut projected = rows
                .into_iter()
                .filter(|row| row.listener_source_id.as_deref() == Some(source.id.as_str()));
            let row = projected.next();
            assert!(
                projected.next().is_none(),
                "duplicate listener queue entries"
            );
            Ok(row.filter(|row| {
                matches!(row.state, RunState::Running | RunState::Waiting) && row.file_waiting > 0
            }))
        })
        .await
    }

    async fn workflow(&self, id: &str) -> Result<Workflow> {
        self.get(&format!("/api/jobs/{id}/workflow")).await
    }

    async fn items(&self, job: &Job) -> Result<Vec<JobFile>> {
        self.get(&format!(
            "/api/jobs/{}/items?include_unchanged=true&limit=100",
            job.id
        ))
        .await
    }

    async fn assert_history(&self, expected: &[&Job]) -> Result<()> {
        let jobs: Vec<Job> = self.get("/api/jobs?limit=100").await?;
        let mut actual: Vec<_> = jobs.iter().map(|job| job.id.as_str()).collect();
        let mut expected: Vec<_> = expected.iter().map(|job| job.id.as_str()).collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{jobs:?}");
        Ok(())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn eventually<T, F>(description: &str, mut poll: impl FnMut() -> F) -> Result<T>
where
    F: Future<Output = Result<Option<T>>>,
{
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(value) = poll().await? {
                return Ok(value);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .with_context(|| format!("timed out waiting for {description}"))?
}

fn scan_added(id: &str, enabled: bool) -> Value {
    json!({"id": id, "enabled": enabled, "event": "scan_added"})
}

fn event_plan<const N: usize>(id: &str, steps: [Value; N]) -> Value {
    json!({"id": id, "name": id, "steps": &steps[..], "triggers": [scan_added("added", true)]})
}

fn assert_batch(batch: &Batch, source: &Source, scan: &Job, plan: &str, trigger: &str, count: i64) {
    let origin = batch.job.origin.as_ref().expect("listener origin");
    assert_eq!(batch.job.trigger, JobTrigger::Automatic);
    assert_eq!(origin.trigger, Trigger::ScanAdded);
    assert_eq!(origin.source_id, source.id);
    assert_eq!(origin.plan_id, plan);
    assert_eq!(origin.trigger_id, trigger);
    assert!(origin.schedule.is_none());
    assert!(origin.tick.is_none());
    assert_eq!(batch.scan_id.as_deref(), Some(scan.id.as_str()));
    assert_eq!(batch.input_count, count);
}

fn sorted_paths(rows: &[JobFile]) -> Vec<&str> {
    let mut paths = item_paths(rows);
    paths.sort_unstable();
    paths
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "requires access to macOS FSEvents")]
async fn file_markers_share_a_plan_with_scans_and_keep_overlapping_runs() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.wav("Inbox/Album/Disc/track.wav", "Existing")?;
    fixture.wav("Inbox/Album/.cache/protected.wav", "Ignored")?;
    fixture.wav("Inbox/Other/other.wav", "Unrelated")?;
    let mut mixed = plan("mixed", [scan_step()]);
    let triggers = mixed["triggers"].as_array_mut().unwrap();
    triggers.push(scan_added("first-import", true));
    for (id, pattern, scope) in [
        ("marker", "*.done", "tree"),
        ("track", "wav", "unit"),
        ("fallback", "*", "source"),
    ] {
        triggers.push(json!({"id":id,"files":{
            "scope":scope,
            "groups":[{"events":["created","modified","moved"], "include":[pattern]}]
        }}));
    }
    let mut config = source_config("Inbox", 0, [mixed]);
    config["ignore"] = json!(["**/.cache/**"]);
    config["quiet"] = json!({"seconds":1});
    let source = fixture.source(config).await?;
    fixture.wav("Inbox/Album/Disc/new.wav", "New")?;
    fs::write(fixture.root.join("Inbox/Album/download.done"), "OK")?;
    let batches = fixture.finished_batches(&source, 2).await?;
    for batch in &batches {
        let origin = batch.job.origin.as_ref().unwrap();
        assert_eq!(origin.trigger, Trigger::Filesystem);
        assert!(batch.scan_id.is_none());
        let event = origin.file_event.as_ref().unwrap();
        assert!(event.first_at <= event.last_at);
        assert_eq!(event.count, batch.input_count as u64);
        let rows = fixture.items(&batch.job).await?;
        match origin.trigger_id.as_str() {
            "marker" => assert_eq!(
                sorted_paths(&rows),
                ["Inbox/Album/Disc/new.wav", "Inbox/Album/Disc/track.wav"]
            ),
            "track" => assert_eq!(sorted_paths(&rows), ["Inbox/Album/Disc/new.wav"]),
            _ => panic!("unexpected match {origin:?}"),
        }
    }
    assert_ne!(
        batches[0].job.origin.as_ref().unwrap().trigger_id,
        batches[1].job.origin.as_ref().unwrap().trigger_id
    );
    fixture.assert_history(&[]).await?;
    let manual = fixture.scan("Inbox/Other").await?;
    let batches = fixture.finished_batches(&source, 3).await?;
    assert_batch(&batches[0], &source, &manual, "mixed", "first-import", 1);
    Ok(())
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "requires access to macOS FSEvents")]
async fn file_batches_use_the_verified_spelling_after_a_folder_refresh() -> Result<()> {
    let fixture = Fixture::new().await?;
    let mut scan = plan("scan", [scan_step()]);
    scan["triggers"] = json!([{"id":"files","files":{
        "scope":"unit",
        "groups":[{"events":["created","modified","moved"],"include":["wav"]}]
    }}]);
    let mut config = source_config("Inbox", 0, [scan]);
    config["quiet"] = json!({"seconds":1});
    let source = fixture.source(config.clone()).await?;
    let alternate = fixture.root.join("INBOX");
    let directory = if alternate.is_dir() {
        fs::rename(fixture.root.join("Inbox"), &alternate)?;
        "INBOX"
    } else {
        fs::create_dir(&alternate)?;
        fixture.wav("INBOX/unrelated.wav", "Other")?;
        "Inbox"
    };
    let source = fixture.update(&source, config).await?;
    for count in 1..=2 {
        let path = format!("{directory}/track-{count}.wav");
        fixture.wav(&path, "Current")?;
        let batches = fixture.finished_batches(&source, count).await?;
        let job = &batches[0].job;
        assert_eq!(job.directory, directory);
        assert_eq!(sorted_paths(&fixture.items(job).await?), [path.as_str()]);
    }
    Ok(())
}

#[tokio::test]
async fn refreshing_one_file_preserves_its_first_directory_scan_event() -> Result<()> {
    let fixture = Fixture::new().await?;
    let source = fixture
        .source(source_config(
            "Inbox",
            0,
            [event_plan("scan", [scan_step()])],
        ))
        .await?;
    fixture.wav("Inbox/quick.wav", "Quick")?;
    for expected in ["discovered", "unchanged"] {
        let response: Value = fixture
            .request(
                Method::POST,
                "/api/library/scan-file",
                json!({"path":"Inbox/quick.wav"}),
                StatusCode::OK,
            )
            .await?;
        assert_eq!(response["change"], expected);
    }
    let scan = fixture.scan("Inbox").await?;
    let batches = fixture.finished_batches(&source, 1).await?;
    assert_batch(&batches[0], &source, &scan, "scan", "added", 1);
    fixture.scan("Inbox").await?;
    assert_eq!(fixture.batches(&source, 0, 10).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn archives_only_the_fifteen_first_imports_and_ignores_a_repeat_scan() -> Result<()> {
    let fixture = Fixture::new().await?;
    for index in 0..5 {
        fixture.wav(
            &format!("Inbox/raw-{index:02}.wav"),
            &format!("Song {index:02}"),
        )?;
    }
    let baseline = fixture.scan("Inbox").await?;
    let archive = archive_step("archive", in_place_archive("{title}"), "full");
    let source = fixture
        .source(source_config(
            "Inbox",
            0,
            [event_plan("organize", [archive])],
        ))
        .await?;
    for index in 5..20 {
        fixture.wav(
            &format!("Inbox/raw-{index:02}.wav"),
            &format!("Song {index:02}"),
        )?;
    }

    let idle = fixture.listener(&source).await?;
    assert!(idle.enabled);
    assert!(idle.incident.is_none());
    assert!(idle.current.is_none());
    assert_eq!(idle.backlog, 0);
    assert!(idle.latest.is_none());
    assert!(idle.visible_until.is_none());
    assert!(fixture.batches(&source, 0, 100).await?.is_empty());
    assert!(fixture.get::<Vec<QueueRow>>("/api/queue").await?.is_empty());

    let scan = fixture.scan("Inbox").await?;
    let observed = fixture.items(&scan).await?;
    assert_eq!(observed.len(), 20);
    let imports: Vec<_> = observed
        .into_iter()
        .filter(|row| row.result.observation == Some(InventoryChange::Discovered))
        .collect();
    assert_eq!(imports.len(), 15);

    let batches = fixture.finished_batches(&source, 1).await?;
    let batch = &batches[0];
    assert_batch(batch, &source, &scan, "organize", "added", 15);
    let archive = &batch.job;
    assert_eq!(archive.kind, JobKind::ArchiveMusic);
    assert_eq!(
        archive.origin.as_ref().context("archive origin")?.mode,
        StepMode::Database
    );
    assert_eq!(
        archive
            .archive_music
            .as_ref()
            .context("archive options")?
            .mode,
        ArchiveMode::Database
    );
    let archived = fixture.items(archive).await?;
    assert_eq!(sorted_paths(&archived), sorted_paths(&imports));
    assert_eq!(archive.updated, 15);
    for index in 0..20 {
        assert_eq!(
            fixture
                .root
                .join(format!("Inbox/raw-{index:02}.wav"))
                .is_file(),
            index < 5
        );
        assert_eq!(
            fixture
                .root
                .join(format!("Inbox/Song {index:02}.wav"))
                .is_file(),
            index >= 5
        );
    }

    let stats: JobStatistics = fixture
        .get(&format!("/api/jobs/{}/stats", batch.job.id))
        .await?;
    let ended = batch.ended_at.context("archive batch end time")?;
    assert_eq!(stats.finished_at, Some(ended));
    let completed = fixture.listener(&source).await?;
    assert!(completed.current.is_none());
    let latest = completed.latest.context("latest archive batch")?;
    assert_eq!(latest.job.id, batch.job.id);
    assert_eq!(latest.ended_at, Some(ended));
    assert_eq!(completed.visible_until, Some(ended + 300_000));

    let repeat = fixture.scan("Inbox").await?;
    let rows = fixture.items(&repeat).await?;
    assert_eq!(rows.len(), 20);
    assert!(
        rows.iter()
            .all(|row| row.result.observation == Some(InventoryChange::Unchanged)),
        "{rows:?}"
    );
    let repeated = fixture.batches(&source, 0, 100).await?;
    assert_eq!(repeated.len(), 1);
    assert_eq!(repeated[0].job.id, batch.job.id);
    assert_eq!(
        fixture.listener(&source).await?.visible_until,
        completed.visible_until
    );
    fixture.assert_history(&[&baseline, &scan, &repeat]).await
}

#[tokio::test]
async fn run_now_and_a_real_schedule_tick_each_publish_a_scan_batch() -> Result<()> {
    let fixture = Fixture::new().await?;
    let tag = event_plan("tag", [tag_step("tag", &["title"], "whole_directory")]);
    let timer = plan("scan", [scan_step()]);
    let mut config = source_config("Inbox", 0, [tag, timer]);
    let source = fixture.source(config.clone()).await?;
    let first = "Inbox/manual.wav";
    fixture.wav(first, "Manual")?;
    let immediate: Job = fixture
        .request(
            Method::POST,
            &run_path(&source, "scan", "daily"),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    let immediate = fixture.finish(&immediate.id, JobStatus::Completed).await?;
    let origin = immediate.origin.as_ref().context("run-now origin")?;
    assert_eq!(origin.trigger, Trigger::Manual);
    assert!(origin.tick.is_none());
    let batches = fixture.finished_batches(&source, 1).await?;
    assert_batch(&batches[0], &source, &immediate, "tag", "added", 1);
    assert_eq!(
        sorted_paths(&fixture.items(&batches[0].job).await?),
        [first]
    );

    let second = "Inbox/timer.wav";
    fixture.wav(second, "Timer")?;
    let anchor = jiff::Timestamp::now().as_millisecond() + 3_000;
    config["plans"][1]["triggers"][0]["schedule"] = json!({
        "kind":"interval", "minutes":60, "anchor_ms":anchor, "timezone":"UTC",
    });
    let source = fixture.update(&source, config).await?;
    let scheduled = eventually("the scheduled scan", || async {
        let jobs: Vec<Job> = fixture.get("/api/jobs?limit=100").await?;
        Ok(jobs.into_iter().find(|job| {
            job.origin
                .as_ref()
                .is_some_and(|origin| origin.trigger == Trigger::Schedule)
        }))
    })
    .await?;
    let scheduled = fixture.finish(&scheduled.id, JobStatus::Completed).await?;
    let origin = scheduled.origin.as_ref().context("scheduled scan origin")?;
    assert_eq!(origin.source_id, source.id);
    assert_eq!(origin.trigger_id, "daily");
    assert_eq!(origin.tick, Some(anchor));

    fixture.finished_batches(&source, 2).await?;
    let recent = fixture.batches(&source, 0, 1).await?;
    let previous = fixture.batches(&source, 1, 1).await?;
    assert_eq!((recent.len(), previous.len()), (1, 1));
    assert_batch(&recent[0], &source, &scheduled, "tag", "added", 1);
    assert_eq!(previous[0].job.id, batches[0].job.id);
    assert!(fixture.batches(&source, 2, 1).await?.is_empty());
    assert_eq!(
        sorted_paths(&fixture.items(&recent[0].job).await?),
        [second]
    );
    fixture.assert_history(&[&immediate, &scheduled]).await
}

#[tokio::test]
async fn first_enabled_trigger_wins_per_plan_and_cleanup_scans_the_directory() -> Result<()> {
    let fixture = Fixture::new().await?;
    let cleanup = inline_step(
        "cleanup",
        json!({"kind":"cleanup_scan","cleanup_scan":{"categories":["empty_directory"]}}),
        "whole_directory",
    );
    let mut index = event_plan("inspect", [cleanup]);
    index["triggers"] = json!([
        scan_added("disabled", false),
        scan_added("z-first", true),
        scan_added("a-fallback", true),
    ]);
    let tag = event_plan("tag", [tag_step("tag", &["title"], "whole_directory")]);
    let mut config = source_config("Inbox", 0, [index, tag]);
    config["ignore"] = json!(["Ignored/**"]);
    let source = fixture.source(config).await?;
    let wanted = "Inbox/Incoming/visible.wav";
    let ignored = "Inbox/Ignored/invisible.wav";
    fixture.wav(wanted, "Visible")?;
    fixture.wav(ignored, "Invisible")?;
    let empty = "Inbox/Empty";
    fs::create_dir(fixture.root.join(empty))?;
    fs::create_dir(fixture.root.join("Inbox/Ignored/Empty"))?;

    // A standalone scan has its own scope. Both discoveries reach the listener's filter.
    let scan = fixture.scan("Inbox").await?;
    assert_eq!(
        sorted_paths(&fixture.items(&scan).await?),
        [ignored, wanted]
    );
    let batches = fixture.finished_batches(&source, 2).await?;
    let inspect = batches
        .iter()
        .find(|batch| {
            batch
                .job
                .origin
                .as_ref()
                .is_some_and(|origin| origin.plan_id == "inspect")
        })
        .context("cleanup batch missing")?;
    let tag = batches
        .iter()
        .find(|batch| {
            batch
                .job
                .origin
                .as_ref()
                .is_some_and(|origin| origin.plan_id == "tag")
        })
        .context("tag batch missing")?;
    assert_batch(inspect, &source, &scan, "inspect", "z-first", 1);
    assert_batch(tag, &source, &scan, "tag", "added", 1);

    #[derive(Deserialize)]
    struct CleanupPage {
        items: Vec<CleanupCandidate>,
    }
    let cleanup = &inspect.job;
    assert_eq!(cleanup.kind, JobKind::CleanupScan);
    assert_eq!(cleanup.directory, "Inbox");
    let page: CleanupPage = fixture
        .get(&format!("/api/jobs/{}/cleanup/candidates", cleanup.id))
        .await?;
    let paths: Vec<_> = page
        .items
        .iter()
        .map(|item| item.entry.path.as_str())
        .collect();
    assert_eq!(paths, [empty]);
    assert_eq!(sorted_paths(&fixture.items(&tag.job).await?), [wanted]);
    let listener = fixture.listener(&source).await?;
    assert!(listener.current.is_none());
    assert_eq!(listener.backlog, 0);
    fixture.assert_history(&[&scan]).await
}

#[tokio::test]
async fn batch_scan_expands_later_tag_and_archive_steps_without_publishing_again() -> Result<()> {
    let fixture = Fixture::new().await?;
    let old = "Inbox/old.wav";
    fixture.wav(old, "Old")?;
    let baseline = fixture.scan("Inbox").await?;
    let source = fixture
        .source(source_config(
            "Inbox",
            0,
            [event_plan(
                "organize",
                [
                    scan_step(),
                    tag_step("tag", &["title"], "whole_directory"),
                    archive_step("archive", in_place_archive("{title}"), "full"),
                ],
            )],
        ))
        .await?;
    let late = "Inbox/Extra/extra.wav";
    let arriving = "Inbox/Incoming/input.wav";
    fixture.wav(arriving, "Arrival")?;
    fixture.wav(late, "Extra Track")?;

    let scan = fixture.scan("Inbox/Incoming").await?;
    assert_eq!(sorted_paths(&fixture.items(&scan).await?), [arriving]);
    let batches = fixture.finished_batches(&source, 1).await?;
    let batch = &batches[0];
    assert_batch(batch, &source, &scan, "organize", "added", 1);
    let detail = fixture.workflow(&batch.job.id).await?;
    assert_eq!(
        detail
            .steps
            .iter()
            .map(|step| (step.key.as_str(), step.job.kind))
            .collect::<Vec<_>>(),
        [
            ("scan", JobKind::Scan),
            ("tag", JobKind::Tag),
            ("archive", JobKind::ArchiveMusic)
        ]
    );
    for step in &detail.steps {
        assert_eq!(
            step.job.run_status.result,
            Some(RunResult::Succeeded),
            "{step:?}"
        );
        assert_eq!(step.attempts.len(), 1, "{step:?}");
    }
    let scanned = fixture.items(&detail.steps[0].job).await?;
    assert_eq!(sorted_paths(&scanned), [late, arriving, old]);
    assert!(scanned.iter().any(|row| {
        row.result.path == late && row.result.observation == Some(InventoryChange::Discovered)
    }));
    for step in &detail.steps[1..] {
        assert_eq!(
            sorted_paths(&fixture.items(&step.job).await?),
            [late, arriving]
        );
    }
    assert!(fixture.root.join(old).is_file());
    assert!(fixture.root.join("Inbox/Incoming/Arrival.wav").is_file());
    assert!(fixture.root.join("Inbox/Extra/Extra Track.wav").is_file());

    let repeat = fixture.scan("Inbox").await?;
    let history = fixture.batches(&source, 0, 100).await?;
    assert_eq!(history.len(), 1, "{history:?}");
    assert_eq!(history[0].job.id, batch.job.id);
    fixture.assert_history(&[&baseline, &scan, &repeat]).await
}

#[tokio::test]
async fn pause_preserves_the_queued_archive_settings_and_resume_only_accepts_new_imports()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let mut config = source_config(
        "Inbox",
        0,
        [event_plan(
            "organize",
            [
                scan_step(),
                archive_step("archive", in_place_archive("Before {title}"), "full"),
            ],
        )],
    );
    let source = fixture.source(config.clone()).await?;
    fixture.wav("Inbox/Incoming/first.wav", "First")?;
    let held = "Inbox/Held/hold.wav";
    fixture.wav(held, "Held")?;
    let lock = fixture.lock(held)?;
    let scan = fixture.scan("Inbox/Incoming").await?;
    let running = fixture.waiting_batch(&source).await?;
    let active = fixture.listener(&source).await?;
    let current = active.current.context("active scan batch")?;
    assert_eq!(current.job.id, running.job_id);
    assert!(current.ended_at.is_none());
    assert_batch(&current, &source, &scan, "organize", "added", 1);
    let detail = eventually("the listener scan waits for its locked file", || async {
        let detail = fixture.workflow(&running.job_id).await?;
        Ok((detail.steps[0].job.run_status.state == RunState::Waiting).then_some(detail))
    })
    .await?;
    assert_eq!(detail.steps[1].job.run_status.state, RunState::Queued);

    config["enabled"] = json!(false);
    config["plans"][0]["steps"][1] =
        archive_step("archive", in_place_archive("After {title}"), "full");
    let source = fixture.update(&source, config.clone()).await?;
    assert!(!fixture.listener(&source).await?.enabled);
    assert!(source.config.plans[0].enabled);
    assert!(source.config.plans[0].triggers[0].enabled);
    drop(lock);

    let batches = fixture.finished_batches(&source, 1).await?;
    assert_eq!(batches[0].job.id, running.job_id);
    assert_batch(&batches[0], &source, &scan, "organize", "added", 1);
    assert!(
        fixture
            .root
            .join("Inbox/Incoming/Before First.wav")
            .is_file()
    );
    assert!(fixture.root.join("Inbox/Held/Before Held.wav").is_file());

    let during_pause = "Inbox/Incoming/paused.wav";
    fixture.wav(during_pause, "Paused")?;
    let paused_scan = fixture.scan("Inbox/Incoming").await?;
    assert_eq!(fixture.batches(&source, 0, 100).await?.len(), 1);
    config["enabled"] = json!(true);
    let source = fixture.update(&source, config).await?;
    assert!(fixture.listener(&source).await?.enabled);
    let repeat = fixture.scan("Inbox/Incoming").await?;
    assert_eq!(fixture.batches(&source, 0, 100).await?.len(), 1);

    fixture.wav("Inbox/Incoming/later.wav", "Later")?;
    let later = fixture.scan("Inbox/Incoming").await?;
    let batches = fixture.finished_batches(&source, 2).await?;
    assert_batch(&batches[0], &source, &later, "organize", "added", 1);
    assert!(
        fixture
            .root
            .join("Inbox/Incoming/After Later.wav")
            .is_file()
    );
    assert!(fixture.root.join(during_pause).is_file());
    fixture
        .assert_history(&[&scan, &paused_scan, &repeat, &later])
        .await
}

#[tokio::test]
async fn cancelling_the_current_batch_leaves_the_listener_ready_for_the_next_scan() -> Result<()> {
    let fixture = Fixture::new().await?;
    let source = fixture
        .source(source_config(
            "Inbox",
            0,
            [event_plan(
                "organize",
                [
                    scan_step(),
                    archive_step("archive", in_place_archive("{title}"), "full"),
                ],
            )],
        ))
        .await?;
    let first = "Inbox/Incoming/raw-first.wav";
    let held = "Inbox/Held/hold.wav";
    fixture.wav(first, "First")?;
    fixture.wav(held, "Held")?;
    let lock = fixture.lock(held)?;
    let scan = fixture.scan("Inbox/Incoming").await?;
    let running = fixture.waiting_batch(&source).await?;
    let id = &running.job_id;
    let preview: CancelPreview = fixture
        .get(&format!("/api/jobs/{id}/cancel-preview?scope=run"))
        .await?;
    let _: Job = fixture
        .request(
            Method::POST,
            &format!("/api/jobs/{id}/cancel"),
            json!({"scope":"run","confirmation":preview}),
            StatusCode::ACCEPTED,
        )
        .await?;
    fixture.finish(id, JobStatus::Cancelled).await?;
    drop(lock);
    fs::remove_file(fixture.root.join(held))?;

    let cancelled = fixture.batches(&source, 0, 1).await?;
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0].job.id, *id);
    assert_eq!(cancelled[0].job.run_status.state, RunState::Cancelled);
    assert!(cancelled[0].ended_at.is_some());
    assert_batch(&cancelled[0], &source, &scan, "organize", "added", 1);
    let listener = fixture.listener(&source).await?;
    assert!(listener.enabled);
    assert!(listener.current.is_none());
    assert_eq!(
        listener.visible_until,
        Some(cancelled[0].ended_at.context("cancel time")? + 300_000)
    );
    assert!(fixture.root.join(first).is_file());
    assert!(!fixture.root.join("Inbox/Incoming/First.wav").exists());

    fixture.wav("Inbox/Incoming/raw-second.wav", "Second")?;
    let next = fixture.scan("Inbox/Incoming").await?;
    let batches = eventually("a completed batch after cancellation", || async {
        let rows = fixture.batches(&source, 0, 100).await?;
        Ok((rows.len() == 2 && rows[0].job.run_status.state.is_terminal()).then_some(rows))
    })
    .await?;
    assert_eq!(
        batches[0].job.run_status.result,
        Some(RunResult::Succeeded),
        "{batches:?}"
    );
    assert_batch(&batches[0], &source, &next, "organize", "added", 1);
    assert_eq!(batches[1].job.id, *id);
    assert!(fixture.root.join("Inbox/Incoming/Second.wav").is_file());
    assert!(fixture.root.join(first).is_file());
    fixture.assert_history(&[&scan, &next]).await
}
