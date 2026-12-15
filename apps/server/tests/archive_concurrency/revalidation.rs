use std::{
    fs,
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use axum::{http::StatusCode, response::IntoResponse};
use musicdrawer::domain::{
    jobs::{ItemStatus, Job, JobStatus},
    stats::Provider,
};
use tokio::sync::Semaphore;

use super::{DATE_TEMPLATE, OTHER_RELEASE, RELEASE, fixture::*, row};

const INPUT: &str = "Inbox/Source/song.wav";
const PEER: &str = "Library/Record (2004-03-15)/other.wav";
const NEW_DATE: &str = "2012-07-12";

struct Lookup {
    server: CatalogServer,
    resume: Arc<Semaphore>,
}

impl Lookup {
    async fn start(new_title: &'static str) -> Result<Self> {
        let resume = Arc::new(Semaphore::new(0));
        let server = CatalogServer::bind({
            let resume = resume.clone();
            move |uri, attempt| {
                let resume = resume.clone();
                async move {
                    let path = request_path(&uri);
                    if path == mb_path(RELEASE) {
                        if attempt == 1 {
                            return cooldown("2");
                        }
                        resume.acquire().await.unwrap().forget();
                        return mb_release(RELEASE, "Record", ALBUM_ARTIST, Some(DATE));
                    }
                    if path == mb_path(OTHER_RELEASE) {
                        return mb_release(OTHER_RELEASE, new_title, ALBUM_ARTIST, Some(NEW_DATE));
                    }
                    StatusCode::NOT_FOUND.into_response()
                }
            }
        })
        .await?;
        Ok(Self { server, resume })
    }

    async fn park_archive(&self, fixture: &Fixture) -> Result<Job> {
        let job = fixture
            .enqueue("Inbox", "Library", DATE_TEMPLATE, &["musicbrainz"])
            .await?;
        eventually("archive's MusicBrainz cooldown", || async {
            let stats = fixture.stats(&job.id).await?;
            ensure!(
                stats.finished_at.is_none(),
                "archive ended early: {stats:?}"
            );
            Ok(stats
                .provider_waiting
                .iter()
                .any(|wait| wait.provider == Provider::Musicbrainz && wait.count == 1)
                .then_some(()))
        })
        .await?;
        Ok(job)
    }

    fn queried_new_release(&self) -> bool {
        self.server
            .requests()
            .iter()
            .any(|uri| request_path(uri) == mb_path(OTHER_RELEASE))
    }
}

fn replace_release_in_place(path: &Path) -> Result<Audio> {
    let file = fs::OpenOptions::new().write(true).open(path)?;
    let before = file.metadata()?;
    let bytes = fs::read(path)?;
    let offset = bytes
        .windows(RELEASE.len())
        .position(|slice| slice == RELEASE.as_bytes())
        .context("missing MusicBrainz Album Id in the native WAV tag")?;
    file.write_all_at(OTHER_RELEASE.as_bytes(), offset as u64)?;
    file.set_modified(before.modified()?)?;
    let after = file.metadata()?;
    assert_eq!(before.ino(), after.ino());
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified()?, after.modified()?);
    assert_ne!(
        (before.ctime(), before.ctime_nsec()),
        (after.ctime(), after.ctime_nsec())
    );
    drop(file);
    Audio::read(path)
}

#[tokio::test]
async fn restored_mtime_edit_during_cooldown_cannot_merge_into_the_old_release() -> Result<()> {
    let lookup = Lookup::start("Record").await?;
    let fixture = Fixture::new(&lookup.server).await?;
    let path = fixture.root.join(INPUT);
    track(&path, "Record", Some(ALBUM_ARTIST), None, Some(RELEASE))?;
    let peer = fixture.root.join(PEER);
    let original_peer = track(
        &peer,
        "Record",
        Some(ALBUM_ARTIST),
        Some(DATE),
        Some(RELEASE),
    )?;
    let job = lookup.park_archive(&fixture).await?;
    let edited = replace_release_in_place(&path)?;
    lookup.resume.add_permits(1);

    fixture.finish(&job.id, JobStatus::Completed).await?;
    assert_eq!(Audio::read(&peer)?, original_peer);
    assert_eq!(fs::read_dir(peer.parent().unwrap())?.count(), 1);
    let rows = fixture.items(&job.id).await?;
    let result = &row(&rows, INPUT)?.result;
    if result.status == ItemStatus::Updated {
        assert!(
            lookup.queried_new_release(),
            "{:?}",
            lookup.server.requests()
        );
        assert_eq!(result.actual_path, "Library/Record (2012-07-12)/song.wav");
        assert_eq!(
            Audio::read(&fixture.root.join(&result.actual_path))?,
            edited
        );
        assert!(!path.exists());
    } else {
        assert!(matches!(
            result.status,
            ItemStatus::Skipped | ItemStatus::Failed
        ));
        assert!(result.reason.is_some(), "{result:?}");
        assert_eq!(Audio::read(&path)?, edited);
    }
    Ok(())
}
