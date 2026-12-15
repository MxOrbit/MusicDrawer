use std::{fs, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use musicdrawer::{
    application::Application,
    domain::{
        diagnostics::FileErrorStage,
        duplicates::DuplicateState,
        inventory::FileAvailability,
        jobs::{Job, JobStatus},
    },
    http::router,
    infrastructure::{filesystem::duplicate_delete as disk, providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tokio::runtime::Builder;
use tower::ServiceExt;

#[path = "duplicates/managed_link.rs"]
mod managed_link;

fn runtime<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future)
}

fn start(root: &Path, store: &Store) -> Result<Router> {
    Ok(router(
        Application::start(root.to_path_buf(), store.clone(), Providers::new()?),
        root.join("static"),
    ))
}

async fn post(app: &Router, path: &str, body: Value, expected: StatusCode) -> Result<Value> {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))?,
        )
        .await?;
    let status = response.status();
    let data = to_bytes(response.into_body(), 64 * 1024).await?;
    ensure!(
        status == expected,
        "{status}: {}",
        String::from_utf8_lossy(&data)
    );
    Ok(serde_json::from_slice(&data)?)
}

const WAV: &[u8] =
    b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
              data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";

#[test]
fn restart_restores_staged_audio_when_keeper_subtitle_changed_or_stays_locked() -> Result<()> {
    use rustix::fs::{FlockOperation, flock};

    for case in ["legacy", "changed", "locked"] {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("music");
        fs::create_dir(&root)?;
        for stem in ["keep", "remove"] {
            fs::write(root.join(format!("{stem}.wav")), WAV)?;
            fs::write(root.join(format!("{stem}.en.lrc")), b"[00:01.00]words")?;
        }
        let url = format!("sqlite://{}", base.join("jobs.db").display());
        let (job, id) = runtime(async {
            let store = Store::connect(&url).await?;
            let app = start(&root, &store)?;
            let job = post(
                &app,
                "/api/jobs",
                json!({"kind":"find_duplicates"}),
                StatusCode::ACCEPTED,
            )
            .await?;
            let job = job["id"].as_str().context("job id")?;
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(group) = store.duplicate_groups(job, None, 0, 1).await?.pop() {
                        return anyhow::Ok((job.to_owned(), group.id));
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?
        })?;
        runtime(async {
            let store = Store::connect(&url).await?;
            let (mut group, snapshots) =
                store.duplicate_group(&job, &id).await?.context("group")?;
            let evidence: Vec<disk::Evidence> = serde_json::from_str(&snapshots)?;
            let (selected, keepers): (Vec<_>, Vec<_>) = evidence
                .into_iter()
                .partition(|item| item.path() == "remove.wav");
            let preview = disk::preview(&root, &selected, &keepers)?.context("preview")?;
            let mut intent =
                disk::prepare(&root, &selected, &keepers, &preview.token)?.context("intent")?;
            for _ in 0..2 {
                let disk::Step::Checkpoint(next) = disk::advance(&root, &intent, true)? else {
                    anyhow::bail!("expected staging checkpoint");
                };
                intent = *next;
            }
            assert!(!root.join("remove.wav").exists());
            let mut action =
                json!({"intent":intent, "audio":preview.audio, "files":[], "links":[]});
            if case == "legacy" {
                action["intent"]["version"] = json!(1);
                action["intent"]
                    .as_object_mut()
                    .unwrap()
                    .remove("keeper_lyrics");
            }
            group.state = DuplicateState::Deleting;
            assert!(
                store
                    .begin_duplicate_action(&job, &id, &group, Some(&action.to_string()))
                    .await?
            );
            if case != "legacy" {
                let mut db = SqliteConnection::connect(&url).await?;
                sqlx::query("INSERT INTO duplicate_queue (id, position, job_id, group_id, paths, request, started)
                    VALUES ('late-delete', 2, $1, $2, $3, $4, TRUE)")
                    .bind(&job).bind(&id)
                    .bind(json!(["keep.wav","keep.en.lrc","remove.wav","remove.en.lrc"]).to_string())
                    .bind(json!({"paths":preview.audio,"token":preview.token}).to_string())
                    .execute(&mut db).await?;
            }
            Ok(())
        })?;
        let lyric = root.join("keep.en.lrc");
        let lock = fs::File::open(&lyric)?;
        if case == "locked" {
            flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        } else {
            fs::write(&lyric, b"[00:01.00]")?;
        }
        runtime(async {
            let store = Store::connect(&url).await?;
            let _app = Application::start_with_file_busy_timeout(
                root.clone(),
                store.clone(),
                Providers::new()?,
                Duration::from_millis(100),
            );
            let group = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let (group, _) = store.duplicate_group(&job, &id).await?.context("group")?;
                    if group.state != DuplicateState::Deleting {
                        return anyhow::Ok(group);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await??;
            assert_eq!(group.state, DuplicateState::Conflict, "{case}");
            assert!(group.deleted.is_empty());
            let reason = group.diagnostic.context("conflict diagnostic")?.message;
            assert!(reason.contains("keep.en.lrc"), "{case}: {reason}");
            Ok(())
        })?;
        assert_eq!(fs::read(root.join("remove.wav"))?, WAV);
        assert_eq!(fs::read(root.join("remove.en.lrc"))?, b"[00:01.00]words");
        assert_eq!(fs::read_dir(&root)?.count(), 4);
    }
    Ok(())
}

#[test]
fn restart_reconciles_confirmed_deletion_without_removing_foreign_replacements() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("music");
    fs::create_dir(&root)?;
    let wav = WAV;
    for stem in ["keep", "remove"] {
        fs::write(root.join(format!("{stem}.wav")), wav)?;
        fs::write(root.join(format!("{stem}.lrc")), stem)?;
        fs::write(root.join(format!("{stem}.zh.VTT")), b"original subtitle")?;
    }
    let url = format!("sqlite://{}", base.join("jobs.db").display());
    let (job_id, group_id, file_id, root_key) = runtime(async {
        let store = Store::connect(&url).await?;
        let app = start(&root, &store)?;
        let job = post(
            &app,
            "/api/jobs",
            json!({"kind":"find_duplicates"}),
            StatusCode::ACCEPTED,
        )
        .await?;
        let id = job["id"].as_str().context("job id")?;
        let group = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(group) = store.duplicate_groups(id, None, 0, 1).await?.pop() {
                    return anyhow::Ok(group);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let file_id = group
            .files
            .iter()
            .find(|file| file.path == "remove.wav")
            .and_then(|file| file.file_id.clone())
            .context("scanned duplicate ID")?;
        let root_key = store.root_key(id).await?.context("duplicate root")?;
        let endpoint = format!("/api/jobs/{id}/duplicates/{}", group.id);
        let choice = json!({"paths":["remove.wav"]});
        let preview = post(
            &app,
            &format!("{endpoint}/preview"),
            choice.clone(),
            StatusCode::OK,
        )
        .await?;
        assert_eq!(preview["lyrics"], json!(["remove.lrc", "remove.zh.VTT"]));
        let mut db = SqliteConnection::connect(&url).await?;
        sqlx::query("CREATE TRIGGER fail_duplicate_ack BEFORE UPDATE ON duplicate_groups WHEN NEW.state = 'resolved' BEGIN SELECT RAISE(ABORT, 'injected acknowledgement failure'); END").execute(&mut db).await?;
        let mut confirmation = choice;
        confirmation["token"] = preview["token"].clone();
        post(
            &app,
            &format!("{endpoint}/delete"),
            confirmation,
            StatusCode::INTERNAL_SERVER_ERROR,
        )
        .await?;
        assert!(!root.join("remove.wav").exists());
        assert!(!root.join("remove.lrc").exists());
        assert!(!root.join("remove.zh.VTT").exists());
        let pending = store
            .duplicate_group(id, &group.id)
            .await?
            .context("pending group")?
            .0;
        assert_eq!(pending.state, DuplicateState::Deleting);
        let diagnostic = pending
            .diagnostic
            .context("missing pending deletion diagnostic")?;
        assert_eq!(diagnostic.stage, FileErrorStage::Delete);
        assert!(
            diagnostic.message.contains("remove.zh.VTT"),
            "{diagnostic:?}"
        );
        assert!(
            diagnostic
                .message
                .contains("injected acknowledgement failure"),
            "{diagnostic:?}"
        );
        let retired = store
            .inventory_file(&root_key, &file_id)
            .await?
            .context("retired duplicate")?;
        assert_eq!(retired.availability, FileAvailability::Removed);
        Ok((id.to_owned(), group.id, file_id, root_key))
    })?;

    let mut new_audio = wav.to_vec();
    *new_audio.last_mut().unwrap() = 1;
    fs::write(root.join("remove.wav"), &new_audio)?;
    fs::write(root.join("remove.lrc"), b"foreign lyrics")?;
    fs::write(root.join("remove.zh.VTT"), b"foreign subtitle")?;
    runtime(async {
        let mut db = SqliteConnection::connect(&url).await?;
        sqlx::query("DROP TRIGGER fail_duplicate_ack")
            .execute(&mut db)
            .await?;
        let store = Store::connect(&url).await?;
        let app = start(&root, &store)?;
        let group = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (group, _) = store
                    .duplicate_group(&job_id, &group_id)
                    .await?
                    .context("group")?;
                if group.state != DuplicateState::Deleting {
                    return anyhow::Ok(group);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        assert_eq!(group.state, DuplicateState::Resolved);
        assert_eq!(group.deleted, ["remove.wav"]);
        assert!(group.diagnostic.is_none());
        assert_eq!(fs::read(root.join("keep.wav"))?, wav);
        assert_eq!(fs::read(root.join("keep.lrc"))?, b"keep");
        assert_eq!(fs::read(root.join("keep.zh.VTT"))?, b"original subtitle");
        assert_eq!(fs::read(root.join("remove.wav"))?, new_audio);
        assert_eq!(fs::read(root.join("remove.lrc"))?, b"foreign lyrics");
        assert_eq!(fs::read(root.join("remove.zh.VTT"))?, b"foreign subtitle");
        let scan: Job = serde_json::from_value(
            post(
                &app,
                "/api/jobs",
                json!({"kind":"scan"}),
                StatusCode::ACCEPTED,
            )
            .await?,
        )?;
        let current = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if store
                    .snapshot(&scan.id)
                    .await?
                    .is_some_and(|scan| scan.status == JobStatus::Completed)
                {
                    return store.inventory_path(&root_key, "remove.wav").await;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??
        .context("new import inventory")?;
        assert_ne!(current.id, file_id);
        assert_eq!(
            store
                .inventory_file(&root_key, &file_id)
                .await?
                .context("historical duplicate")?
                .availability,
            FileAvailability::Removed
        );
        Ok(())
    })
}

#[test]
fn restart_releases_a_verified_lyric_alias_receipt_after_losing_the_database_ack() -> Result<()> {
    const ALIAS: &str = "Links/managed.zh.lrc";
    const LYRIC: &str = "remove.zh.lrc";
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("music");
    fs::create_dir_all(root.join("Links"))?;
    fs::write(root.join("keep.wav"), WAV)?;
    fs::write(root.join("remove.wav"), WAV)?;
    fs::write(root.join(LYRIC), b"[00:01.00]lyrics")?;
    let url = format!("sqlite://{}", base.join("jobs.db").display());
    let (job, id, key) = runtime(async {
        let store = Store::connect(&url).await?;
        let app = start(&root, &store)?;
        let job: Job = serde_json::from_value(
            post(
                &app,
                "/api/jobs",
                json!({"kind":"find_duplicates"}),
                StatusCode::ACCEPTED,
            )
            .await?,
        )?;
        let key = store.root_key(&job.id).await?.context("duplicate root")?;
        managed_link::register(&root, &store, &key, ALIAS, LYRIC).await?;
        let id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(group) = store.duplicate_groups(&job.id, None, 0, 1).await?.pop() {
                    return anyhow::Ok(group.id);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        let endpoint = format!("/api/jobs/{}/duplicates/{id}", job.id);
        let preview = post(
            &app,
            &format!("{endpoint}/preview"),
            json!({"paths":["remove.wav"]}),
            StatusCode::OK,
        )
        .await?;
        assert_eq!(preview["affected_links"], json!([ALIAS]));

        let mut db = SqliteConnection::connect(&url).await?;
        sqlx::query(
            "CREATE TRIGGER fail_alias_ack BEFORE DELETE ON managed_links
                    WHEN OLD.link_path = 'Links/managed.zh.lrc'
                    BEGIN SELECT RAISE(ABORT, 'injected alias acknowledgement failure'); END",
        )
        .execute(&mut db)
        .await?;
        let pending = post(
            &app,
            &format!("{endpoint}/delete"),
            json!({"paths":["remove.wav"],"token":preview["token"]}),
            StatusCode::OK,
        )
        .await?;
        assert_eq!(pending["state"], "deleting");
        assert_eq!(pending["deleted"], json!(["remove.wav"]));
        let diagnostic = pending["diagnostic"]["message"]
            .as_str()
            .context("pending diagnostic")?;
        assert!(diagnostic.contains(ALIAS), "{diagnostic}");
        assert!(
            diagnostic.contains("injected alias acknowledgement failure"),
            "{diagnostic}"
        );
        assert!(store.managed_link(&key, ALIAS).await?.is_some());
        assert_eq!(
            root.join(ALIAS).symlink_metadata().unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(!root.join(LYRIC).exists());
        assert!(!root.join("remove.wav").exists());
        Ok((job.id, id, key))
    })?;

    fs::write(root.join(LYRIC), b"foreign lyric")?;
    std::os::unix::fs::symlink("../remove.zh.lrc", root.join(ALIAS))?;
    runtime(async {
        let mut db = SqliteConnection::connect(&url).await?;
        sqlx::query("DROP TRIGGER fail_alias_ack")
            .execute(&mut db)
            .await?;
        let store = Store::connect(&url).await?;
        let _app = start(&root, &store)?;
        let group = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (group, _) = store.duplicate_group(&job, &id).await?.context("group")?;
                if group.state != DuplicateState::Deleting {
                    return anyhow::Ok(group);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        assert_eq!(group.state, DuplicateState::Resolved);
        assert_eq!(group.deleted, ["remove.wav"]);
        assert!(
            group
                .diagnostic
                .context("replacement preserved")?
                .message
                .contains(ALIAS)
        );
        assert!(store.managed_link(&key, ALIAS).await?.is_none());
        assert_eq!(fs::read(root.join(ALIAS))?, b"foreign lyric");
        assert_eq!(
            fs::read_link(root.join(ALIAS))?,
            Path::new("../remove.zh.lrc")
        );
        assert_eq!(fs::read(root.join("keep.wav"))?, WAV);
        assert_eq!(fs::read_dir(root.join("Links"))?.count(), 1);
        Ok(())
    })
}
