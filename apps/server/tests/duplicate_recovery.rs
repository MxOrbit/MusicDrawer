use std::{fs, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use musicdrawer::{
    application::Application,
    domain::duplicates::DuplicateState,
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
    let (job_id, group_id) = runtime(async {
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
        assert_eq!(
            store.duplicate_group(id, &group.id).await?.unwrap().0.state,
            DuplicateState::Deleting
        );
        Ok((id.to_owned(), group.id))
    })?;

    fs::write(root.join("remove.wav"), b"another import")?;
    fs::write(root.join("remove.lrc"), b"foreign lyrics")?;
    runtime(async {
        let mut db = SqliteConnection::connect(&url).await?;
        sqlx::query("DROP TRIGGER fail_duplicate_ack")
            .execute(&mut db)
            .await?;
        let store = Store::connect(&url).await?;
        let _app = start(&root, &store)?;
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
        assert_eq!(fs::read(root.join("keep.wav"))?, wav);
        assert_eq!(fs::read(root.join("keep.lrc"))?, b"keep");
        assert_eq!(fs::read(root.join("remove.wav"))?, b"another import");
        assert_eq!(fs::read(root.join("remove.lrc"))?, b"foreign lyrics");
        Ok(())
    })
}
