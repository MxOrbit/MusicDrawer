use super::*;
use musicdrawer::domain::jobs::JobRecovery;
use rustix::fs::{FlockOperation, flock};

fn imported_config() -> Value {
    source_config(
        "Inbox",
        0,
        [plan("imported", [tag_step("tag", &["title"], "imported")])],
    )
}

#[tokio::test]
async fn imported_plan_freezes_file_identity_across_path_replacements() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Inbox"))?;
    let edited = "Inbox/edited.wav";
    let replaced = "Inbox/replaced.wav";
    let waiting = "Inbox/waiting.wav";
    for path in [edited, replaced, waiting] {
        write_wav(&root.join(path), Some("Imported"))?;
    }
    let store = Store::connect("sqlite::memory:").await?;
    let app = app(&root, store.clone())?;
    let (status, initial) = request(&app, "POST", "/api/jobs", json!({"kind":"scan"})).await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{initial}");
    let initial = finish(&app, initial["id"].as_str().unwrap()).await?;
    let original = items(&app, &initial).await?;
    let file_id = |path: &str| {
        original
            .iter()
            .find(|row| row.result.path == path)
            .and_then(|row| row.file_id.as_deref())
            .unwrap()
    };

    let source = create_source(&app, imported_config()).await?;
    let replacement = root.join("replacement.wav");
    write_wav(&replacement, Some("External replacement"))?;
    let external = fs::read(&replacement)?;
    fs::write(root.join(edited), &external)?;
    fs::rename(&replacement, root.join(replaced))?;
    let locked = fs::File::open(root.join(waiting))?;
    flock(&locked, FlockOperation::LockExclusive)?;

    let queued = run(&app, &source, "imported", "daily").await?;
    let id = &queued.id;
    wait_for_deferred(&store, &queued, &[waiting]).await?;
    let frozen = store.job_inventory_inputs(id, None, 10).await?;
    assert_eq!(
        frozen
            .iter()
            .map(|input| (input.path.as_str(), input.file.id.as_str()))
            .collect::<Vec<_>>(),
        [(edited, file_id(edited)), (waiting, file_id(waiting))]
    );
    assert_eq!(
        store.source_version(id, edited).await?.as_deref(),
        Some(frozen[0].file.version.as_str()),
    );
    assert!(store.source_version(id, replaced).await?.is_none());

    fs::write(&replacement, &external)?;
    fs::rename(&replacement, root.join(waiting))?;
    flock(&locked, FlockOperation::Unlock)?;

    let imported = finish(&app, id).await?;
    assert_eq!(imported.status, JobStatus::Completed);
    assert_eq!((imported.unchanged, imported.skipped), (1, 1));
    let rows = items(&app, &imported).await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].result.path, edited);
    assert_eq!(rows[0].file_id.as_deref(), Some(file_id(edited)));
    assert_eq!(rows[1].result.path, waiting);
    assert_eq!(
        rows[1].result.reason.as_deref(),
        Some("source_file_changed")
    );
    for path in [replaced, waiting] {
        ensure!(
            fs::read(root.join(path))? == external,
            "imported changed the replacement at {path}"
        );
    }

    let job_count = jobs(&app).await?.len();
    let (status, scanned) = request(
        &app,
        "POST",
        "/api/library/scan-file",
        json!({"path":replaced}),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{scanned}");
    assert_eq!(scanned["change"], "replaced");
    assert_eq!(scanned["replaced_file_id"], file_id(replaced));
    let confirmed = scanned["file"]["id"].as_str().context("replacement ID")?;
    assert_ne!(confirmed, file_id(replaced));
    assert_eq!(jobs(&app).await?.len(), job_count);

    let queued = run(&app, &source, "imported", "daily").await?;
    let imported = finish(&app, &queued.id).await?;
    let rows = items(&app, &imported).await?;
    assert_eq!(
        rows.iter()
            .map(|row| (row.result.path.as_str(), row.file_id.as_deref()))
            .collect::<Vec<_>>(),
        [(edited, Some(file_id(edited))), (replaced, Some(confirmed))],
    );
    Ok(())
}

#[test]
fn real_imported_run_restarts_with_its_frozen_ids_and_saved_tag_intent() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let root = base.join("Music");
    fs::create_dir_all(root.join("Inbox"))?;
    let url = format!("sqlite://{}", base.join("sources.db").display());
    let claim_path = "Inbox/claim.wav";
    let intent_path = "Inbox/checkpoint.wav";
    for path in [claim_path, intent_path] {
        write_wav(&root.join(path), Some("Revised externally"))?;
    }
    let runtime = || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
    };
    let (queued, ids, audio_lock, directory_lock) = runtime()?.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let providers = Providers::with_endpoints(&endpoint, &endpoint, &endpoint)?;
        tokio::spawn(async { axum::serve(listener, Router::new().fallback(tag_metadata)).await });
        let store = Store::connect(&url).await?;
        let app = router(
            Application::start(root.clone(), store.clone(), providers),
            base.join("web"),
        );
        let scan = submit(
            &app,
            "/api/jobs",
            json!({"kind":"scan","directory":"Inbox"}),
        )
        .await?;
        let scanned = finish(&app, &scan.id).await?;
        let ids = items(&app, &scanned)
            .await?
            .into_iter()
            .map(|row| row.file_id.context("scanned ID"))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(ids.len(), 2);

        let config = source_config(
            "Inbox",
            0,
            [plan("imported", [tag_step("tag", &["album"], "imported")])],
        );
        let source = create_source(&app, config).await?;
        let audio_lock = fs::File::open(root.join(claim_path))?;
        flock(&audio_lock, FlockOperation::NonBlockingLockExclusive)?;
        let directory_lock = fs::File::open(root.join("Inbox"))?;
        flock(&directory_lock, FlockOperation::NonBlockingLockExclusive)?;
        let queued = run(&app, &source, "imported", "daily").await?;
        wait_for_deferred(&store, &queued, &[claim_path, intent_path]).await?;

        let frozen = store.job_inventory_inputs(&queued.id, None, 10).await?;
        assert_eq!(
            frozen
                .iter()
                .map(|input| input.path.as_str())
                .collect::<Vec<_>>(),
            [intent_path, claim_path]
        );
        assert_eq!(
            frozen
                .iter()
                .map(|input| &input.file.id)
                .collect::<Vec<_>>(),
            ids.iter().collect::<Vec<_>>()
        );
        assert!(store.file_intent(&queued.id, claim_path).await?.is_none());
        let intent = store
            .file_intent(&queued.id, intent_path)
            .await?
            .context("unpublished tag checkpoint")?;
        assert_eq!(serde_json::from_str::<Value>(&intent)?["phase"], "Planned");
        assert_eq!(
            store.recovery_capability(&queued.id).await?,
            JobRecovery::Resume
        );
        let attempts = store.job_attempts(&queued.id).await?;
        assert_eq!(attempts.len(), 1);
        assert!(attempts[0].started_at.is_some());
        Ok::<_, anyhow::Error>((queued, ids, audio_lock, directory_lock))
    })?;

    // The runtime is down. Keep the old file descriptors alive while replacing
    // both directory entries, including the one with an unpublished tag write.
    let scratch = root.join("external.wav");
    let mut replacements = Vec::new();
    for path in [intent_path, claim_path] {
        write_wav(&scratch, Some(&format!("External {path}")))?;
        replacements.push(fs::read(&scratch)?);
        fs::rename(&scratch, root.join(path))?;
    }
    drop(audio_lock);
    drop(directory_lock);
    let late = "Inbox/late.wav";
    write_wav(&root.join(late), Some("Unclaimed"))?;
    let late_bytes = fs::read(root.join(late))?;

    runtime()?.block_on(async {
        let store = Store::connect(&url).await?;
        let app = app(&root, store.clone())?;
        let done = finish(&app, &queued.id).await?;
        assert_eq!(done.origin, queued.origin);
        assert_eq!((done.updated, done.skipped, done.failed), (0, 2, 0));
        let rows = items(&app, &done).await?;
        assert_eq!(item_paths(&rows), [intent_path, claim_path]);
        for ((row, path), bytes) in rows
            .iter()
            .zip([intent_path, claim_path])
            .zip(&replacements)
        {
            assert_eq!(
                row.result.reason.as_deref(),
                Some("source_file_changed"),
                "{row:?}"
            );
            assert_eq!(&fs::read(root.join(path))?, bytes);
        }
        assert_eq!(fs::read(root.join(late))?, late_bytes);
        let frozen = store.job_inventory_inputs(&queued.id, None, 10).await?;
        assert_eq!(
            frozen
                .iter()
                .map(|input| &input.file.id)
                .collect::<Vec<_>>(),
            ids.iter().collect::<Vec<_>>()
        );
        let attempts = store.job_attempts(&queued.id).await?;
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[1].reason, "service_restarted");
        assert!(attempts[1].started_at.is_some());
        Ok(())
    })
}
