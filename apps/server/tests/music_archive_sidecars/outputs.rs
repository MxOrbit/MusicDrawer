use std::{os::unix::fs::symlink, path::Path};

use super::*;

fn request(mode: &str, conflict: &str) -> Value {
    let mut value = archive();
    for branch in ["albums", "tracks"] {
        value["archive_music"][branch]["output"] = json!(mode);
        value["archive_music"][branch]["conflict"] = json!(conflict);
    }
    value
}

fn check_alias(link: &Path, target: &Path) -> Result<()> {
    let relative = fs::read_link(link).with_context(|| format!("read link {link:?}"))?;
    assert!(relative.is_relative(), "{relative:?}");
    let direct = link.parent().context("link parent")?.join(relative);
    assert!(fs::symlink_metadata(&direct)?.is_file(), "{direct:?}");
    assert_eq!(fs::canonicalize(direct)?, fs::canonicalize(target)?);
    Ok(())
}

#[tokio::test]
async fn each_release_gets_its_own_book_and_original_or_rewritten_cue() -> Result<()> {
    for mode in ["copy", "link"] {
        let library = library()?;
        let root = &library.root;
        let release = format!("{}\0{}", media::FIRST, media::SECOND);
        let song = Song {
            release: Some(&release),
            ..Song::album("Original\0Collection", "Song")
        }
        .write(&library, "Inbox/Set/Song.wav")?;
        let original = root.join("Inbox/Set");
        fs::create_dir(original.join("Scans"))?;
        let book = original.join("Scans/book.pdf");
        let sheet = original.join("disc.cue");
        let lyric = original.join("Song.zh.lrc");
        fs::write(&book, b"book")?;
        fs::write(&lyric, b"[00:01.00]Song")?;
        fs::write(&sheet, b"FILE \"Song.wav\" WAVE\r\n")?;
        let app = library.start().await?;
        let rules = request(mode, "keep_both");
        let first = run(&app, rules.clone()).await?;
        let report = details(&app, &first).await?;
        assert_eq!(
            report
                .attachments
                .iter()
                .filter(|result| result.source.ends_with("book.pdf")
                    || result.source.ends_with("disc.cue"))
                .count(),
            4,
            "{report:?}"
        );
        let mut inodes = Vec::new();
        for album in ["Original", "Collection"] {
            let directory = root.join("Albums").join(album);
            let output_lyric = directory.join("Song.zh.lrc");
            if mode == "link" {
                check_alias(&output_lyric, &lyric)?;
            } else {
                assert_ne!(
                    fs::metadata(&output_lyric)?.ino(),
                    fs::metadata(&lyric)?.ino()
                );
                assert_eq!(fs::read(output_lyric)?, b"[00:01.00]Song");
            }
            for (name, input) in [("disc.cue", &sheet), ("Scans/book.pdf", &book)] {
                let output = directory.join(name);
                assert_eq!(fs::read(&output)?, fs::read(input)?);
                if mode == "link" {
                    check_alias(&output, input)?;
                } else {
                    assert!(fs::symlink_metadata(&output)?.is_file());
                    assert_ne!(fs::metadata(&output)?.ino(), fs::metadata(input)?.ino());
                }
                inodes.push((output.clone(), fs::symlink_metadata(output)?.ino()));
            }
        }
        assert_ne!(inodes[0].1, inodes[2].1);
        assert_ne!(inodes[1].1, inodes[3].1);
        run(&app, rules).await?;
        for (output, inode) in inodes {
            assert_eq!(fs::symlink_metadata(&output)?.ino(), inode);
            let name = output.file_stem().unwrap().to_str().unwrap();
            let ext = output.extension().unwrap().to_str().unwrap();
            assert!(!output.with_file_name(format!("{name} (2).{ext}")).exists());
        }
        song.check(&library, "Inbox/Set/Song.wav")?;
        assert_eq!(fs::read(sheet)?, b"FILE \"Song.wav\" WAVE\r\n");
    }
    Ok(())
}

#[tokio::test]
async fn protected_output_uses_actual_file_names_and_preserves_foreign_attachments() -> Result<()> {
    for mode in ["copy", "link"] {
        for policy in ["skip", "keep_both"] {
            let library = library()?;
            let app = library.start().await?;
            let root = &library.root;
            let source = root.join("Inbox/Source");
            let target = root.join("Albums/Record");
            let song = Song::album("Record", "New Name").write(&library, "Inbox/Source/old.wav")?;
            fs::write(source.join("book.pdf"), b"legitimate original")?;
            fs::write(source.join("disc.cue"), b"FILE old.wav WAVE\r\n")?;
            fs::create_dir(&target)?;
            fs::write(target.join("book.pdf"), b"foreign")?;
            symlink("book.pdf", target.join("disc.cue"))?;
            let rules = request(mode, policy);
            let job = run(&app, rules.clone()).await?;
            let report = details(&app, &job).await?;
            assert_eq!(report.attachments.len(), 2, "{report:?}");
            if policy == "skip" {
                assert!(
                    report
                        .attachments
                        .iter()
                        .all(|result| result.action == AttachmentAction::Skipped),
                    "{report:?}"
                );
                assert!(!target.join("book (2).pdf").exists());
                assert!(!target.join("disc (2).cue").exists());
            } else {
                let sheet = target.join("disc (2).cue");
                let book = target.join("book (2).pdf");
                assert!(fs::symlink_metadata(&sheet)?.is_file());
                assert_eq!(fs::read(&sheet)?, b"FILE \"New Name.wav\" WAVE\r\n");
                if mode == "link" {
                    check_alias(&book, &source.join("book.pdf"))?;
                } else {
                    assert_eq!(fs::read(&book)?, b"legitimate original");
                }
                let inode = fs::metadata(&sheet)?.ino();
                let mut db = SqliteConnection::connect(&library.database).await?;
                sqlx::query("DELETE FROM jobs WHERE id = ?")
                    .bind(&job.id)
                    .execute(&mut db)
                    .await?;
                run(&app, rules).await?;
                assert_eq!(fs::metadata(sheet)?.ino(), inode);
                assert!(!target.join("disc (3).cue").exists());
                assert!(!target.join("book (3).pdf").exists());
            }
            assert_eq!(fs::read(target.join("book.pdf"))?, b"foreign");
            assert_eq!(
                fs::read_link(target.join("disc.cue"))?,
                Path::new("book.pdf")
            );
            assert_eq!(fs::read(source.join("book.pdf"))?, b"legitimate original");
            assert_eq!(fs::read(source.join("disc.cue"))?, b"FILE old.wav WAVE\r\n");
            song.check(&library, "Inbox/Source/old.wav")?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn explicit_subset_keeps_source_sheet_and_references_stationary_peer() -> Result<()> {
    for mode in ["copy", "link"] {
        let library = library()?;
        let app = library.start().await?;
        let root = &library.root;
        let selected = Song::album("Record", "One").write(&library, "Inbox/Set/a.wav")?;
        let peer = Song::album("Record", "Two").write(&library, "Inbox/Set/b.wav")?;
        let cue = b"FILE a.wav WAVE\nFILE b.wav WAVE\n";
        fs::write(root.join("Inbox/Set/list.cue"), cue)?;
        fs::write(root.join("Inbox/Set/cover.jpg"), b"cover")?;
        app.scan("Inbox").await?;
        let mut rules = request(mode, "skip");
        rules["selection"] = json!({"mode":"files", "ids":[app.file("Inbox/Set/a.wav").await?.id]});
        let job = run(&app, rules).await?;
        let report = details(&app, &job).await?;
        assert!(!report.partial_album, "{report:?}");
        let output = root.join("Albums/Record/list.cue");
        assert!(fs::symlink_metadata(&output)?.is_file());
        assert_eq!(
            fs::read(output)?,
            b"FILE One.wav WAVE\nFILE ../../Inbox/Set/b.wav WAVE\n"
        );
        assert_eq!(fs::read(root.join("Inbox/Set/list.cue"))?, cue);
        assert_eq!(fs::read(root.join("Albums/Record/cover.jpg"))?, b"cover");
        assert!(!root.join("Albums/Record/Two.wav").exists());
        selected.check(&library, "Inbox/Set/a.wav")?;
        peer.check(&library, "Inbox/Set/b.wav")?;
    }
    Ok(())
}

#[tokio::test]
async fn mixed_move_and_protected_output_keep_ambiguous_attachments_in_either_order() -> Result<()>
{
    for mode in ["copy", "link"] {
        for (held, selected) in [
            ("a.wav", false),
            ("b.wav", false),
            ("a.wav", true),
            ("b.wav", true),
        ] {
            let library = library()?;
            let app = library.start().await?;
            let root = &library.root;
            let source = root.join("Inbox/Mixed");
            let album = Song::album("Record", "One").write(&library, "Inbox/Mixed/a.wav")?;
            let loose = Song::loose("Solo").write(&library, "Inbox/Mixed/b.wav")?;
            let ordinary = [("cover.jpg", b"cover".as_slice()), ("book.pdf", b"book")];
            for (name, bytes) in ordinary {
                fs::write(source.join(name), bytes)?;
            }
            fs::write(source.join("album.cue"), b"FILE a.wav WAVE\n")?;
            fs::write(
                source.join("mixed.cue"),
                b"FILE a.wav WAVE\nFILE b.wav WAVE\n",
            )?;

            let mut rules = request(mode, "skip");
            rules["archive_music"]["tracks"]["output"] = json!("move");
            if selected {
                app.scan("Inbox").await?;
                rules["selection"] = json!({"mode":"files", "ids":[
                    app.file("Inbox/Mixed/a.wav").await?.id,
                    app.file("Inbox/Mixed/b.wav").await?.id,
                ]});
            }
            let lock = fs::File::open(source.join(held))?;
            flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
            let job = app.submit(rules).await?;
            let published = root.join(if held == "a.wav" {
                "Singles/Solo.wav"
            } else {
                "Albums/Record/One.wav"
            });
            until(
                "one rule to publish while the other source is locked",
                || async {
                    let stats: Value = app.get(&format!("/api/jobs/{}/stats", job.id)).await?;
                    Ok((stats["processed_files"] == 1
                        && stats["file_waiting"]["count"] == 1
                        && published.exists())
                    .then_some(()))
                },
            )
            .await?;
            flock(&lock, FlockOperation::Unlock)?;

            let done = app.finished(&job, JobStatus::Completed).await?;
            assert_eq!(
                (done.updated, done.failed),
                (2, 0),
                "{mode}/{held}/{selected}: {done:?}"
            );
            let destination = root.join("Albums/Record");
            let report = details(&app, &done).await?;
            for (name, bytes) in ordinary {
                assert_eq!(fs::read(source.join(name))?, bytes);
                assert!(
                    fs::symlink_metadata(destination.join(name)).is_err(),
                    "{mode}/{held}/{selected}: {name} was published"
                );
                assert!(fs::symlink_metadata(root.join("Singles").join(name)).is_err());
                assert!(
                    report
                        .attachments
                        .iter()
                        .any(|result| result.source.ends_with(name)
                            && result.action == AttachmentAction::Retained),
                    "{report:?}"
                );
            }
            assert_eq!(
                fs::read(destination.join("album.cue"))?,
                b"FILE One.wav WAVE\n"
            );
            assert!(fs::symlink_metadata(destination.join("mixed.cue")).is_err());
            assert_eq!(fs::read(source.join("album.cue"))?, b"FILE a.wav WAVE\n");
            assert_eq!(
                fs::read(source.join("mixed.cue"))?,
                b"FILE a.wav WAVE\nFILE ../../Singles/Solo.wav WAVE\n"
            );
            album.check(&library, "Inbox/Mixed/a.wav")?;
            loose.check(&library, "Singles/Solo.wav")?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn loose_link_uses_original_raw_cue_when_sync_is_disabled() -> Result<()> {
    let library = library()?;
    let app = library.start().await?;
    let root = &library.root;
    Song::loose("Renamed").write(&library, "Inbox/Loose/a.wav")?;
    let source = root.join("Inbox/Loose/disc.cue");
    fs::write(&source, b"FILE a.wav WAVE\n")?;
    fs::write(root.join("Inbox/Loose/cover.jpg"), b"ambiguous")?;
    let mut rules = request("link", "skip");
    rules["archive_music"]["update_cue"] = json!(false);
    let job = run(&app, rules).await?;
    let report = details(&app, &job).await?;
    assert!(
        report
            .attachments
            .iter()
            .any(|item| item.action == AttachmentAction::Linked
                && item
                    .message
                    .as_deref()
                    .is_some_and(|reason| reason.contains("disabled"))),
        "{report:?}"
    );
    check_alias(&root.join("Singles/disc.cue"), &source)?;
    assert!(!root.join("Singles/cover.jpg").exists());
    Ok(())
}

#[test]
fn cancelled_companions_resume_once_and_later_move_only_retargets_owned_links() -> Result<()> {
    let library = library()?;
    let root = &library.root;
    Song::album("Record", "One").write(&library, "Inbox/Set/One.wav")?;
    let source = root.join("Inbox/Set/book.pdf");
    fs::write(&source, b"book")?;
    fs::write(root.join("Inbox/Set/list.cue"), b"FILE One.wav WAVE\n")?;
    let lock = fs::File::open(&source)?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let job = session(async {
        let app = library.start().await?;
        let job = app.submit(request("link", "keep_both")).await?;
        wait_for_lock(&app, &job).await?;
        cancel(&app, &job).await?;
        Ok(job)
    })?;
    let alias = root.join("Albums/Record/book.pdf");
    assert!(!alias.exists());
    flock(&lock, FlockOperation::Unlock)?;
    session(async {
        let app = library.start().await?;
        resume(&app, &job).await?;
        check_alias(&alias, &source)?;
        let sheet = root.join("Albums/Record/list.cue");
        check_alias(&sheet, &root.join("Inbox/Set/list.cue"))?;
        fs::remove_file(&sheet)?;
        symlink("book.pdf", &sheet)?;
        let mut db = SqliteConnection::connect(&library.database).await?;
        sqlx::query("DELETE FROM jobs WHERE id = ?")
            .bind(&job.id)
            .execute(&mut db)
            .await?;
        let mut rules = archive();
        rules["archive_music"]["albums"]["destination"] = json!("Singles");
        run(&app, rules).await?;
        check_alias(&alias, &root.join("Singles/Record/book.pdf"))?;
        assert_eq!(fs::read_link(&sheet)?, Path::new("book.pdf"));
        assert!(!source.exists());
        assert!(!root.join("Albums/Record/book (2).pdf").exists());
        Ok(())
    })
}

#[test]
fn a_pending_copy_survives_history_cleanup_and_never_accepts_a_replaced_source() -> Result<()> {
    for replace in [false, true] {
        let library = library()?;
        let root = &library.root;
        Song::album("Record", "One").write(&library, "Inbox/Set/One.wav")?;
        let source = root.join("Inbox/Set/book.pdf");
        let target = root.join("Albums/Record/book.pdf");
        fs::write(&source, b"initial")?;
        let lock = fs::File::open(&source)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        session(async {
            let app = library.start().await?;
            let job = app.submit(request("copy", "keep_both")).await?;
            wait_for_lock(&app, &job).await?;
            cancel(&app, &job).await?;
            let mut db = SqliteConnection::connect(&library.database).await?;
            sqlx::query("DELETE FROM jobs WHERE id = ?")
                .bind(&job.id)
                .execute(&mut db)
                .await?;
            let pending: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM album_work WHERE kind='music_outputs' AND source_path='Inbox/Set'",
            ).fetch_one(&mut db).await?;
            assert_eq!(pending, 1);
            Ok(())
        })?;
        assert!(!target.exists());
        flock(&lock, FlockOperation::Unlock)?;
        if replace {
            fs::rename(&source, root.join("prior.pdf"))?;
            fs::write(&source, b"foreign")?;
        }
        session(async {
            let app = library.start().await?;
            let job = app.submit(request("copy", "keep_both")).await?;
            let expected = if replace {
                JobStatus::PartiallyFailed
            } else {
                JobStatus::Completed
            };
            let done = app.finished(&job, expected).await?;
            if replace {
                assert_eq!(fs::read(&source)?, b"foreign");
                assert!(!target.exists(), "{done:?}");
                assert!(done.failed > 0, "{done:?}");
            } else {
                assert_eq!(fs::read(&source)?, b"initial");
                assert_eq!(fs::read(&target)?, b"initial");
                assert_ne!(fs::metadata(&source)?.ino(), fs::metadata(&target)?.ino());
                assert!(!target.with_file_name("book (2).pdf").exists());
            }
            Ok(())
        })?;
    }
    Ok(())
}
