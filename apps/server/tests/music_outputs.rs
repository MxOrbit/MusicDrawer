#[path = "music_outputs/containers.rs"]
mod containers;
#[allow(dead_code)]
#[path = "console_refactor/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "music_archive/media.rs"]
mod media;
#[path = "music_outputs/recovery.rs"]
mod recovery;

use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use fixture::{Console, Library};
use media::{FIRST, SECOND, Song};
use musicdrawer::domain::{
    inventory::JobFile,
    jobs::{ItemStatus, Job, JobKind, JobStatus},
    organization::{ArchiveOutput, OutputConflict, ReleaseMode},
    stats::JobStatistics,
};
use serde_json::{Value, json};

const LYRICS: &[u8] = b"[00:01.00]English lyrics\n";
const SUBTITLES: &[u8] = b"1\n00:00:01,000 --> 00:00:02,000\nEnglish subtitle\n";

fn library() -> Result<Library> {
    let library = Library::new()?;
    for directory in ["Inbox", "Albums", "Singles"] {
        fs::create_dir(library.root.join(directory))?;
    }
    Ok(library)
}

fn archive(rules: Value) -> Value {
    json!({"kind":"archive_music", "directory":"Inbox", "archive_music":rules})
}

fn albums(output: ArchiveOutput) -> Value {
    json!({
        "destination":"Albums", "directory_template":"{album}",
        "lookup_release_date":false, "output":output
    })
}

fn tracks(output: ArchiveOutput, conflict: OutputConflict) -> Value {
    json!({
        "destination":"Singles", "directory_template":"", "filename_template":"{title}",
        "output":output, "conflict":conflict
    })
}

async fn run(app: &Console, request: Value) -> Result<(Job, Vec<JobFile>)> {
    let job = app.submit(request).await?;
    let job = app.finished(&job, JobStatus::Completed).await?;
    assert_eq!(job.kind, JobKind::ArchiveMusic);
    let stats: JobStatistics = app.get(&format!("/api/jobs/{}/stats", job.id)).await?;
    assert_eq!(stats.network_requests, 0, "{stats:?}");
    let rows = app.items(&job, &[("include_unchanged", "true")]).await?;
    assert_eq!(job.failed, 0, "{rows:?}");
    Ok((job, rows))
}

fn row<'a>(rows: &'a [JobFile], source: &str) -> Result<&'a JobFile> {
    rows.iter()
        .find(|row| row.result.path == source)
        .with_context(|| format!("Result for {source} missing in {rows:?}"))
}

fn assert_current(row: &JobFile, path: &str) -> Result<()> {
    assert_eq!(row.result.actual_path, path, "{row:?}");
    let current = row.current.as_ref().context("Expected current inventory")?;
    assert_eq!(current.path, path);
    assert_eq!(row.file_id.as_ref(), Some(&current.id));
    Ok(())
}

fn parts(audio: &Path) -> [PathBuf; 3] {
    [
        audio.to_path_buf(),
        audio.with_extension("en.lrc"),
        audio.with_extension("srt"),
    ]
}

fn add_sidecars(audio: &Path) -> Result<()> {
    fs::write(audio.with_extension("en.lrc"), LYRICS)?;
    fs::write(audio.with_extension("srt"), SUBTITLES)?;
    Ok(())
}

fn assert_absent(path: &Path) {
    let error = fs::symlink_metadata(path).expect_err("Expected missing directory entry");
    assert_eq!(error.kind(), ErrorKind::NotFound, "{path:?}: {error}");
}

fn assert_absent_unit(audio: &Path) {
    for path in parts(audio) {
        assert_absent(&path);
    }
}

/// Capture exact bytes and entry identities without following output links for identity.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    bytes: Vec<u8>,
    id: (u64, u64),
    alias: Option<PathBuf>,
}

impl Entry {
    fn read(path: &Path) -> Result<Self> {
        let attr = fs::symlink_metadata(path).with_context(|| format!("Stat {path:?}"))?;
        let alias = if attr.is_symlink() {
            Some(fs::read_link(path)?)
        } else {
            assert!(attr.is_file(), "{path:?}");
            None
        };
        Ok(Self {
            bytes: fs::read(path)?,
            id: (attr.dev(), attr.ino()),
            alias,
        })
    }
}

fn unit(audio: &Path) -> Result<Vec<Entry>> {
    parts(audio).iter().map(|path| Entry::read(path)).collect()
}

fn copied(source: &[Entry], output: &Path) -> Result<Vec<Entry>> {
    let copies = unit(output)?;
    for (original, copy) in source.iter().zip(&copies) {
        assert_eq!(copy.bytes, original.bytes, "{output:?}");
        assert_ne!(copy.id, original.id, "{output:?}");
        assert!(copy.alias.is_none(), "{output:?}");
    }
    Ok(copies)
}

fn linked(source: &Path, output: &Path, relative_parent: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for (input, target) in parts(source).iter().zip(parts(output)) {
        let alias = Entry::read(&target)?;
        let name = input.file_name().context("Expected source filename")?;
        assert_eq!(alias.alias, Some(relative_parent.join(name)), "{target:?}");
        assert_eq!(alias.bytes, fs::read(input)?, "{target:?}");
        assert!(fs::symlink_metadata(input)?.is_file(), "{input:?}");
        entries.push(alias);
    }
    Ok(entries)
}

#[tokio::test]
async fn folder_rules_copy_album_units_and_move_single_units() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    Song::album("Record", "Entry").write(&library, "Inbox/Record/member.wav")?;
    Song::loose("Solo").write(&library, "Inbox/single.wav")?;
    let album = library.root.join("Inbox/Record/member.wav");
    let single = library.root.join("Inbox/single.wav");
    add_sidecars(&album)?;
    add_sidecars(&single)?;
    let album_before = unit(&album)?;
    let single_before = unit(&single)?;
    app.scan("Inbox").await?;
    let album_id = app.file("Inbox/Record/member.wav").await?.id;
    let single_id = app.file("Inbox/single.wav").await?.id;

    let (job, rows) = run(
        &app,
        archive(json!({
            "albums":albums(ArchiveOutput::Copy),
            "tracks":tracks(ArchiveOutput::Move, OutputConflict::KeepBoth)
        })),
    )
    .await?;
    assert_eq!(
        (job.updated, job.skipped, rows.len()),
        (2, 0, 2),
        "{rows:?}"
    );
    let album_row = row(&rows, "Inbox/Record/member.wav")?;
    let single_row = row(&rows, "Inbox/single.wav")?;
    assert_current(album_row, "Inbox/Record/member.wav")?;
    assert_current(single_row, "Singles/Solo.wav")?;
    assert_eq!(album_row.file_id.as_ref(), Some(&album_id));
    assert_eq!(single_row.file_id.as_ref(), Some(&single_id));
    assert_eq!(unit(&album)?, album_before);
    copied(
        &album_before,
        &library.root.join("Albums/Record/member.wav"),
    )?;
    let copy = app.file("Albums/Record/member.wav").await?;
    assert_ne!(copy.id, album_id);
    assert_eq!(
        copy.media
            .context("Expected indexed copy tags")?
            .album
            .as_deref(),
        Some("Record")
    );
    assert_absent_unit(&single);
    assert_eq!(unit(&library.root.join("Singles/Solo.wav"))?, single_before);
    Ok(())
}

#[tokio::test]
async fn default_release_mode_copies_or_links_every_release_directly() -> Result<()> {
    for output in [ArchiveOutput::Copy, ArchiveOutput::Link] {
        let library = library()?;
        let app = library.start().await?;
        let ids = format!("{FIRST}\0{SECOND}");
        Song {
            release: Some(&ids),
            ..Song::album("Original\0Collection", "Song")
        }
        .write(&library, "Inbox/source.wav")?;
        let input = library.root.join("Inbox/source.wav");
        add_sidecars(&input)?;
        let before = unit(&input)?;

        let (job, rows) = run(&app, archive(json!({"albums":albums(output)}))).await?;
        assert_eq!(
            (job.updated, job.skipped, rows.len()),
            (1, 0, 1),
            "{rows:?}"
        );
        assert_current(&rows[0], "Inbox/source.wav")?;
        let primary = "Albums/Original/source.wav";
        let alternate = "Albums/Collection/source.wav";
        let saved = job
            .archive_music
            .context("Expected saved rule")?
            .albums
            .context("Expected album rule")?;
        assert_eq!(saved.output, output);
        match output {
            ArchiveOutput::Copy => {
                assert_eq!(saved.release_mode, ReleaseMode::Copy);
                assert_eq!(rows[0].result.copies.len(), 2, "{rows:?}");
                assert!(rows[0].result.links.is_empty(), "{rows:?}");
                let one = copied(&before, &library.root.join(primary))?;
                let two = copied(&before, &library.root.join(alternate))?;
                for (one, two) in one.iter().zip(two) {
                    assert_ne!(one.id, two.id);
                }
                assert_ne!(app.file(primary).await?.id, app.file(alternate).await?.id);
            }
            ArchiveOutput::Link => {
                assert_eq!(saved.release_mode, ReleaseMode::Link);
                assert_eq!(rows[0].result.links.len(), 2, "{rows:?}");
                assert!(rows[0].result.copies.is_empty(), "{rows:?}");
                for output in [primary, alternate] {
                    linked(&input, &library.root.join(output), Path::new("../../Inbox"))?;
                }
            }
            ArchiveOutput::Move => unreachable!("loop exercises non-moving output"),
        }
        assert_eq!(unit(&input)?, before);
    }
    Ok(())
}

#[tokio::test]
async fn selected_track_links_audio_and_sidecars_without_processing_its_peer() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let chosen = "Inbox/chosen.wav";
    Song::loose("Chosen").write(&library, chosen)?;
    let peer = Song::loose("Peer").write(&library, "Inbox/peer.wav")?;
    let input = library.root.join(chosen);
    add_sidecars(&input)?;
    let before = unit(&input)?;
    app.scan("Inbox").await?;
    let id = app.file(chosen).await?.id;
    let mut request = archive(json!({"tracks":tracks(ArchiveOutput::Link, OutputConflict::Skip)}));
    request["selection"] = json!({"mode":"files", "ids":[&id]});

    let (job, rows) = run(&app, request).await?;
    assert_eq!(
        (job.updated, job.skipped, rows.len()),
        (1, 0, 1),
        "{rows:?}"
    );
    assert_current(row(&rows, chosen)?, chosen)?;
    assert_eq!(rows[0].file_id.as_ref(), Some(&id));
    assert_eq!(rows[0].result.links, ["Singles/Chosen.wav"]);
    linked(
        &input,
        &library.root.join("Singles/Chosen.wav"),
        Path::new("../Inbox"),
    )?;
    assert_eq!(unit(&input)?, before);
    peer.check(&library, "Inbox/peer.wav")?;
    assert_absent_unit(&library.root.join("Singles/Peer.wav"));
    Ok(())
}

#[tokio::test]
async fn audio_or_lyric_conflicts_skip_or_keep_the_numbered_unit_across_reruns() -> Result<()> {
    for output in [ArchiveOutput::Copy, ArchiveOutput::Link] {
        for extension in ["wav", "en.lrc"] {
            let library = library()?;
            let app = library.start().await?;
            let source = "Inbox/source.wav";
            Song::loose("Solo").write(&library, source)?;
            let input = library.root.join(source);
            add_sidecars(&input)?;
            let before = unit(&input)?;
            let base = library.root.join("Singles/Solo.wav");
            let conflict = base.with_extension(extension);
            let numbered = library.root.join("Singles/Solo (2).wav");
            fs::write(&conflict, b"foreign content")?;
            let foreign = Entry::read(&conflict)?;

            let (skipped, rows) = run(
                &app,
                archive(json!({"tracks":tracks(output, OutputConflict::Skip)})),
            )
            .await?;
            assert_eq!(
                (skipped.updated, skipped.skipped, rows.len()),
                (0, 1, 1),
                "{rows:?}"
            );
            assert_eq!(rows[0].result.reason.as_deref(), Some("destination_exists"));
            assert_eq!(rows[0].result.status, ItemStatus::Skipped);
            let matching = app
                .items(&skipped, &[("reason", "destination_exists")])
                .await?;
            assert_eq!(matching.len(), 1);
            assert_current(&rows[0], source)?;
            for path in parts(&base).iter().filter(|path| **path != conflict) {
                assert_absent(path);
            }
            assert_absent_unit(&numbered);

            let request = archive(json!({"tracks":tracks(output, OutputConflict::KeepBoth)}));
            let (kept, rows) = run(&app, request.clone()).await?;
            assert_eq!(
                (kept.updated, kept.skipped, rows.len()),
                (1, 0, 1),
                "{rows:?}"
            );
            assert_current(row(&rows, source)?, source)?;
            assert_eq!(Entry::read(&conflict)?, foreign);
            let published = if output == ArchiveOutput::Copy {
                copied(&before, &numbered)?
            } else {
                linked(&input, &numbered, Path::new("../Inbox"))?
            };

            fs::remove_file(conflict)?;
            let (rerun, rows) = run(&app, request).await?;
            assert_eq!(
                (rerun.updated, rerun.skipped, rerun.unchanged, rows.len()),
                (0, 0, 1, 1),
                "{rows:?}"
            );
            assert_current(&rows[0], source)?;
            assert_eq!(unit(&numbered)?, published);
            assert_eq!(unit(&input)?, before);
            assert_absent_unit(&base);
            assert_absent_unit(&library.root.join("Singles/Solo (3).wav"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn secondary_releases_allocate_the_complete_unit_before_moving_audio() -> Result<()> {
    for release_mode in ["copy", "link"] {
        let library = library()?;
        let app = library.start().await?;
        let ids = format!("{FIRST}\0{SECOND}");
        Song {
            release: Some(&ids),
            ..Song::album("Original\0Collection", "Song")
        }
        .write(&library, "Inbox/song.wav")?;
        let source = library.root.join("Inbox/song.wav");
        add_sidecars(&source)?;
        let original = unit(&source)?;
        let primary = library.root.join("Albums/Original/song.wav");
        let folder = library.root.join("Albums/Collection");
        fs::create_dir(&folder)?;
        let foreign = folder.join("song.en.lrc");
        fs::write(&foreign, b"foreign lyrics")?;
        let occupant = Entry::read(&foreign)?;
        let mut rule = albums(ArchiveOutput::Move);
        rule["release_mode"] = json!(release_mode);
        let mut request = archive(json!({"albums":rule}));
        let (completed, _) = run(&app, request.clone()).await?;
        assert_eq!(completed.updated, 1);
        assert_eq!(unit(&primary)?, original);
        assert_eq!(Entry::read(&foreign)?, occupant);
        assert_absent(&folder.join("song.wav"));
        let numbered = folder.join("song (2).wav");
        let published = if release_mode == "copy" {
            copied(&original, &numbered)?
        } else {
            linked(&primary, &numbered, Path::new("../Original"))?
        };
        request["directory"] = json!("Albums");
        let (rerun, rows) = run(&app, request).await?;
        assert_eq!((rerun.updated, rerun.skipped), (0, 0), "{rows:?}");
        assert_eq!(unit(&numbered)?, published);
        assert_absent(&folder.join("song (3).wav"));
    }
    Ok(())
}

#[tokio::test]
async fn user_replaced_subtitle_reserves_the_whole_link_stem() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    Song::loose("Track").write(&library, "Inbox/song.wav")?;
    let input = library.root.join("Inbox/song.wav");
    add_sidecars(&input)?;
    let request = archive(json!({"tracks": tracks(ArchiveOutput::Link, OutputConflict::KeepBoth)}));
    run(&app, request.clone()).await?;
    let user = library.root.join("Singles/Track.srt");
    fs::remove_file(&user)?;
    fs::write(&user, b"chosen by the user")?;
    let before = Entry::read(&user)?;
    let output = library.root.join("Singles/Track (2).wav");
    run(&app, request.clone()).await?;
    let published = linked(&input, &output, Path::new("../Inbox"))?;
    let (again, rows) = run(&app, request).await?;
    assert_eq!(again.unchanged, 1, "{rows:?}");
    assert_eq!(unit(&output)?, published);
    assert_absent(&library.root.join("Singles/Track (3).wav"));
    assert_eq!(Entry::read(&user)?, before);
    Ok(())
}

#[tokio::test]
async fn recreates_missing_audio_at_the_owned_lyric_stem() -> Result<()> {
    for (policy, numbered) in [
        (OutputConflict::Skip, false),
        (OutputConflict::KeepBoth, false),
        (OutputConflict::KeepBoth, true),
    ] {
        let library = library()?;
        let app = library.start().await?;
        let source = "Inbox/song.wav";
        Song::loose("Solo").write(&library, source)?;
        let input = library.root.join(source);
        add_sidecars(&input)?;
        let before = unit(&input)?;
        let base = library.root.join("Singles/Solo.wav");
        let output = if numbered {
            fs::write(&base, b"temporary collision")?;
            "Singles/Solo (2).wav"
        } else {
            "Singles/Solo.wav"
        };
        let request = archive(json!({"tracks":tracks(ArchiveOutput::Link, policy)}));
        let (first, rows) = run(&app, request.clone()).await?;
        assert_eq!(first.updated, 1, "{rows:?}");
        assert_eq!(rows[0].result.links, [output]);
        let target = library.root.join(output);
        let initial = linked(&input, &target, Path::new("../Inbox"))?;
        if numbered {
            fs::remove_file(&base)?;
        }

        for rescan in [true, false, false] {
            fs::remove_file(&target)?;
            if rescan {
                app.scan("Singles").await?;
            }
            let (repaired, rows) = run(&app, request.clone()).await?;
            assert_eq!((repaired.updated, repaired.skipped), (1, 0), "{rows:?}");
            assert_eq!(rows[0].result.links, [output]);
            assert_current(&rows[0], source)?;
            assert_eq!(
                linked(&input, &target, Path::new("../Inbox"))?[1..],
                initial[1..]
            );
        }

        let repaired = unit(&target)?;
        let (again, rows) = run(&app, request).await?;
        assert_eq!((again.updated, again.unchanged), (0, 1), "{rows:?}");
        assert_eq!(unit(&target)?, repaired);
        assert_eq!(unit(&input)?, before);
        if numbered {
            assert_absent_unit(&base);
        } else {
            assert_absent_unit(&library.root.join("Singles/Solo (2).wav"));
        }
        for index in 3..=4 {
            assert_absent_unit(&library.root.join(format!("Singles/Solo ({index}).wav")));
        }
    }
    Ok(())
}

#[tokio::test]
async fn missing_audio_does_not_claim_a_foreign_lyric_or_occupied_stem() -> Result<()> {
    for obstruction in [
        "manual",
        "recreated",
        "physical",
        "extra",
        "same_stem",
        "parent",
        "source_replaced",
        "shared_source",
    ] {
        let library = library()?;
        let app = library.start().await?;
        Song::loose("Solo").write(&library, "Inbox/song.wav")?;
        let input = library.root.join("Inbox/song.wav");
        add_sidecars(&input)?;
        app.scan("Inbox").await?;
        let id = app.file("Inbox/song.wav").await?.id;
        let request = |conflict| {
            let mut rule = tracks(ArchiveOutput::Link, conflict);
            rule["directory_template"] = json!("Output");
            let mut request = archive(json!({"tracks":rule}));
            request["selection"] = json!({"mode":"files", "ids":[&id]});
            request
        };
        let base = library.root.join("Singles/Output/Solo.wav");
        let directory = base.parent().context("output directory")?;
        let lyric = base.with_extension("en.lrc");
        if obstruction == "manual" {
            fs::create_dir(directory)?;
        } else {
            run(&app, request(OutputConflict::Skip)).await?;
            fs::remove_file(&base)?;
        }
        let foreign = match obstruction {
            "manual" => {
                std::os::unix::fs::symlink("../../Inbox/song.en.lrc", &lyric)?;
                lyric
            }
            "recreated" | "physical" => {
                fs::rename(&lyric, directory.join("old.lrc"))?;
                if obstruction == "recreated" {
                    std::os::unix::fs::symlink("../../Inbox/song.en.lrc", &lyric)?;
                } else {
                    fs::write(&lyric, LYRICS)?;
                }
                lyric
            }
            "extra" => {
                let path = base.with_extension("zh.lrc");
                fs::write(&path, b"foreign lyrics")?;
                path
            }
            "same_stem" => {
                let path = base.with_extension("flac");
                fs::write(&path, b"foreign audio")?;
                path
            }
            "parent" => {
                let singles = library.root.join("Singles");
                let retired = library.root.join("Retired");
                fs::rename(&singles, &retired)?;
                fs::create_dir(&singles)?;
                fs::rename(retired.join("Output"), directory)?;
                lyric
            }
            "source_replaced" => {
                let original = input.with_extension("en.lrc");
                fs::rename(&original, library.root.join("old.lrc"))?;
                fs::write(&original, LYRICS)?;
                lyric
            }
            "shared_source" => {
                fs::write(input.with_extension("flac"), b"other audio")?;
                lyric
            }
            _ => unreachable!(),
        };
        let before = unit(&input)?;
        let entry = Entry::read(&foreign)?;
        let count = fs::read_dir(directory)?.count();
        let (skipped, rows) = run(&app, request(OutputConflict::Skip)).await?;
        assert_eq!(
            (skipped.updated, skipped.skipped),
            (0, 1),
            "{obstruction}: {rows:?}"
        );
        assert_eq!(rows[0].result.reason.as_deref(), Some("destination_exists"));
        assert_absent(&base);
        assert_eq!(fs::read_dir(directory)?.count(), count);

        let (kept, rows) = run(&app, request(OutputConflict::KeepBoth)).await?;
        assert_eq!(kept.updated, 1, "{obstruction}: {rows:?}");
        assert_eq!(rows[0].result.links, ["Singles/Output/Solo (2).wav"]);
        linked(
            &input,
            &directory.join("Solo (2).wav"),
            Path::new("../../Inbox"),
        )?;
        assert_absent(&base);
        assert_eq!(Entry::read(&foreign)?, entry);
        assert_eq!(unit(&input)?, before);
    }
    Ok(())
}
