use std::{fs, path::Path};

use anyhow::{Context, Result};
use musicdrawer::{
    domain::{jobs::ItemStatus, organization::ArchiveOutput},
    infrastructure::storage::Store,
};
use serde_json::{Value, json};

use super::{Entry, FIRST, Library, Song, albums, archive, assert_current, library, row, run};

fn request() -> Value {
    let mut album = albums(ArchiveOutput::Link);
    album["merge_albums"] = json!(false);
    archive(json!({"albums": album}))
}

fn target(library: &Library, source: &str, alias: &str) -> Result<Entry> {
    let path = library.root.join(alias);
    let entry = Entry::read(&path)?;
    let relative = entry.alias.as_ref().context("Expected a symbolic link")?;
    assert!(!relative.is_absolute());
    assert_eq!(fs::canonicalize(path)?, library.root.join(source));
    Ok(entry)
}

async fn assert_no_registration(library: &Library, job_id: &str, album: &str) -> Result<()> {
    let store = Store::connect(&library.database).await?;
    let root = store
        .root_key(job_id)
        .await?
        .context("Expected music root")?;
    assert!(
        store
            .album_by_path(&root, &album.to_lowercase())
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn a_single_track_reuses_its_link_on_both_reruns() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let source = "Inbox/a.wav";
    let original = Song::album("Album", "A").write(&library, source)?;
    let request = request();

    let (job, rows) = run(&app, request.clone()).await?;
    assert_eq!((job.updated, job.skipped, rows.len()), (1, 0, 1));
    let alias = "Albums/Album/a.wav";
    assert_eq!(rows[0].result.links, [alias]);
    let first = target(&library, source, alias)?;
    assert_no_registration(&library, &job.id, "Albums/Album").await?;

    for _ in 0..2 {
        let (job, rows) = run(&app, request.clone()).await?;
        assert_eq!(
            (job.updated, job.skipped, job.unchanged),
            (0, 0, 1),
            "{rows:?}"
        );
        assert_current(row(&rows, source)?, source)?;
        assert_eq!(target(&library, source, alias)?, first);
        assert_no_registration(&library, &job.id, "Albums/Album").await?;
    }
    assert_eq!(fs::read_dir(library.root.join("Albums"))?.count(), 1);
    original.check(&library, source)?;
    Ok(())
}

#[tokio::test]
async fn mixed_subfolder_keeps_the_loose_tracks_in_their_original_link_containers() -> Result<()> {
    for destination in ["Albums", "Inbox"] {
        let library = library()?;
        let app = library.start().await?;
        let mut request = request();
        request["archive_music"]["albums"]["destination"] = json!(destination);
        let mut tracks = Vec::new();
        for (name, title) in [("a", "Record"), ("b", "Other")] {
            let source = format!("Inbox/Set/{name}.wav");
            Song::album(title, name).write(&library, &source)?;
            tracks.push((source, format!("{destination}/{title}/{name}.wav")));
        }
        let (first, _) = run(&app, request.clone()).await?;
        assert_eq!(first.updated, 2);
        let published = tracks
            .iter()
            .map(|(source, alias)| target(&library, source, alias))
            .collect::<Result<Vec<_>>>()?;
        for _ in 0..2 {
            let (job, rows) = run(&app, request.clone()).await?;
            assert_eq!(
                (job.updated, job.skipped, job.unchanged),
                (0, 0, 2),
                "{rows:?}"
            );
            for ((source, alias), original) in tracks.iter().zip(&published) {
                assert_eq!(target(&library, source, alias)?, *original);
                assert_eq!(
                    row(&rows, source)?.result.links,
                    std::slice::from_ref(alias)
                );
            }
        }
        assert_eq!(
            fs::read_dir(library.root.join(destination))?.count(),
            if destination == "Inbox" { 3 } else { 2 }
        );
    }
    Ok(())
}

#[tokio::test]
async fn tracks_share_their_container_but_two_sets_of_the_same_release_stay_separate() -> Result<()>
{
    let library = library()?;
    let app = library.start().await?;
    let mut original = Vec::new();
    for directory in ["One", "Two"] {
        for (name, title) in [("a", "A"), ("b", "B")] {
            let path = format!("Inbox/{directory}/{name}.wav");
            let audio = Song {
                release: Some(FIRST),
                ..Song::album("Album", title)
            }
            .write(&library, &path)?;
            original.push((path, audio));
        }
    }
    let request = request();
    let (job, rows) = run(&app, request.clone()).await?;
    assert_eq!(
        (job.updated, job.skipped, rows.len()),
        (4, 0, 4),
        "{rows:?}"
    );

    let mut published = Vec::new();
    for (source, _) in &original {
        let item = row(&rows, source)?;
        assert_current(item, source)?;
        let [alias] = item.result.links.as_slice() else {
            anyhow::bail!("Expected one link for {source}: {item:?}");
        };
        published.push((alias.as_str(), target(&library, source, alias)?));
    }
    let parents: Vec<_> = published
        .iter()
        .map(|(alias, _)| Path::new(alias).parent().unwrap().to_str().unwrap())
        .collect();
    assert_eq!(parents[0], parents[1]);
    assert_eq!(parents[2], parents[3]);
    assert_ne!(parents[0], parents[2]);
    for directory in [parents[0], parents[2]] {
        assert_no_registration(&library, &job.id, directory).await?;
    }

    let (job, rerun) = run(&app, request).await?;
    assert_eq!(
        (job.updated, job.skipped, job.unchanged),
        (0, 0, 4),
        "{rerun:?}"
    );
    for ((source, audio), (alias, expected)) in original.iter().zip(published) {
        assert_eq!(row(&rerun, source)?.result.status, ItemStatus::Unchanged);
        assert_eq!(target(&library, source, alias)?, expected);
        audio.check(&library, source)?;
    }
    assert_eq!(fs::read_dir(library.root.join("Albums"))?.count(), 2);
    Ok(())
}

#[tokio::test]
async fn links_across_disc_directories_belong_to_the_same_album() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let tracks = [
        (1, "Inbox/Set/CD1/a.wav", "Albums/Album/CD1/a.wav"),
        (2, "Inbox/Set/CD2/b.wav", "Albums/Album/CD2/b.wav"),
    ];
    for (disc, source, _) in tracks {
        Song {
            release: Some(FIRST),
            disc: Some(disc),
            total: Some(2),
            ..Song::album("Album", "Song")
        }
        .write(&library, source)?;
    }

    let (job, rows) = run(&app, request()).await?;
    assert_eq!(
        (job.updated, job.skipped, rows.len()),
        (2, 0, 2),
        "{rows:?}"
    );
    for (_, source, alias) in tracks {
        assert_eq!(row(&rows, source)?.result.links, [alias]);
        target(&library, source, alias)?;
    }
    assert_eq!(fs::read_dir(library.root.join("Albums"))?.count(), 1);
    assert_no_registration(&library, &job.id, "Albums/Album").await?;
    Ok(())
}

#[tokio::test]
async fn linked_albums_keep_verified_suffixes_across_vacancies_and_restart() -> Result<()> {
    for merge in [false, true] {
        for (scope, destination, source, lyric, ordinal) in [
            (
                "Inbox",
                "Albums",
                "Inbox/Set/a.wav",
                "Inbox/Set/a.zh.lrc",
                false,
            ),
            (
                "Inbox",
                "Inbox",
                "Inbox/Set/a.wav",
                "Inbox/Set/a.zh.lrc",
                true,
            ),
            (
                "Inbox",
                "Inbox/Albums",
                "Inbox/Set/a.wav",
                "Inbox/Set/a.zh.lrc",
                true,
            ),
            ("", "Albums", "a.wav", "a.zh.lrc", true),
        ] {
            let library = library()?;
            let original = Song {
                release: Some(FIRST),
                ..Song::album("Record", "A")
            }
            .write(&library, source)?;
            fs::write(library.root.join(lyric), b"[00:01]original lyrics")?;
            let occupied = if ordinal {
                &["Record", "Record - Band"][..]
            } else {
                &["Record"][..]
            };
            for (index, name) in occupied.iter().enumerate() {
                let path = format!("{destination}/{name}/peer{index}.wav");
                Song {
                    release: Some(super::SECOND),
                    ..Song::album("Foreign", "Peer")
                }
                .write(&library, &path)?;
            }
            let name = if ordinal {
                "Record - Band (2)"
            } else {
                "Record - Band"
            };
            let directory = format!("{destination}/{name}");
            let alias = format!("{directory}/a.wav");
            let lyric_alias = format!("{directory}/a.zh.lrc");
            let mut request = request();
            request["directory"] = json!(scope);
            request["archive_music"]["albums"]["destination"] = json!(destination);
            request["archive_music"]["albums"]["merge_albums"] = json!(merge);
            let app = library.start().await?;
            let (first, rows) = run(&app, request.clone()).await?;
            assert_eq!(row(&rows, source)?.result.links, [alias.as_str()]);
            let audio_before = target(&library, source, &alias)?;
            let lyric_before = target(&library, lyric, &lyric_alias)?;
            assert_no_registration(&library, &first.id, &directory).await?;
            drop(app);

            for (index, name) in occupied.iter().enumerate() {
                fs::rename(
                    library.root.join(destination).join(name),
                    library.root.with_file_name(format!("Retired {index}")),
                )?;
            }
            let app = library.start().await?;
            let (rerun, rows) = run(&app, request.clone()).await?;
            assert_eq!(
                (rerun.updated, rerun.unchanged, rerun.skipped, rows.len()),
                (0, 1, 0, 1),
                "{destination} {merge}: {rows:?}"
            );
            assert_current(row(&rows, source)?, source)?;
            assert_eq!(target(&library, source, &alias)?, audio_before);
            assert_eq!(target(&library, lyric, &lyric_alias)?, lyric_before);
            for lower in occupied {
                super::assert_absent(&library.root.join(destination).join(lower));
            }
            assert_no_registration(&library, &rerun.id, &directory).await?;

            let (template, changed_name) = if scope.is_empty() {
                ("Record", "Record")
            } else if ordinal {
                ("{album} - {album_artist}", "Record - Band")
            } else {
                ("By Artist/{album}", "By Artist/Record")
            };
            request["archive_music"]["albums"]["directory_template"] = json!(template);
            let (changed, rows) = run(&app, request).await?;
            let changed_directory = format!("{destination}/{changed_name}");
            assert_eq!(
                row(&rows, source)?.result.links,
                [format!("{changed_directory}/a.wav")]
            );
            target(&library, source, &format!("{changed_directory}/a.wav"))?;
            target(&library, lyric, &format!("{changed_directory}/a.zh.lrc"))?;
            assert_eq!(target(&library, source, &alias)?, audio_before);
            assert_no_registration(&library, &changed.id, &changed_directory).await?;
            original.check(&library, source)?;
        }
    }
    Ok(())
}
