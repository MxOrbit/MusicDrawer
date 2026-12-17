use std::{
    fs::{self, File, Permissions},
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use musicdrawer::{
    application::Application,
    domain::{
        duplicates::{DuplicateGroup, DuplicatePreview, DuplicateState},
        jobs::{Job, JobStatus},
    },
    http::router,
    infrastructure::{
        filesystem::{identity, links},
        providers::Providers,
        storage::{ManagedLink, Store},
    },
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use tower::ServiceExt;

const AUDIO: &str = "Inbox/remove.wav";
const LYRIC: &str = "Inbox/remove.zh.lrc";
const KEEP: &str = "Outside/keep.wav";
const AUDIO_ALIAS: &str = "Links/song.wav";
const LYRIC_ALIAS: &str = "Links/song.zh.lrc";

pub async fn register(
    root: &Path,
    store: &Store,
    key: &str,
    alias: &str,
    target: &str,
) -> Result<()> {
    let physical = identity(root, target)?;
    let anchor = alias.rsplit_once('/').map_or("", |(parent, _)| parent);
    let links::Preparation::Ready(mut intent) =
        links::prepare_create(root, alias, anchor, target, &physical)?
    else {
        anyhow::bail!("expected a fresh managed link at {alias}");
    };
    let receipt = loop {
        match links::advance(root, &intent)? {
            links::Step::Checkpoint(next) => intent = next,
            links::Step::Done(receipt) => break receipt,
            result => anyhow::bail!("managed link failed: {result:?}"),
        }
    };
    ensure!(
        store
            .save_managed_link(
                key,
                &ManagedLink {
                    link_path: alias.into(),
                    target_path: target.into(),
                    receipt: serde_json::to_string(&receipt)?,
                },
                None
            )
            .await?
    );
    Ok(())
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    app: Router,
    store: Store,
    key: String,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("Music");
        for name in ["Inbox", "Outside", "Links"] {
            fs::create_dir_all(root.join(name))?;
        }
        let url = format!("sqlite://{}", base.join("jobs.db").display());
        let store = Store::connect(&url).await?;
        let app = router(
            Application::start(root.clone(), store.clone(), Providers::new()?),
            base.join("web"),
        );
        let wav = b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x10\0\0\0abcdefghijklmnop";
        fs::write(root.join(AUDIO), wav)?;
        fs::write(root.join(LYRIC), b"[00:01.00]first")?;
        let mut fixture = Self {
            _temp: temp,
            root,
            app,
            store,
            key: String::new(),
        };
        let scan = fixture.submit("scan").await?;
        fixture.key = fixture
            .store
            .root_key(&scan.id)
            .await?
            .context("scan root")?;
        for (alias, target) in [(AUDIO_ALIAS, AUDIO), (LYRIC_ALIAS, LYRIC)] {
            register(&fixture.root, &fixture.store, &fixture.key, alias, target).await?;
        }
        Ok(fixture)
    }

    async fn request(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let mut request = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = self.app.clone().oneshot(request.body(body)?).await?;
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await?;
        Ok((status, serde_json::from_slice(&body)?))
    }

    async fn submit(&self, kind: &str) -> Result<Job> {
        let (status, body) = self
            .request("POST", "/api/jobs", Some(json!({"kind":kind})))
            .await?;
        ensure!(status == StatusCode::ACCEPTED, "submit: {status} {body}");
        let queued: Job = serde_json::from_value(body)?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(job) = self.store.snapshot(&queued.id).await?
                    && job.status.is_terminal()
                {
                    ensure!(job.status == JobStatus::Completed, "job failed: {job:?}");
                    break Ok(job);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    }

    async fn only_group(&self, job: &Job) -> Result<DuplicateGroup> {
        let mut groups = self.store.duplicate_groups(&job.id, None, 0, 2).await?;
        ensure!(
            groups.len() == 1,
            "expected one duplicate group: {groups:?}"
        );
        Ok(groups.remove(0))
    }

    async fn preview(&self, url: &str, paths: &[&str]) -> Result<DuplicatePreview> {
        let (status, body) = self
            .request(
                "POST",
                &format!("{url}/preview"),
                Some(json!({"paths":paths})),
            )
            .await?;
        ensure!(status == StatusCode::OK, "preview: {status} {body}");
        Ok(serde_json::from_value(body)?)
    }

    fn copy(&self, source: &str, target: &str) -> Result<()> {
        fs::copy(self.root.join(source), self.root.join(target))?;
        Ok(())
    }
}

fn group_url(job: &Job, group: &DuplicateGroup) -> String {
    format!("/api/jobs/{}/duplicates/{}", job.id, group.id)
}

fn error(status: StatusCode, code: &str) -> (StatusCode, Value) {
    (status, json!({"code": code}))
}

#[tokio::test]
async fn pending_retarget_blocks_removing_the_new_entity_before_repair() -> Result<()> {
    let f = Fixture::new().await?;
    f.copy(AUDIO, KEEP)?;
    let directory = f.root.join("Links");
    let original = fs::metadata(&directory)?.permissions();
    fs::set_permissions(&directory, Permissions::from_mode(0o555))?;
    let result = async {
        let (status, body) = f
            .request(
                "POST",
                "/api/jobs",
                Some(json!({
                    "kind":"archive_music", "directory":"Inbox",
                    "archive_music":{"tracks":{"destination":"Outside","directory_template":""}}
                })),
            )
            .await?;
        assert_eq!(status, StatusCode::ACCEPTED);
        let queued: Job = serde_json::from_value(body)?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !f
                .store
                .snapshot(&queued.id)
                .await?
                .context("archive")?
                .status
                .is_terminal()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        let moved = "Outside/remove.wav";
        assert!(f.root.join(moved).is_file());
        assert!(f.store.next_link_repair(&f.key, None).await?.is_some());
        let scan = f.submit("find_duplicates").await?;
        let url = group_url(&scan, &f.only_group(&scan).await?);
        let preview = f
            .request(
                "POST",
                &format!("{url}/preview"),
                Some(json!({"paths":[moved]})),
            )
            .await?;
        assert_eq!(preview, error(StatusCode::CONFLICT, "duplicate_conflict"));
        assert!(f.root.join(moved).is_file());
        assert!(f.root.join("Outside/remove.zh.lrc").is_file());
        anyhow::Ok(())
    }
    .await;
    fs::set_permissions(&directory, original)?;
    result
}

#[tokio::test]
async fn edited_targets_remain_owned_and_a_new_inode_is_never_adopted() -> Result<()> {
    let f = Fixture::new().await?;
    for target in [AUDIO, LYRIC] {
        let path = f.root.join(target);
        let before = fs::metadata(&path)?;
        File::options()
            .write(true)
            .open(&path)?
            .write_all_at(b"!", before.len() - 1)?;
        assert_eq!(fs::metadata(&path)?.ino(), before.ino());
    }
    const REPLACED_ALIAS: &str = "Links/old-target.wav";
    f.copy(AUDIO, KEEP)?;
    register(&f.root, &f.store, &f.key, REPLACED_ALIAS, KEEP).await?;
    let old = fs::metadata(f.root.join(KEEP))?.ino();
    f.copy(AUDIO, "Outside/replacement.tmp")?;
    fs::rename(f.root.join("Outside/replacement.tmp"), f.root.join(KEEP))?;
    assert_ne!(fs::metadata(f.root.join(KEEP))?.ino(), old);
    let job = f.submit("find_duplicates").await?;
    let url = group_url(&job, &f.only_group(&job).await?);

    let replaced = f.preview(&url, &[KEEP]).await?;
    assert!(replaced.affected_links.is_empty());
    let preview = f.preview(&url, &[AUDIO]).await?;
    assert_eq!(preview.lyrics, [LYRIC]);
    assert_eq!(preview.affected_links, [AUDIO_ALIAS, LYRIC_ALIAS]);
    let (status, result) = f
        .request(
            "POST",
            &format!("{url}/delete"),
            Some(json!({"paths":[AUDIO], "token":preview.token})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["state"], "resolved");
    for entry in [AUDIO, LYRIC, AUDIO_ALIAS, LYRIC_ALIAS] {
        assert_eq!(
            f.root.join(entry).symlink_metadata().unwrap_err().kind(),
            std::io::ErrorKind::NotFound,
            "{entry}"
        );
    }
    assert!(f.store.managed_link(&f.key, AUDIO_ALIAS).await?.is_none());
    assert!(f.store.managed_link(&f.key, LYRIC_ALIAS).await?.is_none());
    assert_eq!(
        f.root.join(REPLACED_ALIAS).canonicalize()?,
        f.root.join(KEEP)
    );
    Ok(())
}

#[tokio::test]
async fn inaccessible_alias_parent_blocks_preview_and_a_queued_confirmation() -> Result<()> {
    let f = Fixture::new().await?;
    f.copy(AUDIO, KEEP)?;
    let job = f.submit("find_duplicates").await?;
    let url = group_url(&job, &f.only_group(&job).await?);
    let link_dir = f.root.join("Links");
    let original_mode = fs::metadata(&link_dir)?.permissions();

    fs::set_permissions(&link_dir, Permissions::from_mode(0o000))?;
    let denied = f
        .request(
            "POST",
            &format!("{url}/preview"),
            Some(json!({"paths":[AUDIO]})),
        )
        .await;
    fs::set_permissions(&link_dir, original_mode.clone())?;
    assert_eq!(
        denied?,
        error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
    );

    let preview = f.preview(&url, &[AUDIO]).await?;
    assert_eq!(preview.affected_links, [AUDIO_ALIAS, LYRIC_ALIAS]);
    let endpoint = format!("{url}/delete");
    let body = json!({"paths":[AUDIO], "token":preview.token});
    fs::set_permissions(&link_dir, Permissions::from_mode(0o000))?;
    let denied = f.request("POST", &endpoint, Some(body.clone())).await;
    fs::set_permissions(&link_dir, original_mode.clone())?;
    assert_eq!(
        denied?,
        error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
    );
    let request = f.request("POST", &endpoint, Some(body));
    let lock = File::open(f.root.join(AUDIO))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let deny_queued = async {
        wait_for_deletion(&f, &job.id).await?;
        // The aliases still pass read/identity checks. Their parent denies writes.
        fs::set_permissions(&link_dir, Permissions::from_mode(0o555))?;
        flock(&lock, FlockOperation::Unlock)?;
        anyhow::Ok(())
    };
    let outcome = tokio::try_join!(request, deny_queued);
    fs::set_permissions(&link_dir, original_mode)?;
    assert_eq!(
        outcome?.0,
        error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
    );
    assert!(
        f.request("GET", "/api/queue", None)
            .await?
            .1
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(f.only_group(&job).await?.state, DuplicateState::Open);
    for (alias, target) in [(AUDIO_ALIAS, AUDIO), (LYRIC_ALIAS, LYRIC)] {
        assert_eq!(f.root.join(alias).canonicalize()?, f.root.join(target));
        assert!(f.store.managed_link(&f.key, alias).await?.is_some());
    }
    assert_eq!(fs::read(f.root.join(AUDIO))?, fs::read(f.root.join(KEEP))?);
    assert_eq!(fs::read(f.root.join(LYRIC))?, b"[00:01.00]first");
    assert_no_stages(&f)?;
    Ok(())
}

#[tokio::test]
async fn locked_alias_parent_reports_its_deletion_wait_and_can_be_cancelled() -> Result<()> {
    let f = Fixture::new().await?;
    f.copy(AUDIO, KEEP)?;
    let job = f.submit("find_duplicates").await?;
    let url = group_url(&job, &f.only_group(&job).await?);
    let preview = f.preview(&url, &[AUDIO]).await?;
    assert_eq!(preview.affected_links, [AUDIO_ALIAS, LYRIC_ALIAS]);
    let lock = File::open(f.root.join("Links"))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let endpoint = format!("{url}/delete");
    let body = json!({"paths":[AUDIO], "token":preview.token});
    let request = f.request("POST", &endpoint, Some(body.clone()));
    let cancel = async {
        let id = wait_for_deletion(&f, &job.id).await?;
        assert_eq!(f.only_group(&job).await?.state, DuplicateState::Open);
        assert!(f.root.join(AUDIO).is_file());
        assert!(f.root.join(LYRIC).is_file());
        assert_no_stages(&f)?;
        let response = f
            .app
            .clone()
            .oneshot(Request::post(format!("/api/queue/{id}/cancel")).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        anyhow::Ok(())
    };
    let (outcome, ()) = tokio::try_join!(request, cancel)?;
    assert_eq!(outcome, error(StatusCode::CONFLICT, "duplicate_cancelled"));
    assert!(f.root.join(AUDIO).is_file());
    assert!(f.root.join(LYRIC).is_file());
    for alias in [AUDIO_ALIAS, LYRIC_ALIAS] {
        assert!(f.root.join(alias).is_symlink());
        assert!(f.store.managed_link(&f.key, alias).await?.is_some());
    }
    let request = f.request("POST", &endpoint, Some(body));
    let release = async {
        wait_for_deletion(&f, &job.id).await?;
        assert_no_stages(&f)?;
        flock(&lock, FlockOperation::Unlock)?;
        anyhow::Ok(())
    };
    let ((status, result), ()) = tokio::try_join!(request, release)?;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["state"], "resolved");
    Ok(())
}

async fn wait_for_deletion(f: &Fixture, job: &str) -> Result<String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (_, queue) = f.request("GET", "/api/queue", None).await?;
            if let Some(node) = queue.as_array().context("queue")?.iter().find(|node| {
                node["deletion"] == true
                    && node["job_id"] == job
                    && node["file_waiting"] == 1
                    && node["state"] == "waiting"
            }) {
                return Ok(node["id"]
                    .as_str()
                    .context("delete operation ID")?
                    .to_owned());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}

fn assert_no_stages(f: &Fixture) -> Result<()> {
    for folder in ["Inbox", "Links"] {
        for entry in fs::read_dir(f.root.join(folder))? {
            let name = entry?.file_name();
            assert!(
                !name.to_string_lossy().starts_with(".musicdrawer-"),
                "{name:?}"
            );
        }
    }
    Ok(())
}
