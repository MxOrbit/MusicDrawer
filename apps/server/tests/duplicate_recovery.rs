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
    infrastructure::{providers::Providers, storage::Store},
};
use serde_json::{Value, json};
use sqlx::{Connection, SqliteConnection};
use tokio::runtime::Builder;
use tower::ServiceExt;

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

#[test]
fn restart_reconciles_confirmed_deletion_without_removing_foreign_replacements() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("music");
    fs::create_dir(&root)?;
    let wav = b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
              data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    for stem in ["keep", "remove"] {
        fs::write(root.join(format!("{stem}.wav")), wav)?;
        fs::write(root.join(format!("{stem}.lrc")), stem)?;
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
        assert_eq!(preview["lyrics"], json!(["remove.lrc"]));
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
        assert!(diagnostic.message.contains("remove.lrc"), "{diagnostic:?}");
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
        assert_eq!(fs::read(root.join("remove.wav"))?, new_audio);
        assert_eq!(fs::read(root.join("remove.lrc"))?, b"foreign lyrics");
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
