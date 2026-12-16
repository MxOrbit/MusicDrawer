use std::{fs, os::unix::fs::symlink};

use notify::event::{
    AccessKind, AccessMode, CreateKind, DataChange, Flag, ModifyKind, RemoveKind, RenameMode,
};
use notify::{Event, EventKind};
use tempfile::tempdir;
use tokio::time::timeout;

use super::*;
use FileEventKind::*;

fn rename(mode: RenameMode, path: PathBuf) -> Event {
    Event::new(EventKind::Modify(ModifyKind::Name(mode))).add_path(path)
}

#[test]
#[cfg(target_os = "macos")]
fn removal_of_a_preexisting_file_with_a_stale_creation_flag_is_one_event() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = root.join("before.wav");
    fs::write(&path, "audio")?;
    let queue = WatchQueue::new(&root, "");
    let wake = Notify::new();
    fs::remove_file(&path)?;
    for kind in [
        EventKind::Create(CreateKind::File),
        EventKind::Remove(RemoveKind::File),
    ] {
        queue.on_event(Ok(Event::new(kind).add_path(path.clone())), &wake);
    }
    let events = queue.collect("source", &wake);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, Deleted);
    Ok(())
}

#[test]
fn inotify_cookies_and_combined_paths_produce_one_move_per_operation() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path().canonicalize()?;
    let incoming = root.join("incoming");
    fs::create_dir(&incoming)?;
    fs::create_dir(incoming.join("album.mp3"))?;
    fs::write(incoming.join("final.flac"), "audio")?;
    let queue = WatchQueue::new(&root, "incoming");
    let wake = Notify::new();
    for (cookie, mode, path) in [
        (1, RenameMode::From, "old.wav"),
        (2, RenameMode::From, "staged"),
        (1, RenameMode::To, "final.flac"),
        (2, RenameMode::To, "album.mp3"),
    ] {
        queue.on_event(
            Ok(rename(mode, incoming.join(path)).set_tracker(cookie)),
            &wake,
        );
    }
    queue.on_event(
        Ok(rename(RenameMode::Both, incoming.join("staged"))
            .add_path(incoming.join("album.mp3"))
            .set_tracker(2)),
        &wake,
    );
    queue.on_event(
        Ok(rename(RenameMode::Both, incoming.join("first.part"))
            .add_path(incoming.join("last.done"))),
        &wake,
    );
    let events = queue.collect("source", &wake);
    assert_eq!(events.len(), 3, "{events:?}");
    assert!(events.iter().all(|event| event.kind == Moved));
    assert_eq!(events[0].path, "incoming/final.flac");
    assert_eq!(events[0].from.as_deref(), Some("incoming/old.wav"));
    assert_eq!(
        events[0].candidates,
        ["incoming/final.flac", "incoming/old.wav"]
    );
    assert!(events[1].directory && events[1].candidates.is_empty());
    assert_eq!(events[2].path, "incoming/last.done");
    assert_eq!(events[2].from.as_deref(), Some("incoming/first.part"));
    Ok(())
}

#[test]
fn write_burst_keeps_each_kind_and_first_and_last_times() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path().canonicalize()?;
    let queue = WatchQueue::new(&root, "");
    let wake = Notify::new();
    let send =
        |kind, name: &str| queue.on_event(Ok(Event::new(kind).add_path(root.join(name))), &wake);
    let write = EventKind::Modify(ModifyKind::Data(DataChange::Content));
    send(
        EventKind::Access(AccessKind::Close(AccessMode::Read)),
        "seen.mp3",
    );
    send(write, ".musicdrawer-audio.tmp");
    send(write, "../outside.flac");
    send(EventKind::Create(CreateKind::File), ".cache/anything.part");
    let between = Instant::now();
    send(write, ".cache/anything.part");
    send(
        EventKind::Access(AccessKind::Close(AccessMode::Write)),
        ".cache/anything.part",
    );
    send(EventKind::Remove(RemoveKind::File), ".cache/anything.part");
    send(write, "plain");
    send(write, "plain");
    send(EventKind::Remove(RemoveKind::Folder), "removed.mp3");
    let events = queue.collect("source", &wake);
    assert_eq!(events.len(), 4, "{events:?}");
    assert_eq!(events[0].kind, Created);
    assert_eq!(events[0].path, ".cache/anything.part");
    assert!(events[0].window.first <= between && events[0].window.last >= between);
    assert_eq!(events[1].kind, Deleted);
    assert_eq!(events[2].kind, Modified);
    assert!(events[3].directory);
    assert!(events.iter().all(|event| event.candidates.is_empty()));
    Ok(())
}

#[test]
fn lyrics_and_public_attachments_route_to_exact_audio_only() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path().canonicalize()?;
    let album = root.join("Album");
    for directory in ["Album/CD1", "Album/Scans/600dpi", "Album/unrelated"] {
        fs::create_dir_all(root.join(directory))?;
    }
    for track in ["song.wav", "song.mp3", "CD1/one.flac", "unrelated/two.mp3"] {
        fs::write(album.join(track), "audio")?;
    }
    fs::write(root.join("outside.flac"), "audio")?;
    symlink("song.mp3", album.join("song.flac"))?;
    fs::write(album.join("song.en.lrc"), "translation")?;
    let queue = WatchQueue::new(&root, "Album");
    let wake = Notify::new();
    let affected = |kind, name: &str| {
        queue.on_event(Ok(Event::new(kind).add_path(album.join(name))), &wake);
        let mut events = queue.collect("source", &wake);
        assert_eq!(events.len(), 1, "{:?}", queue.failure());
        events.remove(0).candidates
    };
    let created = EventKind::Create(CreateKind::File);
    let deleted = EventKind::Remove(RemoveKind::File);
    let write = EventKind::Modify(ModifyKind::Data(DataChange::Content));
    assert_eq!(
        affected(write, "song.en.lrc"),
        ["Album/song.mp3", "Album/song.wav"]
    );
    fs::write(album.join("song.en.flac"), "literal")?;
    let displaced = ["Album/song.en.flac", "Album/song.mp3", "Album/song.wav"];
    assert_eq!(affected(created, "song.en.flac"), displaced);
    assert_eq!(affected(write, "song.en.flac"), ["Album/song.en.flac"]);
    assert_eq!(affected(write, "song.en.lrc"), ["Album/song.en.flac"]);
    fs::remove_file(album.join("song.en.flac"))?;
    assert_eq!(affected(deleted, "song.en.flac"), displaced);
    assert!(affected(write, "song.flac").is_empty());
    assert!(affected(write, "done").is_empty());
    fs::write(album.join("Scans/600dpi/front.JPG"), "picture")?;
    let shared = ["Album/CD1/one.flac", "Album/song.mp3", "Album/song.wav"];
    assert_eq!(affected(write, "Scans/600dpi/front.JPG"), shared);
    assert_eq!(affected(deleted, "booklet.pdf"), shared);
    fs::write(
        album.join("one.cue"),
        "FILE \"CD1/one.flac\" WAVE\nFILE \"../outside.flac\" WAVE\n",
    )?;
    assert_eq!(affected(write, "one.cue"), ["Album/CD1/one.flac"]);
    Ok(())
}

#[test]
fn native_and_local_overflow_report_lost_events() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path().canonicalize()?;
    let wake = Notify::new();
    for native in [true, false] {
        let queue = WatchQueue::new(&root, "");
        let write = |name: &str| {
            queue.on_event(
                Ok(Event::new(EventKind::Create(CreateKind::File)).add_path(root.join(name))),
                &wake,
            )
        };
        write("start.done");
        if native {
            queue.on_event(
                Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)),
                &wake,
            );
        } else {
            for index in 0..notifications::MAX_CHANGES {
                write(&format!("{index}.part"));
            }
        }
        write("during-gap.done");
        assert!(queue.failure().unwrap().contains("overflow"));
        assert!(queue.collect("source", &wake).is_empty());
    }
    Ok(())
}

async fn receive(
    events: &mut MonitorEvents,
    path: &str,
    kind: FileEventKind,
) -> Result<WatchEvent> {
    let mut batch = timeout(Duration::from_secs(6), events.recv())
        .await
        .with_context(|| format!("waiting for {path} {kind:?}"))?
        .context("watch closed")?;
    assert_eq!(batch.len(), 1, "{batch:?}");
    let event = batch.pop().unwrap();
    assert_eq!(event.source_id, "test");
    assert_eq!(event.path, format!("incoming/{path}"), "{event:?}");
    assert_eq!(event.kind, kind, "{event:?}");
    Ok(event)
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "requires access to macOS FSEvents")]
async fn native_files_markers_lyrics_and_directories() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path().canonicalize()?;
    let incoming = root.join("incoming");
    fs::create_dir(&incoming)?;
    fs::write(incoming.join("song.mp3"), "audio")?;
    let (mut monitor, mut events) = Monitor::new()?;
    monitor.register("test", &root, "incoming")?;
    assert_eq!(monitor.failure("test"), None);
    fs::write(incoming.join("song.mp3"), "edited")?;
    assert_eq!(
        receive(&mut events, "song.mp3", Modified).await?.candidates,
        ["incoming/song.mp3"]
    );
    fs::write(incoming.join("download.part"), "first")?;
    assert!(
        receive(&mut events, "download.part", Created)
            .await?
            .candidates
            .is_empty()
    );
    fs::write(incoming.join("download.part"), "second")?;
    receive(&mut events, "download.part", Modified).await?;
    fs::rename(
        incoming.join("download.part"),
        incoming.join("download.done"),
    )?;
    let moved = receive(&mut events, "download.done", Moved).await?;
    assert_eq!(moved.from.as_deref(), Some("incoming/download.part"));
    fs::remove_file(incoming.join("download.done"))?;
    receive(&mut events, "download.done", Deleted).await?;
    fs::write(incoming.join("song.zh-Hant.VtT"), "WEBVTT\n")?;
    assert_eq!(
        receive(&mut events, "song.zh-Hant.VtT", Created)
            .await?
            .candidates,
        ["incoming/song.mp3"]
    );
    fs::remove_file(incoming.join("song.zh-Hant.VtT"))?;
    assert_eq!(
        receive(&mut events, "song.zh-Hant.VtT", Deleted)
            .await?
            .candidates,
        ["incoming/song.mp3"]
    );
    fs::create_dir(incoming.join("folder.mp3"))?;
    assert!(receive(&mut events, "folder.mp3", Created).await?.directory);
    fs::rename(incoming.join("folder.mp3"), incoming.join("renamed"))?;
    let moved = receive(&mut events, "renamed", Moved).await?;
    assert!(moved.directory && moved.candidates.is_empty());
    assert_eq!(moved.from.as_deref(), Some("incoming/folder.mp3"));
    fs::remove_dir(incoming.join("renamed"))?;
    assert!(receive(&mut events, "renamed", Deleted).await?.directory);
    drop(monitor);
    assert!(events.recv().await.is_none());
    Ok(())
}

#[tokio::test]
#[cfg_attr(target_os = "macos", ignore = "requires access to macOS FSEvents")]
async fn native_recovery_and_reregistration_only_deliver_new_events() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path().canonicalize()?;
    let incoming = root.join("incoming");
    fs::create_dir(&incoming)?;
    let (mut monitor, mut events) = Monitor::new()?;
    monitor.register("test", &root, "incoming")?;
    let old = monitor.shared.sources.lock().unwrap()["test"].clone();
    let old_queue = old.native.lock().unwrap().as_ref().unwrap().queue.clone();
    fs::write(incoming.join("pending.flac"), "pending")?;
    monitor.unregister("test");
    fs::write(incoming.join("paused.flac"), "paused")?;
    monitor.register("test", &root, "incoming")?;
    old_queue.on_event(
        Ok(Event::new(EventKind::Create(CreateKind::File)).add_path(incoming.join("late.flac"))),
        &monitor.shared.wake,
    );
    let stale = old_queue.collect("test", &monitor.shared.wake);
    assert!(!stale.is_empty());
    events.work = Some(tokio::spawn(async move {
        vec![SourceChanges {
            source: old,
            events: stale,
        }]
    }));
    fs::write(incoming.join("fresh.mp3"), "fresh")?;
    receive(&mut events, "fresh.mp3", Created).await?;

    fs::rename(&incoming, root.join("old"))?;
    let mut wait_health = async |failed: bool| {
        timeout(Duration::from_secs(8), async {
            while monitor.failure("test").is_some() != failed {
                let received = timeout(Duration::from_millis(100), events.recv()).await;
                assert!(received.is_err(), "unexpected events: {received:?}");
            }
        })
        .await
    };
    wait_health(true).await?;
    fs::create_dir(&incoming)?;
    fs::write(incoming.join("offline.mp3"), "offline")?;
    wait_health(false).await?;
    fs::write(incoming.join("online.mp3"), "online")?;
    receive(&mut events, "online.mp3", Created).await?;
    Ok(())
}
