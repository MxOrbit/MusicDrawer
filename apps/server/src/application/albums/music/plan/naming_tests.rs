use std::{fs, path::Path, time::Duration};

use super::*;
use crate::{
    application::{queued, root_key, telemetry::Telemetry},
    domain::jobs::JobKind,
    infrastructure::{providers::Providers, storage::Store},
};

fn input(root: &Path, path: &str) -> Result<NamingInput> {
    fs::write(root.join(path), b"synthetic audio")?;
    let file = filesystem::identity(root, path)?;
    let observed = discovery::observe_file(root, path, &file)?;
    Ok(NamingInput {
        original: path.to_owned(),
        path: path.to_owned(),
        slot: 0,
        file,
        observed,
        version: "original merge".into(),
    })
}

#[tokio::test]
async fn restart_naming_requires_the_original_members_and_current_publication() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let store = Store::connect("sqlite::memory:").await?;
    let key = root_key(&root)?;
    let app = Application {
        inventory_root: Some(Arc::from(key.as_str())),
        root: Arc::new(root.clone()),
        telemetry: Telemetry::new(store.clone()),
        store,
        queue: queue::Queue::new(Duration::ZERO),
        activity: Default::default(),
        wake: Default::default(),
        providers: Arc::new(Providers::new()?),
        album_lookups: Default::default(),
        refinement_reads: Arc::new(tokio::sync::Semaphore::new(1)),
        cleanup_grace_ms: 0,
        reload_sources: tokio::sync::mpsc::channel(1).0,
        reload_listeners: tokio::sync::mpsc::channel(1).0,
        mutation: Default::default(),
        shutdown: Default::default(),
    };
    let mut job = queued(JobKind::ArchiveMusic, String::new())?;
    job.archive_music = Some(serde_json::from_value(serde_json::json!({
        "albums": {"destination": "Library"}
    }))?);
    app.store.create_scoped(&job, &key).await?;
    let first = input(&root, "first.wav")?;
    let second = input(&root, "second.wav")?;
    let named = NamingCheckpoint {
        naming: MusicNaming {
            release: serde_json::from_value(serde_json::json!({"title": "Record"}))?,
            artist: Some("artist from the original edition".into()),
            date: None,
            multi_disc: true,
            sources: Vec::new(),
            metadata: Default::default(),
        },
        members: vec![first, second],
    };
    let binding = NamingBinding {
        group: "edition".into(),
        version: digest(&named.members)?,
    };
    app.store
        .save_archive_checkpoint_page(
            &job.id,
            NAMING,
            &[ArchiveCheckpoint {
                key: binding.group.clone(),
                version: binding.version.clone(),
                payload: serde_json::to_string(&named)?,
            }],
        )
        .await?;
    let bindings = named
        .members
        .iter()
        .map(|member| {
            Ok(ArchiveCheckpoint {
                key: path_key(&member.original),
                version: digest(&binding)?,
                payload: serde_json::to_string(&binding)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    app.store
        .save_archive_checkpoint_page(&job.id, NAMING_MEMBERS, &bindings)
        .await?;

    let source = &named.members[0];
    let original_group_source = GroupSource::from_observation(&source.observed);
    let target = "published.wav";
    fs::rename(root.join(&source.path), root.join(target))?;
    let receipt = PublishedPrimary::observe(&root, target, &source.file)?;
    let item = JobItem {
        status: ItemStatus::Updated,
        actual_path: target.into(),
        reason: None,
        ..JobItem::failed(source.original.clone(), "unused")
    };
    let active = &named.members[1..];
    app.record_album_naming_publication(
        &job,
        &item,
        &source.path,
        &original_group_source,
        &receipt,
    )
    .await?;
    assert!(reopen_naming(&app, &job, active).await?.is_none());

    app.store.put_item(&job.id, &item).await?;
    let mut stale_source = original_group_source.clone();
    stale_source.version = "different source version".into();
    app.record_album_naming_publication(&job, &item, &source.path, &stale_source, &receipt)
        .await?;
    assert!(reopen_naming(&app, &job, active).await?.is_none());
    app.record_album_naming_publication(
        &job,
        &item,
        &source.path,
        &original_group_source,
        &receipt,
    )
    .await?;
    let reused = reopen_naming(&app, &job, active)
        .await?
        .context("verified original edition")?;
    assert_eq!(reused.artist, named.naming.artist);

    let mut changed: NamingInput = serde_json::from_str(&serde_json::to_string(&active[0])?)?;
    changed.version = "changed merge".into();
    assert!(reopen_naming(&app, &job, &[changed]).await?.is_none());

    let output = root.join(target);
    let mtime = fs::metadata(&output)?.modified()?;
    fs::write(&output, b"different audio")?;
    fs::File::options()
        .write(true)
        .open(&output)?
        .set_modified(mtime)?;
    assert_eq!(filesystem::identity(&root, target)?, source.file);
    assert!(reopen_naming(&app, &job, active).await?.is_none());

    fs::rename(&output, root.join("edited.wav"))?;
    fs::write(&output, b"synthetic audio")?;
    assert!(reopen_naming(&app, &job, active).await?.is_none());
    Ok(())
}
