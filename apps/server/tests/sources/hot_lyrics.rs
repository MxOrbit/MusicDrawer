use super::*;
use std::{os::unix::fs::FileExt, sync::mpsc, thread};

const AUDIO: &str = "Inbox/first.wav";
const LYRICS: &str = "Inbox/first.lrc";

struct Writer {
    stop: mpsc::Sender<()>,
    handle: thread::JoinHandle<std::io::Result<()>>,
}

impl Writer {
    fn start(root: &Path) -> Result<Self> {
        let file = fs::File::create(root.join(LYRICS))?;
        file.set_len(8 * 1024 * 1024)?;
        let (stop, signal) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut byte = 0;
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                signal.recv_timeout(Duration::from_micros(100))
            {
                byte ^= 1;
                file.write_all_at(&[byte], 0)?;
            }
            Ok(())
        });
        Ok(Self { stop, handle })
    }

    fn finish(self) -> Result<()> {
        drop(self.stop);
        self.handle.join().unwrap()?;
        Ok(())
    }
}

#[tokio::test]
async fn backfill_pins_imported_id_and_a_settled_repeat_keeps_the_incremental_baseline()
-> Result<()> {
    use musicdrawer::infrastructure::monitor;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    write_wav(&root.join(AUDIO), Some("Song"))?;
    let store = Store::connect("sqlite::memory:").await?;
    let app = app(&root, store.clone())?;
    let source = create_source(
        &app,
        json!({"directory":"Inbox","actions":[
            {"action":{"kind":"tag","tagging":{"fields":["title"]}}}
        ]}),
    )
    .await?;
    let id = source["id"].as_str().unwrap();
    let imported = scan(&app, id).await?;
    let original = items(&app, &imported).await?.remove(0).file_id.unwrap();
    let mut stable = None;
    for action in ["backfill", "run/tag"] {
        let writer = Writer::start(&root)?;
        let (status, body) = request(
            &app,
            "POST",
            &format!("/api/sources/{id}/{action}"),
            Value::Null,
        )
        .await?;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let job: Job = serde_json::from_value(body)?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !store.deferred_file(&job.id, AUDIO).await? {
                ensure!(!store.snapshot(&job.id).await?.unwrap().status.is_terminal());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        writer.finish()?;
        let lyrics = fs::OpenOptions::new().write(true).open(root.join(LYRICS))?;
        lyrics.write_all_at(&[0], 0)?;
        if let Some((mtime, version)) = &stable {
            lyrics.set_times(fs::FileTimes::new().set_modified(*mtime))?;
            assert_eq!(&monitor::version(&root, AUDIO)?, version);
            let done = finish(&app, &job.id).await?;
            assert!(items(&app, &done).await?.is_empty());
            assert!(store.source_version(&job.id, AUDIO).await?.is_none());
        } else {
            stable = Some((
                lyrics.metadata()?.modified()?,
                monitor::version(&root, AUDIO)?,
            ));
            let done = finish(&app, &job.id).await?;
            assert_eq!(done.unchanged, 1);
            assert_eq!(
                items(&app, &done).await?[0].file_id.as_ref(),
                Some(&original)
            );
            assert_eq!(
                store.source_version(&job.id, AUDIO).await?.unwrap(),
                monitor::version(&root, AUDIO)?
            );
        }
        assert!(!store.deferred_file(&job.id, AUDIO).await?);
    }
    Ok(())
}

async fn submit(root: &Path, limit: Duration) -> Result<(Router, Store, Job, Writer)> {
    fs::create_dir(root.join("Inbox"))?;
    write_wav(&root.join(AUDIO), Some("Published"))?;
    write_wav(&root.join("Inbox/second.wav"), Some("Ready"))?;
    let store = Store::connect("sqlite::memory:").await?;
    let app = router(
        Application::start_with_file_busy_timeout(
            root.to_owned(),
            store.clone(),
            Providers::new()?,
            limit,
        ),
        root.join("web"),
    );
    let source = create_source(
        &app,
        json!({"directory":"Inbox","grace_seconds":0,"actions":[
            {"action":{"kind":"rename","options":{"album_template":"{title}","loose_template":"{title}"}}}
        ]}),
    ).await?;
    let writer = Writer::start(root)?;
    let (status, body) = request(
        &app,
        "POST",
        &format!("/api/sources/{}/run/rename", source["id"].as_str().unwrap()),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let job: Job = serde_json::from_value(body)?;
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let state = store.snapshot(&job.id).await?.unwrap();
            ensure!(!state.status.is_terminal(), "{state:?}");
            if state.updated == 1 && store.deferred_file(&job.id, AUDIO).await? {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    assert!(root.join("Inbox/Ready.wav").exists());
    assert_eq!(
        store.source_version(&job.id, AUDIO).await?.as_deref(),
        Some("")
    );
    assert!(store.bound_file_identity(&job.id, AUDIO).await?.is_some());
    let (_, stats) = request(
        &app,
        "GET",
        &format!("/api/jobs/{}/stats", job.id),
        Value::Null,
    )
    .await?;
    assert_eq!(stats["file_waiting"]["paths"], json!([AUDIO]), "{stats}");
    Ok((app, store, job, writer))
}

#[tokio::test]
async fn unlimited_wait_retries_the_original_audio_and_renames_its_lyrics() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (app, store, job, writer) = submit(&root, Duration::ZERO).await?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        store.snapshot(&job.id).await?.unwrap().status,
        JobStatus::Running
    );
    writer.finish()?;
    let done = finish(&app, &job.id).await?;
    assert_eq!((done.updated, done.failed, done.skipped), (2, 0, 0));
    assert!(root.join("Inbox/Published.wav").exists());
    assert!(root.join("Inbox/Published.lrc").exists());
    assert!(!store.deferred_file(&job.id, AUDIO).await?);
    assert!(
        !store
            .source_version(&job.id, AUDIO)
            .await?
            .unwrap()
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn sustained_change_times_out_as_a_skip_and_leaves_the_pair() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (app, store, job, writer) = submit(&root, Duration::from_secs(2)).await?;
    let done = finish(&app, &job.id).await?;
    writer.finish()?;
    assert_eq!((done.updated, done.failed, done.skipped), (1, 0, 1));
    let timed_out = store
        .items(&job.id, 0, 10, Some("file_busy_timeout"))
        .await?;
    assert_eq!(timed_out.len(), 1);
    assert_eq!(timed_out[0].path, AUDIO);
    assert!(root.join(AUDIO).exists() && root.join(LYRICS).exists());
    Ok(())
}

#[tokio::test]
async fn cancel_and_resume_never_rebinds_a_changing_path_to_its_replacement() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (app, store, job, writer) = submit(&root, Duration::ZERO).await?;
    let (status, _) = request(
        &app,
        "POST",
        &format!("/api/jobs/{}/cancel", job.id),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.snapshot(&job.id).await?.unwrap().status != JobStatus::Cancelled {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    writer.finish()?;
    let replacement = root.join("replacement.wav");
    write_wav(&replacement, Some("Replacement"))?;
    let before = fs::read(&replacement)?;
    fs::rename(replacement, root.join(AUDIO))?;
    let (status, body) = request(
        &app,
        "POST",
        &format!("/api/jobs/{}/resume", job.id),
        Value::Null,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finish(&app, &job.id).await?;
    assert_eq!((done.updated, done.failed, done.skipped), (1, 0, 1));
    assert_eq!(
        store
            .items(&job.id, 0, 10, Some("source_file_changed"))
            .await?
            .len(),
        1
    );
    assert_eq!(fs::read(root.join(AUDIO))?, before);
    assert!(root.join(LYRICS).exists());
    Ok(())
}
