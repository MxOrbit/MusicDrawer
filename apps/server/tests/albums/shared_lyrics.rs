use std::os::unix::fs::{FileExt, MetadataExt};

use super::*;

const INPUTS: [&str; 2] = ["Inbox/01.mp3", "Inbox/01.wav"];
const TARGET: &str = "Albums/Record - Album Artist";
const RELEASE: &str = "00000000-0000-4000-8000-000000000011";
const FOREIGN: &str = "00000000-0000-4000-8000-000000000022";
const LYRICS: &[u8] = b"[00:01.00]First";

struct Staged {
    fixture: Fixture,
    job: Job,
    lock: fs::File,
    stages: Vec<PathBuf>,
    originals: Vec<Vec<u8>>,
}

impl Staged {
    async fn start(timeout: Duration) -> Result<Self> {
        let fixture = Fixture::with_timeout(timeout).await?;
        let root = &fixture.root;
        fs::create_dir(root.join(TARGET))?;
        let lock = fs::File::open(root.join(TARGET))?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let mut frame = [0u8; 104];
        frame[..28].copy_from_slice(&[
            0xff, 0xfb, 0x10, 0xc4, 0, 3, 0xc0, 0, 1, 0xa4, 0, 0, 0, 0x20, 0, 0, 0x34, 0x80, 0, 0,
            4, b'L', b'A', b'M', b'E', b'4', b'.', b'1',
        ]);
        let mp3 = root.join(INPUTS[0]);
        fs::write(&mp3, frame.repeat(10))?;
        let mut tag = Id3v2Tag::from(album_tags("First", 1, 1));
        tag.insert_user_text("MusicBrainz Album Id".into(), RELEASE.into());
        tag.save_to_path(&mp3, WriteOptions::default())?;
        release_track(&root.join(INPUTS[1]), album_tags("Second", 1, 2), RELEASE)?;
        fs::write(root.join("Inbox/01.lrc"), LYRICS)?;
        let originals = INPUTS
            .iter()
            .map(|path| fs::read(root.join(path)))
            .collect::<std::io::Result<Vec<_>>>()?;
        let (status, body) = fixture.request("POST", "/api/jobs", group("Inbox")).await?;
        ensure!(status == StatusCode::ACCEPTED, "submit: {status} {body}");
        let job: Job = serde_json::from_value(body)?;
        let mut stages = Vec::new();
        for path in INPUTS {
            let stage = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if fixture.store.deferred_file(&job.id, path).await?
                        && let Some(payload) = fixture.store.file_intent(&job.id, path).await?
                    {
                        let plan: Value = serde_json::from_str(&payload)?;
                        let merge = &plan["physical"]["Merge"]["movement"]["merge"];
                        if let Some(name) = merge["shared"]["stage"].as_str()
                            && !merge["proof"].is_null()
                        {
                            let stage = root.join("Inbox").join(name);
                            assert_eq!(
                                merge["proof"]["identity"]["inode"],
                                stage.metadata()?.ino()
                            );
                            assert_eq!(fs::read(&stage)?, LYRICS);
                            return anyhow::Ok(stage);
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .with_context(|| format!("missing durable lyric copy for {path}"))??;
            stages.push(stage);
        }
        assert_ne!(stages[0], stages[1]);
        Ok(Self {
            fixture,
            job,
            lock,
            stages,
            originals,
        })
    }

    async fn assert_moved(&self, folder: &str, lyrics: &[u8]) -> Result<()> {
        let (job, rows) = self.fixture.finish(&self.job.id).await?;
        assert_eq!(
            (job.updated, job.failed, job.skipped),
            (2, 0, 0),
            "{rows:?}"
        );
        for (path, bytes) in INPUTS.iter().zip(&self.originals) {
            let actual = &row(&rows, path).actual_path;
            assert_eq!(Path::new(actual).parent(), Some(Path::new(folder)));
            let target = self.fixture.root.join(actual);
            assert_eq!(&fs::read(&target)?, bytes);
            assert_eq!(fs::read(target.with_extension("lrc"))?, lyrics);
            assert!(!self.fixture.root.join(path).try_exists()?);
        }
        for stage in &self.stages {
            assert!(!stage.try_exists()?);
        }
        Ok(())
    }

    async fn cancel(&self) -> Result<()> {
        let route = format!("/api/jobs/{}/cancel", self.job.id);
        let (status, body) = self.fixture.request("POST", &route, Value::Null).await?;
        ensure!(status.is_success(), "cancel: {status} {body}");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let current = self
                    .fixture
                    .store
                    .snapshot(&self.job.id)
                    .await?
                    .context("job")?;
                if current.status == JobStatus::Cancelled {
                    return anyhow::Ok(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?
    }

    async fn resume(&self) -> Result<()> {
        let route = format!("/api/jobs/{}/resume", self.job.id);
        let (status, body) = self.fixture.request("POST", &route, Value::Null).await?;
        ensure!(status.is_success(), "resume: {status} {body}");
        Ok(())
    }
}

#[tokio::test]
async fn late_foreign_release_forces_both_staged_tracks_to_replan() -> Result<()> {
    let staged = Staged::start(Duration::ZERO).await?;
    let folder = staged.fixture.root.join(TARGET);
    let foreign = folder.join("foreign.wav");
    release_track(&foreign, album_tags("Foreign", 1, 3), FOREIGN)?;
    let original = fs::read(&foreign)?;
    flock(&staged.lock, FlockOperation::Unlock)?;
    staged
        .assert_moved(&format!("{TARGET} (2)"), LYRICS)
        .await?;
    assert_eq!(fs::read_dir(folder)?.count(), 1);
    assert_eq!(fs::read(foreign)?, original);
    Ok(())
}

#[tokio::test]
async fn restored_mtime_does_not_hide_a_changed_source_release() -> Result<()> {
    let staged = Staged::start(Duration::ZERO).await?;
    let fixture = &staged.fixture;
    let peer = fixture.root.join(TARGET).join("peer.wav");
    release_track(&peer, album_tags("Peer", 1, 3), RELEASE)?;
    let path = fixture.root.join(INPUTS[1]);
    let original = path.metadata()?;
    let offset = staged.originals[1]
        .windows(RELEASE.len())
        .position(|bytes| bytes == RELEASE.as_bytes())
        .context("missing release id")?;
    let file = fs::OpenOptions::new().write(true).open(&path)?;
    file.write_all_at(FOREIGN.as_bytes(), offset as u64)?;
    file.set_modified(original.modified()?)?;
    drop(file);
    let edited = fs::read(&path)?;
    flock(&staged.lock, FlockOperation::Unlock)?;
    let (job, rows) = fixture.finish(&staged.job.id).await?;
    assert_eq!(job.updated, 2, "{rows:?}");
    let first = fixture.root.join(&row(&rows, INPUTS[0]).actual_path);
    let second = fixture.root.join(&row(&rows, INPUTS[1]).actual_path);
    assert_eq!(first.parent(), peer.parent());
    assert_eq!(
        second,
        fixture.root.join(format!("{TARGET} (2)/1-02 - Second.wav"))
    );
    assert_eq!(second.metadata()?.ino(), original.ino());
    assert_eq!(fs::read(&second)?, edited);
    assert_eq!(fs::read(second.with_extension("lrc"))?, LYRICS);
    assert_eq!(fs::read(first.with_extension("lrc"))?, LYRICS);
    Ok(())
}

#[tokio::test]
async fn locked_private_copies_time_out_without_moving_originals() -> Result<()> {
    let staged = Staged::start(Duration::from_secs(2)).await?;
    let mut locks = Vec::new();
    for stage in &staged.stages {
        let lock = fs::File::open(stage)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        locks.push(lock);
    }
    flock(&staged.lock, FlockOperation::Unlock)?;
    let fixture = &staged.fixture;
    let stats = format!("/api/jobs/{}/stats", staged.job.id);
    let (_, body) = fixture.request("GET", &stats, Value::Null).await?;
    assert_eq!(body["file_waiting"]["count"], 2, "{body}");
    let (job, rows) = fixture.finish(&staged.job.id).await?;
    assert_eq!(
        (job.skipped, job.updated, job.failed),
        (2, 0, 0),
        "{rows:?}"
    );
    for (path, bytes) in INPUTS.iter().zip(&staged.originals) {
        let result = row(&rows, path);
        assert_eq!(result.reason.as_deref(), Some("file_busy_timeout"));
        assert_eq!(result.actual_path, *path);
        assert_eq!(&fs::read(fixture.root.join(path))?, bytes);
        assert!(fixture.store.file_intent(&job.id, path).await?.is_none());
    }
    assert_eq!(fs::read(fixture.root.join("Inbox/01.lrc"))?, LYRICS);
    assert_eq!(fs::read_dir(fixture.root.join(TARGET))?.count(), 0);
    assert_eq!(fs::read_dir(fixture.root.join("Inbox"))?.count(), 3);
    for lock in locks {
        flock(&lock, FlockOperation::Unlock)?;
    }
    Ok(())
}

#[tokio::test]
async fn resumed_group_rechecks_lyrics_even_when_size_and_mtime_match() -> Result<()> {
    let staged = Staged::start(Duration::ZERO).await?;
    let fixture = &staged.fixture;
    staged.cancel().await?;
    flock(&staged.lock, FlockOperation::Unlock)?;
    assert_eq!(fs::read_dir(fixture.root.join(TARGET))?.count(), 0);
    let lyrics = fixture.root.join("Inbox/01.lrc");
    let before = lyrics.metadata()?;
    let edited = b"[00:01.00]Fresh";
    fs::write(&lyrics, edited)?;
    fs::File::open(&lyrics)?.set_modified(before.modified()?)?;
    assert_eq!(lyrics.metadata()?.ino(), before.ino());
    assert_eq!(lyrics.metadata()?.len(), before.len());
    staged.resume().await?;
    staged.assert_moved(TARGET, edited).await
}

#[tokio::test]
async fn published_audio_retains_its_lyric_proof_through_timeout_and_cancellation() -> Result<()> {
    let staged = Staged::start(Duration::from_secs(2)).await?;
    let fixture = &staged.fixture;
    let audio = fixture.root.join(TARGET).join("1-01 - First.mp3");
    let lyric = audio.with_extension("lrc");
    let stage_inode = staged.stages[0].metadata()?.ino();
    fs::rename(fixture.root.join(INPUTS[0]), &audio)?;
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let job = fixture
                .store
                .snapshot(&staged.job.id)
                .await?
                .context("job")?;
            if job.skipped == 1 {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    staged.cancel().await?;
    flock(&staged.lock, FlockOperation::Unlock)?;
    assert!(
        fixture
            .store
            .file_intent(&staged.job.id, INPUTS[0])
            .await?
            .is_some()
    );
    assert!(!staged.stages[1].try_exists()?);
    assert_eq!(fs::read(&staged.stages[0])?, LYRICS);
    assert!(!lyric.try_exists()?);
    staged.resume().await?;
    let (job, rows) = fixture.finish(&staged.job.id).await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 1, 0),
        "{rows:?}"
    );
    assert_eq!(
        row(&rows, INPUTS[1]).reason.as_deref(),
        Some("file_busy_timeout")
    );
    assert_eq!(fs::read(audio)?, staged.originals[0]);
    assert_eq!(fs::read(&lyric)?, LYRICS);
    assert_eq!(lyric.metadata()?.ino(), stage_inode);
    assert_eq!(fs::read(fixture.root.join(INPUTS[1]))?, staged.originals[1]);
    assert_eq!(fs::read(fixture.root.join("Inbox/01.lrc"))?, LYRICS);
    Ok(())
}
