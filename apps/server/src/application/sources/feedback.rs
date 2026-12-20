use anyhow::Result;
use tokio::task::spawn_blocking;

use super::Application;
use crate::{
    domain::sources::FileEventKind,
    infrastructure::{filesystem::activity::entry_stamp, monitor::WatchEvent},
};

impl Application {
    /// Only the published entry and its notification window can establish ownership.
    pub(super) async fn own_event(&self, event: &WatchEvent) -> Result<bool> {
        let writes = &self.activity.publications;
        let window = event.window;
        let Some(receipt) = writes
            .receipt(&event.path, window.first_at, window.last)
            .await
        else {
            return Ok(false);
        };
        let from = if let Some(from) = &event.from {
            let Some(source) = writes.receipt(from, window.first_at, window.last).await else {
                return Ok(false);
            };
            // Separate, unrelated publications are not a rename pair.
            if source.after.is_some()
                || !source
                    .before
                    .as_ref()
                    .zip(receipt.arrival.as_ref().or(receipt.after.as_ref()))
                    .is_some_and(|(old, new)| old.same_after_move(new))
            {
                return Ok(false);
            }
            Some((from.clone(), source))
        } else {
            None
        };
        let root = self.root.clone();
        let path = event.path.clone();
        let writes = writes.clone();
        let kind = event.kind;
        spawn_blocking(move || {
            if let Some((from, source)) = from
                && entry_stamp(&root, &from)?.is_some()
            {
                writes.invalidate(&from, &source);
                return Ok(false);
            }
            let current = entry_stamp(&root, &path)?;
            let owned = match (&receipt.after, &current) {
                (None, None) => matches!(kind, FileEventKind::Moved | FileEventKind::Deleted),
                (Some(expected), Some(found)) if kind != FileEventKind::Deleted => {
                    // Populating a new directory changes its size and times.
                    // Its children must each have their own receipt.
                    if expected.directory() && kind != FileEventKind::Modified {
                        receipt.arrival.is_some() && expected.same_directory(found)
                    } else {
                        expected == found
                    }
                }
                _ => false,
            };
            if !owned {
                // Reusing a vacated name also retires the old removal proof.
                writes.invalidate(&path, &receipt);
            }
            Ok(owned)
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Duration};

    use super::*;
    use crate::{
        domain::{
            jobs::ItemStatus, media::Media, organization::AttachmentPolicy, tagging::TagValues,
        },
        infrastructure::{
            audio::tagging,
            filesystem::{activity, attachments, identity, links, merge_audio},
            monitor::{self, EventWindow},
            providers::Providers,
            storage::Store,
        },
    };
    use FileEventKind::*;

    async fn library() -> Result<(tempfile::TempDir, Application)> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("in"))?;
        fs::create_dir(root.join("out"))?;
        let app = Application::start(
            root,
            Store::connect("sqlite::memory:").await?,
            Providers::new()?,
        );
        Ok((temp, app))
    }

    fn event(kind: FileEventKind, path: &str) -> WatchEvent {
        WatchEvent {
            source_id: "library".into(),
            path: path.into(),
            from: None,
            kind,
            directory: false,
            candidates: Vec::new(),
            window: EventWindow::now(),
        }
    }

    #[tokio::test]
    async fn resumed_tag_respects_locks_and_only_acknowledges_an_existing_exchange() -> Result<()> {
        use crate::{
            application::{Operation, queue::Deferred, queued},
            domain::{
                jobs::{JobKind, JobStatus},
                tagging::TagField,
            },
            infrastructure::discovery,
        };

        for published in [false, true] {
            let (_temp, mut app) = library().await?;
            app.queue.wait_ready().await;
            app.store = Store::connect("sqlite::memory:").await?;
            app.telemetry = crate::application::telemetry::Telemetry::new(app.store.clone());
            let key = app.inventory_root_key()?;
            let path = "in/song.wav";
            let root = &app.root;
            fs::write(root.join(path), b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x04\0\0\0\0\0\0\0")?;
            let original = identity(root, path)?;
            let mut job = queued(JobKind::Tag, "in".into())?;
            job.status = JobStatus::Running;
            job.tagging.fields = vec![TagField::Title, TagField::Artwork, TagField::Lyrics];
            job.tagging.overwrite = true;
            app.store.create_scoped(&job, key).await?;
            let (inspected, observed) =
                tagging::inspect_selected(root, path, &original, &job.tagging, None)?;
            app.register_file_read(&job.id, path, path, None, observed, inspected.media.clone())
                .await?;
            let input = app.store.job_inventory_input(&job.id, path).await?.unwrap();
            let input = app
                .store
                .inventory_input(key, &input.file.id)
                .await?
                .unwrap();
            let values = TagValues {
                title: Some("New title".into()),
                ..Default::default()
            };
            let tagging::Plan::Write(mut intent) =
                tagging::plan_selected(root, path, &inspected, &values, &job.tagging, None)?
            else {
                anyhow::bail!("expected a tag write");
            };
            intent.inventory = Some(input.file.clone());
            while intent.output_identity().is_none() {
                let tagging::Step::Checkpoint(next) = tagging::advance(root, &intent)? else {
                    anyhow::bail!("expected private staging");
                };
                intent = next;
            }
            let stage = intent.recovery_stage()?;
            if published {
                assert!(matches!(
                    tagging::advance(root, &intent)?,
                    tagging::Step::Done(_)
                ));
            }
            assert!(
                app.store
                    .update_tag_locks(key, &input, &[], &job.tagging.fields)
                    .await?
            );
            let payload = serde_json::to_string(&intent)?;
            app.store.save_intent(&job.id, path, &payload).await?;
            let before = identity(root, path)?;
            let result = app
                .apply(&job, path.into(), Operation::restore(job.kind, &payload)?)
                .await;
            if published {
                result?;
                assert_ne!(before, original);
                assert_eq!(
                    app.store.inventory_path(key, path).await?.unwrap().identity,
                    discovery::observe_file(root, path, &before)?.identity
                );
            } else {
                assert!(result.unwrap_err().is::<Deferred>());
                assert_eq!(before, original);
                app.tag(&job, path.into(), path.into(), &original).await?;
                assert!(!app.own_event(&event(Modified, path)).await?);
            }
            assert_eq!(identity(root, path)?, before);
            assert!(!root.join(stage).exists());
            assert!(app.store.file_intent(&job.id, path).await?.is_none());
            let rows = app.store.items(&job.id, 0, 2, None).await?;
            assert_eq!(rows.len(), 1);
            assert!(rows[0].missing.is_empty() || published);
            assert_eq!(
                rows[0].status,
                if published {
                    ItemStatus::Updated
                } else {
                    ItemStatus::Unchanged
                }
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn move_pair_survives_tag_exchange_but_not_external_reuse() -> Result<()> {
        let (_temp, app) = library().await?;
        let root = &app.root;
        let source = "in/song.wav";
        let target = "out/Album/Disc/01.wav";
        // Mono PCM with two samples.
        fs::write(root.join(source), b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x04\0\0\0\0\0\0\0")?;
        fs::write(root.join("in/song.lrc"), "lyrics")?;
        let merge_audio::Plan::Ready(intent) = merge_audio::prepare(
            root,
            source,
            &Media::default(),
            "out",
            target,
            &identity(root, source)?,
        )?
        else {
            anyhow::bail!("expected a move");
        };
        let (mut evidence, _) = intent.activity(root)?;
        let moved = app.activity.publications.scope(|| {
            let result =
                merge_audio::apply(root, &intent, Some(&mut evidence), &mut |_| unreachable!())?;
            app.activity.record_own(root, evidence);
            anyhow::Ok(result)
        })?;
        assert_eq!(moved.status, ItemStatus::Updated);
        let mut pair = event(Moved, target);
        pair.from = Some(source.into());
        assert!(app.own_event(&pair).await?);
        assert!(app.own_event(&event(Deleted, source)).await?);
        assert!(app.own_event(&event(Moved, source)).await?);
        assert!(app.own_event(&event(Created, target)).await?);
        assert!(
            app.own_event(&event(Moved, "out/Album/Disc/01.lrc"))
                .await?
        );
        let mut wrong_pair = pair.clone();
        wrong_pair.from = Some("in/song.lrc".into());
        assert!(!app.own_event(&wrong_pair).await?);
        for directory in ["out/Album", "out/Album/Disc"] {
            let mut created = event(Created, directory);
            created.directory = true;
            assert!(app.own_event(&created).await?);
            assert!(app.own_event(&event(Modified, directory)).await?);
        }

        let original = identity(root, target)?;
        let values = TagValues {
            title: Some("New title".into()),
            ..Default::default()
        };
        let tagging::Plan::Write(mut tag) = tagging::plan(root, target, &original, &values, true)?
        else {
            anyhow::bail!("expected a tag exchange");
        };
        loop {
            match app
                .activity
                .publications
                .scope(|| tagging::advance(root, &tag))?
            {
                tagging::Step::Checkpoint(next) => tag = next,
                tagging::Step::Done(item) => {
                    assert_eq!(item.status, ItemStatus::Updated);
                    break;
                }
            }
        }
        assert!(!original.same_file(&identity(root, target)?));
        assert!(app.own_event(&pair).await?);
        assert!(app.own_event(&event(Modified, target)).await?);
        let mut lyric = event(Modified, "out/Album/Disc/01.lrc");
        lyric.candidates.push(target.into());
        fs::write(root.join(&lyric.path), "external lyrics")?;
        assert!(!app.own_event(&lyric).await?);
        fs::write(root.join(source), "external track")?;
        assert!(!app.own_event(&pair).await?);
        assert!(!app.own_event(&event(Created, source)).await?);
        fs::remove_file(root.join(source))?;
        assert!(!app.own_event(&event(Deleted, source)).await?);
        let version = monitor::version(root, target)?;
        let audio = root.join(target);
        let mtime = audio.metadata()?.modified()?;
        let mut bytes = fs::read(&audio)?;
        bytes[44] ^= 1;
        fs::write(&audio, bytes)?;
        fs::File::options()
            .write(true)
            .open(&audio)?
            .set_modified(mtime)?;
        assert_eq!(version, monitor::version(root, target)?);
        assert!(!app.own_event(&event(Modified, target)).await?);
        Ok(())
    }

    #[tokio::test]
    async fn attachment_and_link_are_scoped_to_their_verified_names() -> Result<()> {
        let (_temp, app) = library().await?;
        let root = &app.root;
        let source = "in/Info.txt";
        let target = "out/Info.txt";
        fs::write(root.join(source), "notes")?;
        let mut attachment = attachments::prepare(
            root,
            "in",
            "out",
            source,
            &identity(root, source)?,
            AttachmentPolicy::Best,
        )?;
        while let attachments::Step::Checkpoint(next) = app.activity.publications.scope(|| {
            attachments::advance(root, &attachment, &mut |path, old, new| {
                app.activity.record_entry(path, old, new);
            })
        })? {
            attachment = *next;
        }
        let mut pair = event(Moved, target);
        pair.from = Some(source.into());
        assert!(app.own_event(&pair).await?);
        fs::write(root.join("out/download.done"), "external")?;
        assert!(!app.own_event(&event(Created, "out/download.done")).await?);
        fs::rename(root.join(target), root.join("out/old"))?;
        fs::write(root.join(target), "notes")?;
        assert!(!app.own_event(&pair).await?);

        let path = "in/track.flac";
        let link = "out/Artist/track.flac";
        fs::write(root.join(path), "track")?;
        let links::Preparation::Ready(mut intent) =
            links::prepare_create(root, link, "out", path, &identity(root, path)?)?
        else {
            anyhow::bail!("expected a new link");
        };
        while let links::Step::Checkpoint(next) = app
            .activity
            .publications
            .scope(|| links::advance(root, &intent))?
        {
            intent = next;
        }
        assert!(app.own_event(&event(Created, "out/Artist")).await?);
        assert!(app.own_event(&event(Moved, link)).await?);
        assert!(!app.own_event(&event(Modified, path)).await?);
        fs::rename(root.join("out/Artist"), root.join("out/previous"))?;
        fs::create_dir(root.join("out/Artist"))?;
        assert!(!app.own_event(&event(Created, "out/Artist")).await?);
        Ok(())
    }

    #[tokio::test]
    async fn pending_publication_needs_confirmation_and_has_a_delivery_limit() -> Result<()> {
        let (_temp, app) = library().await?;
        let path = "in/track.flac";
        let pending = app
            .activity
            .publications
            .scope(|| activity::publishing(path));
        fs::write(app.root.join(path), "track")?;
        let mut notification = event(Created, path);
        let confirm = async {
            tokio::task::yield_now().await;
            pending.confirm(None, entry_stamp(&app.root, path)?);
            anyhow::Ok(())
        };
        let (owned, ()) = tokio::try_join!(app.own_event(&notification), confirm)?;
        assert!(owned);
        notification.window.last += Duration::from_secs(30);
        assert!(!app.own_event(&notification).await?);
        let mut earlier = event(Modified, path);
        earlier.window.first_at -= 30_000;
        assert!(!app.own_event(&earlier).await?);
        let other = "in/other.flac";
        let failed = app
            .activity
            .publications
            .scope(|| activity::publishing(other));
        fs::write(app.root.join(other), "foreign")?;
        drop(failed);
        assert!(!app.own_event(&event(Created, other)).await?);
        Ok(())
    }

    #[tokio::test]
    #[cfg_attr(target_os = "macos", ignore = "requires access to macOS FSEvents")]
    async fn native_archive_notifications_leave_the_external_marker() -> Result<()> {
        use crate::infrastructure::monitor::Monitor;
        let (_temp, app) = library().await?;
        let root = &app.root;
        let source = "in/song.flac";
        let target = "out/Album/01.flac";
        fs::write(root.join(source), "audio")?;
        fs::write(root.join("in/song.lrc"), "lyrics")?;
        let merge_audio::Plan::Ready(intent) = merge_audio::prepare(
            root,
            source,
            &Media::default(),
            "out",
            target,
            &identity(root, source)?,
        )?
        else {
            anyhow::bail!("expected a move");
        };
        let (mut evidence, _) = intent.activity(root)?;
        let (mut monitor, mut events) = Monitor::new()?;
        monitor.register("library", root, "")?;
        assert_eq!(monitor.failure("library"), None);
        let moved = app.activity.publications.scope(|| {
            let result =
                merge_audio::apply(root, &intent, Some(&mut evidence), &mut |_| unreachable!())?;
            app.activity.record_own(root, evidence);
            anyhow::Ok(result)
        })?;
        assert_eq!(moved.status, ItemStatus::Updated);
        fs::write(root.join("in/download.done"), "done")?;
        let mut found = (false, false);
        tokio::time::timeout(Duration::from_secs(6), async {
            while let Some(batch) = events.recv().await {
                for event in batch {
                    let marker = event.path == "in/download.done";
                    assert_eq!(app.own_event(&event).await?, !marker, "{event:?}");
                    found.0 |= marker;
                    found.1 |= event.path == target || event.path == source;
                }
                if found == (true, true) {
                    break;
                }
            }
            anyhow::Ok(())
        })
        .await??;
        assert_eq!(found, (true, true));
        Ok(())
    }
}
