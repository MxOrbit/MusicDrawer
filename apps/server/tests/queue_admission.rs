#[allow(dead_code)]
#[path = "job_queue/fixture.rs"]
mod fixture;

use std::fs;

use anyhow::{Context, Result};
use axum::http::StatusCode;
use fixture::{DATE, Fixture, QueueNode, Search, TITLE, eventually, lock_audio, tag_request};
use lofty::{
    config::WriteOptions,
    prelude::{Accessor, TagExt},
    tag::ItemKey,
};
use musicdrawer::domain::jobs::RunState;
use musicdrawer::domain::{
    inventory::FileScanResult,
    jobs::{Job, JobStatus},
    refinement::RefinementFile,
    stats::{Provider, ProviderWaiting},
};
use rustix::fs::{FlockOperation, flock};
use serde::Deserialize;
use serde_json::{Value, json};

#[tokio::test]
async fn root_track_archive_cannot_overtake_root_album_archive() -> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    let first = "Inbox/A waiting/first.wav";
    let later = "Inbox/Z later/second.wav";
    let archived = "Albums/Later release (2005)/second.wav";
    let stolen_target = "Tracks/Taken/second.wav";
    f.wav(first, TITLE, Some("Artist"), None)?;
    f.wav(later, TITLE, Some("Artist"), None)?;
    let mut later_tags = fixture::tags(TITLE, Some("Artist"), None);
    later_tags.set_album("Later release".into());
    later_tags.insert_text(ItemKey::ReleaseDate, "2005".into());
    later_tags.save_to_path(f.root.join(later), WriteOptions::default())?;
    fs::create_dir(f.root.join("Albums"))?;
    fs::create_dir(f.root.join("Tracks"))?;

    let album = f
        .submit(json!({
            "kind":"archive_music","directory":"",
            "archive_music":{"albums":{
                "destination":"Albums","directory_template":"{album} ({date})",
                "lookup_release_date":true,"catalogs":["discogs"]
            }}
        }))
        .await?;
    eventually("first album's Discogs response to be held", || async {
        Ok((f.catalog.requests() == 1).then_some(()))
    })
    .await?;
    // The same job may publish the ready album while the first one is still
    // looking up its date. Both paths remain reserved against other jobs.
    eventually("the ready album to move during the lookup", || async {
        Ok(f.root.join(archived).is_file().then_some(()))
    })
    .await?;
    assert!(!f.root.join(later).exists());
    assert!(f.root.join(first).is_file());

    let tracks = f.submit(track_archive("", "Tracks")).await?;
    let observation = eventually("a root blocker or an out-of-order physical move", || async {
        let tracks_status = f.status(&tracks).await?.status;
        if !f.root.join(archived).is_file() || !f.root.join(first).is_file() || tracks_status.is_terminal() {
            anyhow::bail!(
                "root tracks became {tracks_status:?} while album is {:?}; archived={} target={}; tracks={:?}",
                f.status(&album).await?.status,
                f.root.join(archived).exists(),
                f.root.join(stolen_target).exists(),
                f.items(&tracks).await?
            );
        }
        let response = f.get::<Vec<QueueNode>>("/api/queue").await;
        Ok(response.ok().filter(|nodes| {
            nodes.iter().any(|node| {
                node.job_id == tracks.id && node.blockers.iter().any(|blocker| blocker.id == album.id)
            })
        }))
    })
    .await?;
    assert!(!observation.is_empty());
    f.wait_blockers(&tracks, &[&album]).await?;
    assert_eq!(frozen_input_count(&f, &tracks).await?, 0);
    assert!(!f.root.join(stolen_target).exists());

    let newcomer = "Inbox/late-arrival.wav";
    f.wav(newcomer, TITLE, Some("Artist"), Some(DATE))?;
    f.catalog.release();
    let done = f.finished(&album, JobStatus::Completed).await?;
    let album_rows = f.items(&album).await?;
    assert_eq!(done.updated, 2, "{album_rows:?}");
    let moved = album_rows
        .into_iter()
        .find(|item| item.result.path == later)
        .context("earlier album processed its later member")?;
    assert_eq!(moved.result.actual_path, archived);

    let done = f.finished(&tracks, JobStatus::Completed).await?;
    assert_eq!(done.updated, 3, "{:?}", f.items(&tracks).await?);
    let rows = f.items(&tracks).await?;
    assert!(rows.iter().any(|row| {
        row.result.path == moved.result.actual_path && row.result.actual_path == stolen_target
    }));
    assert!(rows.iter().any(|row| row.result.path == newcomer));
    assert!(!rows.iter().any(|row| row.result.path == later));
    Ok(())
}

#[tokio::test]
async fn blockers_form_fifo_chain_and_cancelling_middle_releases_only_its_dependents() -> Result<()>
{
    let f = Fixture::new(Search::Cooldown(600)).await?;
    f.wav("A/stalled.wav", TITLE, None, None)?;
    f.wav("AB/free.wav", TITLE, Some("Artist"), Some(DATE))?;
    f.wav("Library/readable.wav", TITLE, Some("Artist"), Some(DATE))?;

    let first = f.submit(tag_request("A", &["date"])).await?;
    let provider = provider_wait(&f, &first).await?;
    assert_eq!(provider.paths, ["A/stalled.wav"]);

    let middle = f.submit(track_archive("A", "Library")).await?;
    assert_conflict(&f.wait_blockers(&middle, &[&first]).await?, "A", "A");

    let last = f
        .submit(json!({"kind":"scan","directory":"Library"}))
        .await?;
    assert_conflict(
        &f.wait_blockers(&last, &[&middle]).await?,
        "Library",
        "Library",
    );
    assert_eq!(frozen_input_count(&f, &middle).await?, 0);

    let sibling_prefix = f.submit(rename_request("AB", "{title}")).await?;
    assert_eq!(
        f.finished(&sibling_prefix, JobStatus::Completed)
            .await?
            .updated,
        1
    );
    assert!(f.root.join("AB/Song.wav").is_file());
    f.wait_blockers(&last, &[&middle]).await?;

    f.cancel(&middle).await?;
    f.finished(&middle, JobStatus::Cancelled).await?;
    f.finished(&last, JobStatus::Completed).await?;
    assert_eq!(f.items(&last).await?[0].result.path, "Library/readable.wav");
    eventually("the first job still waits on its locked file", || async {
        Ok((f.status(&first).await?.run_status.state == RunState::Waiting).then_some(()))
    })
    .await?;
    assert!(f.root.join("A/stalled.wav").is_file());
    assert_eq!(f.catalog.requests(), 1);
    f.cancel(&first).await?;
    f.finished(&first, JobStatus::Cancelled).await?;
    Ok(())
}

#[tokio::test]
async fn removing_one_of_two_blockers_preserves_other_and_parent_child_scope() -> Result<()> {
    let f = Fixture::new(Search::Reply).await?;
    let one = "A/child/one.wav";
    let two = "B/two.wav";
    f.wav(one, TITLE, Some("Artist"), Some(DATE))?;
    f.wav(two, TITLE, Some("Artist"), Some(DATE))?;
    let lock_one = lock_audio(&f.root.join(one))?;
    let lock_two = lock_audio(&f.root.join(two))?;
    let first = f.submit(rename_request("A/child", "{title}")).await?;
    f.wait_reason(&first, one, "file_busy").await?;
    let second = f.submit(rename_request("B", "{title}")).await?;
    f.wait_reason(&second, two, "file_busy").await?;

    let ancestor = f.submit(json!({"kind":"scan","directory":"A"})).await?;
    assert_conflict(
        &f.wait_blockers(&ancestor, &[&first]).await?,
        "A",
        "A/child",
    );
    f.cancel(&ancestor).await?;
    f.finished(&ancestor, JobStatus::Cancelled).await?;

    let last = f.submit(json!({"kind":"scan","directory":""})).await?;
    f.wait_blockers(&last, &[&first, &second]).await?;
    f.cancel(&first).await?;
    f.finished(&first, JobStatus::Cancelled).await?;
    f.wait_blockers(&last, &[&second]).await?;
    flock(lock_one, FlockOperation::Unlock)?;
    flock(lock_two, FlockOperation::Unlock)?;
    assert_eq!(f.finished(&second, JobStatus::Completed).await?.updated, 1);
    f.finished(&last, JobStatus::Completed).await?;
    assert!(
        f.items(&last)
            .await?
            .iter()
            .any(|row| row.result.path == "B/Song.wav")
    );
    assert!(f.root.join(one).is_file());
    Ok(())
}

#[tokio::test]
async fn explicit_root_target_blocks_other_target_and_descendant_source() -> Result<()> {
    let f = Fixture::new(Search::Reply).await?;
    let one = "A/one.wav";
    f.wav(one, TITLE, Some("Artist"), Some(DATE))?;
    f.wav("AB/two.wav", TITLE, Some("Artist"), Some(DATE))?;
    f.wav("C/child/three.wav", TITLE, Some("Artist"), Some(DATE))?;
    let lock = lock_audio(&f.root.join(one))?;
    let first = f.submit(track_archive("A", "")).await?;
    f.wait_reason(&first, one, "file_busy").await?;

    let same_target = f.submit(track_archive("AB", "")).await?;
    assert_conflict(&f.wait_blockers(&same_target, &[&first]).await?, "", "");
    // Cancel the middle item so only the root target can explain this blocking edge.
    f.cancel(&same_target).await?;
    f.finished(&same_target, JobStatus::Cancelled).await?;
    let descendant = f
        .submit(json!({"kind":"scan","directory":"C/child"}))
        .await?;
    assert_conflict(
        &f.wait_blockers(&descendant, &[&first]).await?,
        "C/child",
        "",
    );
    f.cancel(&first).await?;
    f.finished(&first, JobStatus::Cancelled).await?;
    f.finished(&descendant, JobStatus::Completed).await?;
    flock(lock, FlockOperation::Unlock)?;
    assert!(f.root.join(one).is_file());
    Ok(())
}

#[tokio::test]
async fn selected_rename_waits_for_the_destination_covering_its_disc_cue() -> Result<()> {
    let f = Fixture::new(Search::Reply).await?;
    let held = "Previous/held.wav";
    let selected = "Record/a.wav";
    f.wav(held, TITLE, Some("Artist"), Some(DATE))?;
    f.wav(selected, TITLE, Some("Artist"), Some(DATE))?;
    let file = scan_file_id(&f, selected).await?;
    let disc = f.root.join("Record/CD2");
    fs::create_dir(&disc)?;
    let sheet = disc.join("list.cue");
    fs::write(&sheet, "FILE ../a.wav WAVE\n")?;
    let lock = lock_audio(&f.root.join(held))?;
    let first = f.submit(track_archive("Previous", "Record/CD2")).await?;
    f.wait_reason(&first, held, "file_busy").await?;
    let rename = f
        .submit(json!({
            "kind":"archive_music","selection":{"mode":"files","ids":[file]},
            "archive_music":in_place_archive("{title}")
        }))
        .await?;
    assert_conflict(
        &f.wait_blockers(&rename, &[&first]).await?,
        "Record",
        "Record/CD2",
    );
    assert_eq!(fs::read_to_string(&sheet)?, "FILE ../a.wav WAVE\n");
    assert!(f.root.join(selected).is_file());
    f.cancel(&first).await?;
    f.finished(&first, JobStatus::Cancelled).await?;
    assert_eq!(f.finished(&rename, JobStatus::Completed).await?.updated, 1);
    assert!(fs::read_to_string(&sheet)?.contains("../Song.wav"));
    flock(lock, FlockOperation::Unlock)?;
    Ok(())
}

#[tokio::test]
async fn group_link_directory_blocks_its_readers_but_explicit_files_default_is_not_root()
-> Result<()> {
    let f = Fixture::new(Search::Reply).await?;
    let grouped = "Inbox/one.wav";
    let independent = "Other/two.wav";
    f.wav(grouped, TITLE, Some("Artist"), Some(DATE))?;
    f.wav(independent, TITLE, Some("Artist"), Some(DATE))?;
    fs::create_dir(f.root.join("Grouped"))?;
    fs::create_dir(f.root.join("Extras"))?;
    let file_id = scan_file_id(&f, independent).await?;
    let lock = lock_audio(&f.root.join(grouped))?;

    let group = f
        .submit(json!({
            "kind":"archive_music","directory":"Inbox",
            "archive_music":{"albums":{"destination":"Grouped","release_mode":"link","additional_directory":"Extras"}}
        }))
        .await?;
    f.wait_reason(&group, grouped, "file_busy").await?;
    let reader = f
        .submit(json!({"kind":"scan","directory":"Extras"}))
        .await?;
    assert_conflict(
        &f.wait_blockers(&reader, &[&group]).await?,
        "Extras",
        "Extras",
    );

    let selected = f
        .submit(json!({
            "kind":"archive_music","selection":{"mode":"files","ids":[file_id]},
            "archive_music":in_place_archive("{title}")
        }))
        .await?;
    assert_eq!(
        f.finished(&selected, JobStatus::Completed).await?.updated,
        1
    );
    f.wait_blockers(&reader, &[&group]).await?;
    assert!(f.root.join("Other/Song.wav").is_file());
    f.cancel(&group).await?;
    f.finished(&group, JobStatus::Cancelled).await?;
    f.finished(&reader, JobStatus::Completed).await?;
    flock(lock, FlockOperation::Unlock)?;
    Ok(())
}

#[tokio::test]
async fn library_delete_can_finish_during_a_tag_lookup_on_the_same_track() -> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    let path = "Inbox/hold.wav";
    f.wav(path, TITLE, None, None)?;
    let id = scan_file_id(&f, path).await?;
    let tag = f.submit(tag_request("", &["date"])).await?;
    eventually("tag lookup", || async {
        Ok((f.catalog.requests() == 1).then_some(()))
    })
    .await?;

    let scope = json!({"kind": "tracks", "ids": [id]});
    let preview: Value = f
        .post(
            "/api/library/deletions/preview",
            scope.clone(),
            StatusCode::OK,
        )
        .await?;
    let delete: Job = f
        .post(
            "/api/library/deletions",
            json!({
                "scope": scope,
                "confirmation_id": preview["confirmation_id"],
                "fingerprint": preview["fingerprint"],
            }),
            StatusCode::ACCEPTED,
        )
        .await?;
    f.finished(&delete, JobStatus::Completed).await?;
    assert!(!f.root.join(path).exists());
    f.catalog.release();
    f.finished(&tag, JobStatus::Completed).await?;
    assert_eq!(
        f.items(&tag).await?[0].result.reason.as_deref(),
        Some("source_file_changed")
    );
    assert!(f.intent(&tag, path).await?.is_none());
    assert!(!f.root.join(path).exists());
    Ok(())
}

#[tokio::test]
async fn singleton_bulk_edit_queues_but_disjoint_single_edit_runs_and_related_single_waits()
-> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    let held = "Inbox/hold.wav";
    let single = "Inbox/single.wav";
    let bulk = "Inbox/bulk.wav";
    f.wav(held, TITLE, None, None)?;
    f.wav(single, TITLE, Some("Artist"), Some(DATE))?;
    f.wav(bulk, TITLE, Some("Artist"), Some(DATE))?;
    let held_id = scan_file_id(&f, held).await?;
    let single_id = scan_file_id(&f, single).await?;
    let bulk_id = scan_file_id(&f, bulk).await?;
    let held_before = f.bytes(held)?;
    let bulk_before = f.bytes(bulk)?;
    let prior = f.submit(tag_request("Inbox", &["date"])).await?;
    eventually("tag lookup on hold.wav", || async {
        Ok((f.catalog.requests() == 1).then_some(()))
    })
    .await?;

    let queued = submit_refinement(
        &f,
        json!({"kind":"bulk_patch","file_ids":[bulk_id],"patch":{"set":{"title":"Bulk edit"}}}),
    )
    .await?;
    f.wait_blockers(&queued, &[&prior]).await?;
    let edited = submit_single_edit(&f, &single_id, "Single edit").await?;
    assert_eq!(f.finished(&edited, JobStatus::Completed).await?.updated, 1);
    let related = submit_single_edit(&f, &held_id, "Related single edit").await?;
    f.wait_reason(&related, held, "waiting_for_task").await?;
    assert_eq!(f.bytes(held)?, held_before);
    assert_eq!(f.bytes(bulk)?, bulk_before);
    f.wait_blockers(&queued, &[&prior]).await?;

    f.cancel(&prior).await?;
    f.finished(&prior, JobStatus::Cancelled).await?;
    assert_eq!(f.finished(&queued, JobStatus::Completed).await?.updated, 1);
    assert_eq!(f.finished(&related, JobStatus::Completed).await?.updated, 1);
    for (id, title) in [
        (&held_id, "Related single edit"),
        (&single_id, "Single edit"),
        (&bulk_id, "Bulk edit"),
    ] {
        assert_eq!(
            refinement_file(&f, id).await?.tags.title.as_deref(),
            Some(title)
        );
    }
    assert_eq!(f.catalog.requests(), 1);
    Ok(())
}

#[tokio::test]
async fn earlier_source_rename_never_waits_for_a_tag_job_queued_behind_it() -> Result<()> {
    let f = Fixture::new(Search::Reply).await?;
    let path = "Inbox/unnumbered.wav";
    f.wav(path, TITLE, None, None)?;
    let source: Value = f
        .post(
            "/api/sources",
            json!({
                "directory":"Inbox","grace_seconds":0,
                "plans":[
                    {"id":"archive","name":"Archive","steps":[{"id":"rename","mode":"scan",
                        "task":{"kind":"inline","config":{"kind":"archive_music","archive_music":in_place_archive("{track} - {title}")}}}],
                        "triggers":[{"id":"daily","schedule":{"kind":"daily","time":"03:00","timezone":"UTC"}}]},
                    {"id":"tag","name":"Tag","steps":[{"id":"track","mode":"whole_directory",
                        "task":{"kind":"inline","config":{"kind":"tag","tagging":fixture::tagging(&["track"])}}}],
                        "triggers":[{"id":"daily","schedule":{"kind":"daily","time":"03:00","timezone":"UTC"}}]}
                ]
            }),
            StatusCode::CREATED,
        )
        .await?;
    let id = source["id"].as_str().context("source ID")?;
    let lock = lock_audio(&f.root.join(path))?;
    let rename: Job = f
        .post(
            &format!("/api/sources/{id}/plans/archive/triggers/daily/run?revision=1"),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    f.wait_reason(&rename, path, "file_busy").await?;
    let tag: Job = f
        .post(
            &format!("/api/sources/{id}/plans/tag/triggers/daily/run?revision=1"),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    f.wait_blockers(&tag, &[&rename]).await?;
    assert_eq!(f.catalog.requests(), 0);

    flock(lock, FlockOperation::Unlock)?;
    let done = f.finished(&rename, JobStatus::Completed).await?;
    assert_eq!(
        (done.updated, done.missing_tags),
        (0, 1),
        "{:?}",
        f.items(&rename).await?
    );
    let row = &f.items(&rename).await?[0].result;
    assert_eq!(row.actual_path, path);
    assert_eq!(row.missing, ["track"]);
    assert_eq!(f.finished(&tag, JobStatus::Completed).await?.updated, 1);
    assert!(f.root.join(path).is_file());
    assert!(!f.root.join("Inbox/03 - Song.wav").exists());
    Ok(())
}

#[tokio::test]
async fn failed_predecessor_releases_its_destination_to_the_next_job() -> Result<()> {
    let f = Fixture::new(Search::Pause).await?;
    f.wav("Inbox/stalled.wav", TITLE, None, None)?;
    f.wav("Library/keep.wav", TITLE, Some("Artist"), Some(DATE))?;
    fs::create_dir(f.root.join("Inbox/Disappearing"))?;
    let first = f.submit(tag_request("Inbox", &["date"])).await?;
    eventually("tag lookup to hold the source range", || async {
        Ok((f.catalog.requests() == 1).then_some(()))
    })
    .await?;

    let failing = f
        .submit(track_archive("Inbox/Disappearing", "Library"))
        .await?;
    f.wait_blockers(&failing, &[&first]).await?;
    let next = f
        .submit(json!({"kind":"scan","directory":"Library"}))
        .await?;
    f.wait_blockers(&next, &[&failing]).await?;
    fs::remove_dir(f.root.join("Inbox/Disappearing"))?;
    f.cancel(&first).await?;
    f.finished(&first, JobStatus::Cancelled).await?;
    let failed = f.finished(&failing, JobStatus::Failed).await?;
    assert_eq!(failed.reason.as_deref(), Some("directory_unavailable"));
    f.finished(&next, JobStatus::Completed).await?;
    assert_eq!(f.items(&next).await?[0].result.path, "Library/keep.wav");
    Ok(())
}

#[tokio::test]
async fn resumed_unindexed_rename_rejects_a_replacement_but_reads_in_place_edits() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    for replace in [true, false] {
        let f = Fixture::new(Search::Reply).await?;
        let input = "Inbox/held.wav";
        let path = f.root.join(input);
        f.wav(input, TITLE, Some("Artist"), Some(DATE))?;
        let lock = lock_audio(&path)?;
        let inode = lock.metadata()?.ino();
        let rename = f.submit(rename_request("Inbox", "{title}")).await?;
        f.wait_reason(&rename, input, "file_busy").await?;
        assert!(
            f.store
                .job_inventory_input(&rename.id, input)
                .await?
                .is_none()
        );
        f.cancel(&rename).await?;
        assert!(f.finished(&rename, JobStatus::Cancelled).await?.can_resume);
        if replace {
            f.wav(
                "Other/replacement.wav",
                "Foreign",
                Some("Artist"),
                Some(DATE),
            )?;
            fs::rename(f.root.join("Other/replacement.wav"), &path)?;
        } else {
            f.wav(input, "Updated", Some("Artist"), Some(DATE))?;
        }
        assert_eq!(path.metadata()?.ino() != inode, replace);
        let bytes = f.bytes(input)?;
        flock(lock, FlockOperation::Unlock)?;
        let resumed: Job = f
            .post(
                &format!("/api/jobs/{}/resume", rename.id),
                Value::Null,
                StatusCode::ACCEPTED,
            )
            .await?;
        let finished = f.finished(&resumed, JobStatus::Completed).await?;
        let rows = f.items(&resumed).await?;
        assert_eq!(rows.len(), 1);
        if replace {
            assert_eq!((finished.updated, finished.skipped), (0, 1), "{rows:?}");
            assert_eq!(
                rows[0].result.reason.as_deref(),
                Some("source_file_changed")
            );
            assert_eq!(f.bytes(input)?, bytes);
            assert!(!f.root.join("Inbox/Foreign.wav").exists());
        } else {
            assert_eq!(finished.updated, 1, "{rows:?}");
            assert_eq!(f.bytes("Inbox/Updated.wav")?, bytes);
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_later_move_of_an_unrelated_replacement_cannot_rebind_a_cancelled_job() -> Result<()> {
    let f = Fixture::new(Search::Reply).await?;
    let input = "Inbox/held.wav";
    f.wav(input, TITLE, Some("Artist"), Some(DATE))?;
    let lock = lock_audio(&f.root.join(input))?;
    let pending = f.submit(rename_request("Inbox", "{title}")).await?;
    f.wait_reason(&pending, input, "file_busy").await?;
    f.cancel(&pending).await?;
    assert!(f.finished(&pending, JobStatus::Cancelled).await?.can_resume);
    f.wav(
        "Other/replacement.wav",
        "Foreign",
        Some("Artist"),
        Some(DATE),
    )?;
    fs::rename(f.root.join("Other/replacement.wav"), f.root.join(input))?;
    flock(lock, FlockOperation::Unlock)?;

    let mover = f.submit(rename_request("Inbox", "{artist}")).await?;
    assert_eq!(f.finished(&mover, JobStatus::Completed).await?.updated, 1);
    let moved = f.bytes("Inbox/Artist.wav")?;
    assert!(
        f.store
            .job_inventory_input(&pending.id, input)
            .await?
            .is_none()
    );
    let resumed: Job = f
        .post(
            &format!("/api/jobs/{}/resume", pending.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    let finished = f.finished(&resumed, JobStatus::Completed).await?;
    assert_eq!((finished.updated, finished.skipped), (0, 1));
    assert_eq!(
        f.items(&resumed).await?[0].result.reason.as_deref(),
        Some("source_file_changed")
    );
    assert_eq!(f.bytes("Inbox/Artist.wav")?, moved);
    assert!(!f.root.join("Inbox/Foreign.wav").exists());
    Ok(())
}

#[tokio::test]
async fn resumed_job_joins_behind_new_blocker_and_keeps_its_frozen_paths() -> Result<()> {
    let f = Fixture::new(Search::Reply).await?;
    let input = "Inbox/hold.wav";
    let late = "Inbox/late.wav";
    f.wav(input, TITLE, None, None)?;
    let lock = lock_audio(&f.root.join(input))?;
    let rename = f
        .submit(rename_request("Inbox", "{track} - {title}"))
        .await?;
    f.wait_reason(&rename, input, "file_busy").await?;
    assert_eq!(frozen_input_count(&f, &rename).await?, 1);
    let tag = f.submit(tag_request("Inbox", &["track"])).await?;
    f.wait_blockers(&tag, &[&rename]).await?;
    f.cancel(&rename).await?;
    assert!(f.finished(&rename, JobStatus::Cancelled).await?.can_resume);
    f.wait_reason(&tag, input, "file_busy").await?;
    f.wav(late, TITLE, Some("Artist"), Some(DATE))?;

    let resumed: Job = f
        .post(
            &format!("/api/jobs/{}/resume", rename.id),
            Value::Null,
            StatusCode::ACCEPTED,
        )
        .await?;
    assert_eq!(resumed.id, rename.id);
    f.wait_queue_node(&resumed, &[&tag]).await?;
    assert_eq!(frozen_input_count(&f, &resumed).await?, 1);
    flock(lock, FlockOperation::Unlock)?;

    assert_eq!(f.finished(&tag, JobStatus::Completed).await?.updated, 1);
    assert_eq!(f.finished(&resumed, JobStatus::Completed).await?.updated, 1);
    assert_eq!(f.items(&resumed).await?[0].result.path, input);
    assert!(f.root.join("Inbox/03 - Song.wav").is_file());
    assert!(f.root.join(late).is_file());
    Ok(())
}

#[test]
fn restarting_rebuilds_fifo_for_already_queued_conflicts() -> Result<()> {
    let before = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let input = "Inbox/hold.wav";
    let (temp, lock, first, middle, last) = before.block_on(async {
        let f = Fixture::new(Search::Reply).await?;
        f.wav(input, TITLE, Some("Artist"), Some(DATE))?;
        f.wav("Library/keep.wav", TITLE, Some("Artist"), Some(DATE))?;
        let lock = lock_audio(&f.root.join(input))?;
        let first = f.submit(rename_request("Inbox", "{title}")).await?;
        f.wait_reason(&first, input, "file_busy").await?;
        let middle = f.submit(track_archive("Inbox", "Library")).await?;
        f.wait_blockers(&middle, &[&first]).await?;
        let last = f
            .submit(json!({"kind":"scan","directory":"Library"}))
            .await?;
        f.wait_blockers(&last, &[&middle]).await?;
        anyhow::Ok((f._temp.clone(), lock, first, middle, last))
    })?;
    drop(before);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let f = Fixture::open(temp, Search::Reply).await?;
            f.wait_blockers(&middle, &[&first]).await?;
            f.wait_blockers(&last, &[&middle]).await?;
            assert_eq!(frozen_input_count(&f, &middle).await?, 0);
            assert!(f.root.join(input).is_file());
            flock(lock, FlockOperation::Unlock)?;

            assert_eq!(f.finished(&first, JobStatus::Completed).await?.updated, 1);
            assert_eq!(f.finished(&middle, JobStatus::Completed).await?.updated, 1);
            f.finished(&last, JobStatus::Completed).await?;
            let rows = f.items(&last).await?;
            assert!(
                rows.iter()
                    .any(|row| row.result.path == "Library/Taken/Song.wav"),
                "{rows:?}"
            );
            Ok(())
        })
}

#[tokio::test]
async fn a_claim_rollback_blocks_only_conflicting_runs() -> Result<()> {
    let f = Fixture::new(Search::Reply).await?;
    f.wav("Stuck/one.wav", TITLE, Some("Artist"), Some(DATE))?;
    f.wav("Free/two.wav", TITLE, Some("Artist"), Some(DATE))?;
    sqlx::query(
        "CREATE TRIGGER reject_stuck_attempt BEFORE INSERT ON run_attempts
         WHEN EXISTS (SELECT 1 FROM jobs WHERE id = NEW.job_id AND directory = 'Stuck')
         BEGIN SELECT RAISE(ABORT, 'injected per-job claim rollback'); END",
    )
    .execute(&f.sql)
    .await?;
    let stuck = f.submit(json!({"kind":"scan","directory":"Stuck"})).await?;
    let conflicting = f.submit(tag_request("Stuck", &["date"])).await?;
    let free = f.submit(json!({"kind":"scan","directory":"Free"})).await?;
    f.finished(&free, JobStatus::Completed).await?;
    assert_eq!(f.status(&stuck).await?.run_status.state, RunState::Queued);
    assert!(f.store.job_attempts(&stuck.id).await?.is_empty());
    f.wait_blockers(&conflicting, &[&stuck]).await?;

    sqlx::query("DROP TRIGGER reject_stuck_attempt")
        .execute(&f.sql)
        .await?;
    f.finished(&stuck, JobStatus::Completed).await?;
    f.finished(&conflicting, JobStatus::Completed).await?;
    assert_eq!(f.store.job_attempts(&stuck.id).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn strict_duplicate_scan_can_finish_while_same_scope_library_scan_is_retrying() -> Result<()>
{
    let f = Fixture::new(Search::Reply).await?;
    f.wav("Inbox/one.wav", TITLE, Some("Artist"), Some(DATE))?;
    f.wav("Inbox/two.wav", TITLE, Some("Artist"), Some(DATE))?;
    sqlx::query(
        "CREATE TRIGGER hold_scan_results BEFORE INSERT ON job_items
         WHEN (SELECT kind FROM jobs WHERE id = NEW.job_id) = 'scan'
         BEGIN SELECT RAISE(ABORT, 'hold library scan results'); END",
    )
    .execute(&f.sql)
    .await?;
    let scan = f.submit(json!({"kind":"scan","directory":"Inbox"})).await?;
    eventually("library scan to hit the injected result retry", || async {
        let observed = f.status(&scan).await?;
        Ok(
            (observed.run_status.state == RunState::Waiting && observed.run_status.retry.is_some())
                .then_some(()),
        )
    })
    .await?;
    let duplicates = f
        .submit(json!({"kind":"find_duplicates","directory":"Inbox","duplicates":{"include_weak":false}}))
        .await?;
    let tag = f.submit(tag_request("Inbox", &["date"])).await?;
    f.finished(&duplicates, JobStatus::Completed).await?;
    let scan_status = f.status(&scan).await?.run_status;
    assert!(!scan_status.state.is_terminal());
    assert!(scan_status.retry.is_some());
    assert_eq!(f.items(&duplicates).await?.len(), 2);
    assert_eq!(f.catalog.requests(), 0);
    f.wait_blockers(&tag, &[&scan]).await?;
    sqlx::query("DROP TRIGGER hold_scan_results")
        .execute(&f.sql)
        .await?;
    f.finished(&scan, JobStatus::Completed).await?;
    assert_eq!(f.finished(&tag, JobStatus::Completed).await?.unchanged, 2);
    Ok(())
}

async fn scan_file_id(f: &Fixture, path: &str) -> Result<String> {
    let result: FileScanResult = f
        .post(
            "/api/library/scan-file",
            json!({"path":path}),
            StatusCode::OK,
        )
        .await?;
    Ok(result.file.context("scanned file")?.id)
}

async fn refinement_file(f: &Fixture, id: &str) -> Result<RefinementFile> {
    #[derive(Deserialize)]
    struct FileView {
        #[serde(flatten)]
        file: RefinementFile,
    }
    let view: FileView = f
        .get(&format!("/api/refinement/files?file_id={id}"))
        .await?;
    Ok(view.file)
}

async fn submit_single_edit(f: &Fixture, id: &str, title: &str) -> Result<Job> {
    let file = refinement_file(f, id).await?;
    submit_refinement(
        f,
        json!({
            "kind":"single_file","file_id":id,"revision":file.revision,
            "patch":{"set":{"title":title}}
        }),
    )
    .await
}

async fn submit_refinement(f: &Fixture, payload: Value) -> Result<Job> {
    let preview: Value = f
        .post("/api/refinement/preview", payload, StatusCode::OK)
        .await?;
    let id = preview["confirmation_id"]
        .as_str()
        .context("edit confirmation")?;
    f.post(
        "/api/refinement/jobs",
        json!({"confirmation_id":id}),
        StatusCode::ACCEPTED,
    )
    .await
}

fn in_place_archive(template: &str) -> Value {
    json!({"tracks":{
        "filename_template":template, "include_album_tracks":true,
        "custom_filename":true, "skip_missing_filename":true
    }})
}

fn rename_request(directory: &str, template: &str) -> Value {
    json!({"kind":"archive_music","directory":directory,"archive_music":in_place_archive(template)})
}

fn track_archive(directory: &str, destination: &str) -> Value {
    json!({
        "kind":"archive_music","directory":directory,
        "archive_music":{"tracks":{
            "destination":destination,"directory_template":"Taken","include_album_tracks":true
        }}
    })
}

fn assert_conflict(node: &QueueNode, path: &str, blocking_path: &str) {
    assert!(
        node.blockers
            .iter()
            .any(|blocker| blocker.path == path && blocker.blocking_path == blocking_path),
        "expected path {path:?} to conflict with {blocking_path:?}: {node:?}"
    );
}

async fn frozen_input_count(f: &Fixture, job: &Job) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM job_path_identities WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(&f.sql)
            .await?,
    )
}

async fn provider_wait(f: &Fixture, job: &Job) -> Result<ProviderWaiting> {
    #[derive(Deserialize)]
    struct Waits {
        job_id: String,
        provider_waiting: Vec<ProviderWaiting>,
    }
    eventually("Discogs cooldown in the global queue", || async {
        let nodes: Vec<Waits> = f.get("/api/queue").await?;
        Ok(nodes
            .into_iter()
            .find(|node| node.job_id == job.id)
            .and_then(|node| {
                node.provider_waiting
                    .into_iter()
                    .find(|wait| wait.provider == Provider::Discogs)
            }))
    })
    .await
}
