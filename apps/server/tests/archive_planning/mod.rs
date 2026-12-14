use super::*;
use std::collections::BTreeSet;

const THIRD_RELEASE: &str = "00000000-0000-4000-8000-000000000003";

pub(super) fn assert_plan(
    details: &Value,
    source: &str,
    proposed: &str,
    target: &str,
    action: &str,
    cause: &str,
) {
    let plan = &details["album_plan"];
    assert_eq!(
        [
            &plan["source"],
            &plan["proposed"],
            &plan["target"],
            &plan["action"],
            &plan["cause"]
        ],
        [
            &json!(source),
            &json!(proposed),
            &json!(target),
            &json!(action),
            &json!(cause)
        ],
        "{details:#}"
    );
}

fn archive_into(source: &str, destination: &str, template: &str) -> Value {
    json!({
        "kind":"archive_albums",
        "directory":source,
        "archive_albums":{
            "destination":destination,
            "directory_template":template,
            "lookup_release_date":false
        }
    })
}

fn group_into(source: &str, destination: &str) -> Value {
    json!({
        "kind":"group_albums",
        "directory":source,
        "group_albums":{"destination":destination}
    })
}

#[tokio::test]
async fn same_release_with_revised_labels_merges_and_preserves_existing_entries() -> Result<()> {
    let fixture = Fixture::new().await?;
    let source = "Inbox/New/song.wav";
    let existing = "Library/Record/old.wav";
    track(&fixture.root.join(source), "Record", 1, RELEASE)?;
    track(&fixture.root.join(existing), "Original label", 2, RELEASE)?;
    let unknown = fixture.root.join("Library/Record/notes.txt");
    fs::write(&unknown, b"leave unknown content in place")?;
    let before = [
        identity(&fixture.root.join(source))?,
        identity(&fixture.root.join(existing))?,
    ];

    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Library", "{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    assert_reason(row(&rows, source), "album_merged");
    assert_eq!(row(&rows, source).actual_path, "Library/Record/song.wav");
    assert_plan(
        &fixture.details_json(&job, source).await?,
        "Inbox/New",
        "Library/Record",
        "Library/Record",
        "merge",
        "same_release",
    );
    assert_eq!(
        [
            identity(&fixture.root.join("Library/Record/song.wav"))?,
            identity(&fixture.root.join(existing))?
        ],
        before
    );
    assert_eq!(fs::read(&unknown)?, b"leave unknown content in place");
    assert!(!fixture.root.join("Inbox/New").exists());
    Ok(())
}

#[tokio::test]
async fn target_with_only_unknown_content_receives_audio_without_following_links() -> Result<()> {
    let fixture = Fixture::new().await?;
    let source = "Inbox/New/song.wav";
    track(&fixture.root.join(source), "Record", 1, RELEASE)?;
    let target = fixture.root.join("Library/Record");
    fs::create_dir_all(target.join("extra"))?;
    fs::write(target.join("extra/unknown.bin"), b"foreign")?;
    fs::write(target.join("cover.jpg"), b"an attachment")?;
    let outside = fixture.root.join("Extras/edition.wav");
    track(&outside, "Record", 1, OTHER_RELEASE)?;
    let outside_bytes = fs::read(&outside)?;
    let foreign_link = "../../Extras/edition.wav";
    symlink(foreign_link, target.join("foreign.wav"))?;
    let target_id = identity(&target)?;
    let source_bytes = fs::read(fixture.root.join(source))?;

    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Library", "{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    assert_reason(row(&rows, source), "album_merged");
    assert_plan(
        &fixture.details_json(&job, source).await?,
        "Inbox/New",
        "Library/Record",
        "Library/Record",
        "merge",
        "retained_entries",
    );
    assert_eq!(identity(&target)?, target_id);
    assert_eq!(fs::read(target.join("song.wav"))?, source_bytes);
    assert!(!fixture.root.join(source).exists());
    assert_eq!(fs::read(target.join("extra/unknown.bin"))?, b"foreign");
    assert_eq!(fs::read(target.join("cover.jpg"))?, b"an attachment");
    assert_eq!(
        fs::read_link(target.join("foreign.wav"))?,
        Path::new(foreign_link)
    );
    assert_eq!(fs::read(outside)?, outside_bytes);
    Ok(())
}

#[tokio::test]
async fn normalized_labels_and_partial_date_can_match_one_embedded_id() -> Result<()> {
    let fixture = Fixture::new().await?;
    let source = "Inbox/Release/song.wav";
    let target = "Library/Best Of";
    write_track(
        &fixture.root.join(source),
        "Best Of",
        1,
        None,
        Some((ItemKey::ReleaseDate, "2017")),
        Some("Singer"),
    )?;
    write_track(
        &fixture.root.join(target).join("existing.wav"),
        "ＢＥＳＴ  ｏｆ",
        1,
        Some(RELEASE),
        Some((ItemKey::ReleaseDate, "2017-03-03")),
        Some("ＳＩＮＧＥＲ"),
    )?;

    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Library", "{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    assert_reason(row(&rows, source), "album_merged");
    assert_plan(
        &fixture.details_json(&job, source).await?,
        "Inbox/Release",
        target,
        target,
        "merge",
        "same_release",
    );
    Ok(())
}

#[tokio::test]
async fn collaboration_artist_separators_archive_as_one_release_without_mbid() -> Result<()> {
    let fixture = Fixture::new().await?;
    let tracks = [
        ("one.wav", "Forest306×みかん箱×Foxtail-Grass Studio"),
        ("two.wav", "Forest306, みかん箱, Foxtail-Grass Studio"),
    ];
    let source = fixture.root.join("Inbox/New");
    for ((name, artist), disc) in tracks.into_iter().zip([1, 2]) {
        write_track(
            &source.join(name),
            "Collaboration",
            disc,
            None,
            None,
            Some(artist),
        )?;
    }
    let directory_id = identity(&source)?;
    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Library", "{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (2, 0, 0),
        "{rows:?}"
    );
    let target = fixture.root.join("Library/Collaboration");
    for (name, _) in tracks {
        let item = row(&rows, &format!("Inbox/New/{name}"));
        assert_eq!(item.status, ItemStatus::Updated);
        assert_eq!(item.actual_path, format!("Library/Collaboration/{name}"));
        assert!(target.join(name).is_file());
    }
    assert!(!source.exists());
    assert_eq!(identity(&target)?, directory_id);
    Ok(())
}

#[tokio::test]
async fn differing_release_ids_disambiguate_with_readable_path_and_remain_stable() -> Result<()> {
    let fixture = Fixture::new().await?;
    let first = "Inbox/First/first.wav";
    let second = "Inbox/Second/second.wav";
    track(&fixture.root.join(first), "Record", 1, RELEASE)?;
    track(&fixture.root.join(second), "Record", 1, OTHER_RELEASE)?;
    let original = [
        identity(&fixture.root.join(first))?,
        identity(&fixture.root.join(second))?,
    ];

    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Library", "{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (2, 0, 0),
        "{rows:?}"
    );
    let (winner, disambiguated) = if row(&rows, first).actual_path == "Library/Record/first.wav" {
        (first, second)
    } else {
        (second, first)
    };
    let moved = row(&rows, disambiguated);
    assert_eq!(moved.status, ItemStatus::Updated);
    assert_eq!(moved.reason.as_deref(), Some("album_disambiguated"));
    let final_dir = "Library/Record - Album Artist";
    assert!(
        moved.actual_path.starts_with(&format!("{final_dir}/")),
        "{moved:?}"
    );
    let source_dir = disambiguated.rsplit_once('/').unwrap().0;
    assert_plan(
        &fixture.details_json(&job, disambiguated).await?,
        source_dir,
        "Library/Record",
        final_dir,
        "disambiguate",
        "different_release",
    );
    assert!(
        row(&rows, winner)
            .actual_path
            .starts_with("Library/Record/")
    );
    for (path, expected) in [first, second].into_iter().zip(original) {
        assert_eq!(
            identity(&fixture.root.join(&row(&rows, path).actual_path))?,
            expected
        );
    }

    let (repeated, rows) = fixture
        .submit(archive_into("Library", "Library", "{album}"))
        .await?;
    assert_eq!(
        (
            repeated.unchanged,
            repeated.updated,
            repeated.skipped,
            repeated.failed
        ),
        (2, 0, 0, 0),
        "{rows:?}"
    );
    assert!(
        rows.iter().all(|item| item.path == item.actual_path),
        "{rows:?}"
    );
    assert_eq!(fs::read_dir(fixture.root.join("Library"))?.count(), 2);
    Ok(())
}

#[tokio::test]
async fn normalized_collisions_use_readable_ordinals_that_survive_vacated_targets() -> Result<()> {
    let fixture = Fixture::new().await?;
    let source = "Inbox/Incoming/song.wav";
    let occupied = [
        "Library/record",
        "Library/Record - Album Artist",
        "Library/Record - Album Artist (2004-03-15)",
        "Library/Record - Album Artist (2004-03-15) (2)",
    ];
    for folder in occupied {
        track(
            &fixture.root.join(folder).join("foreign.wav"),
            "Record",
            1,
            OTHER_RELEASE,
        )?;
    }
    write_track(
        &fixture.root.join(source),
        "Record",
        1,
        Some(RELEASE),
        Some((ItemKey::ReleaseDate, "2004-03-15")),
        Some("Album Artist"),
    )?;
    let bytes = fs::read(fixture.root.join(source))?;

    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Library", "{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    let final_dir = "Library/Record - Album Artist (2004-03-15) (3)";
    assert_eq!(
        row(&rows, source).actual_path,
        format!("{final_dir}/song.wav")
    );
    assert_eq!(
        row(&rows, source).reason.as_deref(),
        Some("album_disambiguated")
    );
    assert_plan(
        &fixture.details_json(&job, source).await?,
        "Inbox/Incoming",
        "Library/Record",
        final_dir,
        "disambiguate",
        "different_release",
    );
    assert_eq!(
        fs::read(fixture.root.join(final_dir).join("song.wav"))?,
        bytes
    );
    for folder in occupied {
        assert!(fixture.root.join(folder).join("foreign.wav").is_file());
        assert_eq!(fs::read_dir(fixture.root.join(folder))?.count(), 1);
    }

    let published = fixture.root.join(final_dir).join("song.wav");
    let published_identity = identity(&published)?;
    for folder in occupied {
        let folder = fixture.root.join(folder);
        fs::remove_file(folder.join("foreign.wav"))?;
        fs::remove_dir(folder)?;
    }
    let (repeated, rows) = fixture
        .submit(archive_into(final_dir, "Library", "{album}"))
        .await?;
    assert_eq!(
        (
            repeated.unchanged,
            repeated.updated,
            repeated.skipped,
            repeated.failed
        ),
        (1, 0, 0, 0),
        "{rows:?}"
    );
    let archived = format!("{final_dir}/song.wav");
    assert_eq!(row(&rows, &archived).actual_path, archived);
    assert_eq!(identity(&published)?, published_identity);
    assert_eq!(fs::read(&published)?, bytes);
    assert_eq!(fs::read_dir(fixture.root.join("Library"))?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn template_chooses_actual_conflict_while_grouping_reuses_valid_registration() -> Result<()> {
    let fixture = Fixture::new().await?;
    track(&fixture.root.join("Inbox/first.wav"), "Record", 1, RELEASE)?;
    let (grouped, rows) = fixture.submit(group_into("Inbox", "Grouped")).await?;
    assert_eq!(grouped.updated, 1, "{rows:?}");
    let registered_path = row(&rows, "Inbox/first.wav").actual_path.clone();

    track(
        &fixture.root.join("Inbox/join.wav"),
        "Revised Label",
        2,
        RELEASE,
    )?;
    let (joined, rows) = fixture.submit(group_into("Inbox", "Grouped")).await?;
    assert_eq!(joined.updated, 1, "{rows:?}");
    assert_eq!(
        Path::new(&row(&rows, "Inbox/join.wav").actual_path).parent(),
        Path::new(&registered_path).parent()
    );

    let registered = fixture.root.join(&registered_path);
    let registered_before = identity(&registered)?;
    let source = "Inbox/Incoming/song.wav";
    track(&fixture.root.join(source), "Record", 3, RELEASE)?;
    let (planned, rows) = fixture
        .submit(archive_into(
            "Inbox",
            "",
            "Grouped/{album} - {album_artist}",
        ))
        .await?;
    let dest = "Grouped/Record - Album Artist";
    assert_reason(row(&rows, source), "album_merged");
    assert_eq!(row(&rows, source).actual_path, format!("{dest}/song.wav"));
    assert_plan(
        &fixture.details_json(&planned, source).await?,
        "Inbox/Incoming",
        dest,
        dest,
        "merge",
        "same_release",
    );
    assert_eq!(identity(&registered)?, registered_before);

    track(&fixture.root.join(source), "Record", 3, RELEASE)?;
    let (moved, rows) = fixture.submit(archive_into("Inbox", "", "{album}")).await?;
    assert_eq!(
        (moved.updated, moved.skipped, moved.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    assert_eq!(row(&rows, source).actual_path, "Record/song.wav");
    assert_eq!(identity(&registered)?, registered_before);
    assert_eq!(fs::read_dir(registered.parent().unwrap())?.count(), 3);
    Ok(())
}

#[tokio::test]
async fn archive_merge_replaces_missing_registration_before_grouping() -> Result<()> {
    archive_merge_replaces_registration(false).await
}

#[tokio::test]
async fn archive_merge_replaces_verified_registration_before_grouping() -> Result<()> {
    archive_merge_replaces_registration(true).await
}

async fn archive_merge_replaces_registration(keep_old_directory: bool) -> Result<()> {
    let fixture = Fixture::new().await?;
    let old_directory = "Library/Old/Record";
    let target_directory = "Library/New/Record";
    let old = "Inbox/First/first.wav";
    track(&fixture.root.join(old), "Record", 1, RELEASE)?;
    let (seed, rows) = fixture
        .submit(archive_into("Inbox", "Library", "Old/{album}"))
        .await?;
    assert_eq!(seed.updated, 1, "{rows:?}");
    assert_eq!(row(&rows, old).actual_path, "Library/Old/Record/first.wav");
    let root_key = fixture
        .store
        .root_key(&seed.id)
        .await?
        .context("job root")?;
    let release_key = format!("mb:{RELEASE}");
    let previous = fixture
        .store
        .album_by_key(&root_key, "Library", &release_key)
        .await?
        .context("first archive registered its output")?;
    assert_eq!(previous.directory, old_directory);
    let preserved_directory = if keep_old_directory {
        fixture.root.join(old_directory)
    } else {
        let moved = fixture.root.join("Extras/Moved");
        fs::rename(fixture.root.join(old_directory), &moved)?;
        moved
    };
    let preserved_track = preserved_directory.join("first.wav");
    let preserved_identity = identity(&preserved_track)?;

    let target = fixture.root.join(target_directory);
    fs::create_dir_all(&target)?;
    let target_identity = identity(&target)?;
    let incoming = "Inbox/Second/second.wav";
    track(&fixture.root.join(incoming), "Record", 2, RELEASE)?;
    let (archived, rows) = fixture
        .submit(archive_into("Inbox", "Library", "New/{album}"))
        .await?;
    assert_eq!(
        (archived.updated, archived.skipped, archived.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    assert_reason(row(&rows, incoming), "album_merged");
    assert_eq!(
        row(&rows, incoming).actual_path,
        "Library/New/Record/second.wav"
    );
    assert_eq!(identity(&target)?, target_identity);
    let confirmed = fixture
        .store
        .album_by_key(&root_key, "Library", &release_key)
        .await?
        .context("second archive registered its output")?;

    let later = "Inbox/later.wav";
    track(&fixture.root.join(later), "Record", 3, RELEASE)?;
    let later_identity = identity(&fixture.root.join(later))?;
    let (grouped, rows) = fixture.submit(group_into("Inbox", "Library")).await?;
    assert_eq!(
        (grouped.updated, grouped.skipped, grouped.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    let grouped_track = Path::new(&row(&rows, later).actual_path);
    assert_eq!(grouped_track.parent(), Some(Path::new(target_directory)));
    assert_eq!(identity(&fixture.root.join(grouped_track))?, later_identity);
    assert_eq!(confirmed.directory, target_directory);
    assert_ne!(confirmed.revision, previous.revision);
    assert!(
        fixture
            .store
            .album_by_path(&root_key, &previous.normalized_path)
            .await?
            .is_none()
    );
    assert_eq!(identity(&preserved_track)?, preserved_identity);
    assert_eq!(fs::read_dir(preserved_directory)?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn obsolete_attachment_only_registration_does_not_block_new_template_target() -> Result<()> {
    let fixture = Fixture::new().await?;
    track(&fixture.root.join("Inbox/first.wav"), "Record", 1, RELEASE)?;
    let (seed, rows) = fixture.submit(group_into("Inbox", "Library")).await?;
    assert_eq!(seed.updated, 1, "{rows:?}");
    let old_track = fixture
        .root
        .join(&row(&rows, "Inbox/first.wav").actual_path);
    let root_key = fixture
        .store
        .root_key(&seed.id)
        .await?
        .context("album job root")?;
    let release_key = format!("mb:{RELEASE}");
    let old_registration = fixture
        .store
        .album_by_key(&root_key, "Library", &release_key)
        .await?
        .context("successful group registered the album")?;
    let old_directory = old_track.parent().context("registered album directory")?;
    let old_identity = identity(old_directory)?;
    fs::remove_file(&old_track)?;
    let cover = old_directory.join("cover.jpg");
    fs::write(&cover, b"old attachment")?;
    let imported = "Inbox/New/song.wav";
    track(&fixture.root.join(imported), "Record", 2, RELEASE)?;

    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Library", "Sorted/{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    let archived = row(&rows, imported);
    assert_eq!(archived.actual_path, "Library/Sorted/Record/song.wav");
    let registration = fixture
        .store
        .album_by_key(&root_key, "Library", &release_key)
        .await?
        .context("successful archive updated the registration")?;
    assert_eq!(registration.directory, "Library/Sorted/Record");
    assert_ne!(registration.revision, old_registration.revision);
    assert_eq!(identity(old_directory)?, old_identity);
    assert_eq!(fs::read(&cover)?, b"old attachment");

    track(&fixture.root.join("Inbox/later.wav"), "Record", 3, RELEASE)?;
    let (joined, rows) = fixture.submit(group_into("Inbox", "Library")).await?;
    assert_eq!(
        (joined.updated, joined.skipped, joined.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    assert_eq!(
        Path::new(&row(&rows, "Inbox/later.wav").actual_path).parent(),
        Some(Path::new("Library/Sorted/Record"))
    );
    assert_eq!(fs::read_dir(old_directory)?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn unreadable_registration_is_preserved_when_archive_uses_another_template_path() -> Result<()>
{
    archive_preserves_unreadable_registration(false).await
}

#[tokio::test]
async fn unreadable_registration_is_preserved_when_archive_merges_into_another_path() -> Result<()>
{
    archive_preserves_unreadable_registration(true).await
}

async fn archive_preserves_unreadable_registration(precreate_target: bool) -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let fixture = Fixture::new().await?;
    track(&fixture.root.join("Inbox/first.wav"), "Record", 1, RELEASE)?;
    let (seed, rows) = fixture.submit(group_into("Inbox", "Library")).await?;
    assert_eq!(
        (seed.updated, seed.skipped, seed.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    let root_key = fixture
        .store
        .root_key(&seed.id)
        .await?
        .context("album job root")?;
    let release_key = format!("mb:{RELEASE}");
    let registered = fixture
        .store
        .album_by_key(&root_key, "Library", &release_key)
        .await?
        .context("successful group registered the album")?;
    let old_track = fixture
        .root
        .join(&row(&rows, "Inbox/first.wav").actual_path);
    let old_directory = fixture.root.join(&registered.directory);
    assert_eq!(old_track.parent(), Some(old_directory.as_path()));
    let old_identity = identity(&old_directory)?;
    let old_bytes = fs::read(&old_track)?;

    let source = "Inbox/New/song.wav";
    let target = "Library/Sorted/Record/song.wav";
    if precreate_target {
        fs::create_dir_all(fixture.root.join("Library/Sorted/Record"))?;
    }
    track(&fixture.root.join(source), "Record", 2, RELEASE)?;
    let incoming_identity = identity(&fixture.root.join(source))?;
    let original_permissions = fs::metadata(&old_directory)?.permissions();
    fs::set_permissions(&old_directory, fs::Permissions::from_mode(0o000))?;
    let result = fixture
        .submit(archive_into("Inbox", "Library", "Sorted/{album}"))
        .await;
    fs::set_permissions(&old_directory, original_permissions)?;

    let (job, rows) = result?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 0, 0),
        "{rows:?}"
    );
    let item = row(&rows, source);
    assert_eq!(item.status, ItemStatus::Updated);
    if precreate_target {
        assert_reason(item, "album_merged");
    }
    assert_eq!(item.actual_path, target);
    assert_eq!(identity(&fixture.root.join(target))?, incoming_identity);
    assert!(!fixture.root.join(source).exists());
    assert_eq!(identity(&old_directory)?, old_identity);
    assert_eq!(fs::read(&old_track)?, old_bytes);
    assert_eq!(
        fixture
            .store
            .album_by_key(&root_key, "Library", &release_key)
            .await?
            .as_ref(),
        Some(&registered)
    );
    let details = fixture.details(&job, source).await?;
    let [error] = details.file_errors.as_slice() else {
        anyhow::bail!("expected the registration verification diagnostic: {details:?}");
    };
    assert_eq!(error.stage, FileErrorStage::Plan);
    assert!(
        error.message.contains(&registered.directory)
            && error.message.contains("Permission denied"),
        "{error:?}"
    );
    Ok(())
}

#[tokio::test]
async fn archive_chain_releases_its_targets_before_moving_upstream() -> Result<()> {
    let fixture = Fixture::new().await?;
    let steps = [
        ("Inbox/A/a.wav", "B", RELEASE, "Inbox/B/a.wav"),
        ("Inbox/B/b.wav", "C", OTHER_RELEASE, "Inbox/C/b.wav"),
        ("Inbox/C/c.wav", "D", THIRD_RELEASE, "Inbox/D/c.wav"),
    ];
    for (source, album, release, _) in steps {
        track(&fixture.root.join(source), album, 1, release)?;
    }
    let identities = steps.map(|(source, _, _, _)| identity(&fixture.root.join(source)));

    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Inbox", "{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (3, 0, 0),
        "{rows:?}"
    );
    for ((source, _, _, target), original) in steps.into_iter().zip(identities) {
        assert_eq!(row(&rows, source).actual_path, target);
        assert_eq!(identity(&fixture.root.join(target))?, original?);
        assert!(!fixture.root.join(source).exists());
    }
    Ok(())
}

#[tokio::test]
async fn completed_in_place_dependency_releases_waiter_to_merge() -> Result<()> {
    let fixture = Fixture::new().await?;
    let upstream = "Inbox/A/a.wav";
    let stationary = "Inbox/B/b.wav";
    track(&fixture.root.join(upstream), "B", 1, RELEASE)?;
    track(&fixture.root.join(stationary), "B", 2, RELEASE)?;

    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Inbox", "{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.unchanged, job.skipped, job.failed),
        (1, 1, 0, 0),
        "{rows:?}"
    );
    assert_eq!(row(&rows, stationary).status, ItemStatus::Unchanged);
    assert_reason(row(&rows, upstream), "album_merged");
    assert_eq!(row(&rows, upstream).actual_path, "Inbox/B/a.wav");
    assert_plan(
        &fixture.details_json(&job, upstream).await?,
        "Inbox/A",
        "Inbox/B",
        "Inbox/B",
        "merge",
        "same_release",
    );
    Ok(())
}

#[tokio::test]
async fn two_cycle_skips_only_its_members_and_releases_downstream_waiter() -> Result<()> {
    let fixture = Fixture::new().await?;
    let a = "Inbox/A/a.wav";
    let b = "Inbox/B/b.wav";
    let downstream = "Inbox/Downstream/d.wav";
    let independent = "Inbox/Independent/i.wav";
    for (source, album, release) in [
        (a, "B", RELEASE),
        (b, "A", OTHER_RELEASE),
        (downstream, "A", RELEASE),
        (independent, "Ready", THIRD_RELEASE),
    ] {
        track(&fixture.root.join(source), album, 1, release)?;
    }
    let cycle_before = [
        identity(&fixture.root.join(a))?,
        identity(&fixture.root.join(b))?,
    ];

    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Inbox", "{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (2, 2, 0),
        "{rows:?}"
    );
    for (source, album, target) in [(a, "Inbox/A", "Inbox/B"), (b, "Inbox/B", "Inbox/A")] {
        let item = row(&rows, source);
        assert_eq!(item.status, ItemStatus::Skipped);
        assert_eq!(item.reason.as_deref(), Some("album_dependency_cycle"));
        assert_eq!(item.actual_path, source);
        assert_plan(
            &fixture.details_json(&job, source).await?,
            album,
            target,
            target,
            "cycle",
            "dependency_cycle",
        );
    }
    assert_eq!(
        [
            identity(&fixture.root.join(a))?,
            identity(&fixture.root.join(b))?
        ],
        cycle_before
    );
    assert_reason(row(&rows, downstream), "album_merged");
    assert_eq!(row(&rows, downstream).actual_path, "Inbox/A/d.wav");
    assert_plan(
        &fixture.details_json(&job, downstream).await?,
        "Inbox/Downstream",
        "Inbox/A",
        "Inbox/A",
        "merge",
        "same_release",
    );
    assert_eq!(row(&rows, independent).actual_path, "Inbox/Ready/i.wav");
    Ok(())
}

#[tokio::test]
async fn external_lock_parks_a_dependency_without_blocking_ready_album_or_creating_cycle()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let a = "Inbox/A/a.wav";
    let b = "Inbox/B/b.wav";
    let independent = "Inbox/Independent/i.wav";
    track(&fixture.root.join(a), "B", 1, RELEASE)?;
    track(&fixture.root.join(b), "C", 1, OTHER_RELEASE)?;
    track(&fixture.root.join(independent), "Ready", 1, THIRD_RELEASE)?;
    let locked = File::open(fixture.root.join(b))?;
    flock(&locked, FlockOperation::NonBlockingLockExclusive)?;

    let job = fixture
        .enqueue(archive_into("Inbox", "Inbox", "{album}"))
        .await?;
    let observed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, stats) = fixture
                .request("GET", &format!("/api/jobs/{}/stats", job.id), Value::Null)
                .await?;
            ensure!(status == StatusCode::OK, "{status} {stats}");
            if stats["file_waiting"]["count"].as_i64().unwrap_or_default() > 0
                && fixture.root.join("Inbox/Ready/i.wav").exists()
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let both_still_present = fixture.root.join(a).is_file() && fixture.root.join(b).is_file();
    flock(&locked, FlockOperation::Unlock)?;
    observed.context("independent album never moved while its neighbor waited on flock")??;
    assert!(both_still_present);

    let (completed, rows) = fixture.finish(&job.id).await?;
    assert_eq!(
        (completed.updated, completed.skipped, completed.failed),
        (3, 0, 0),
        "{rows:?}"
    );
    assert_eq!(row(&rows, a).actual_path, "Inbox/B/a.wav");
    assert_eq!(row(&rows, b).actual_path, "Inbox/C/b.wav");
    Ok(())
}

#[tokio::test]
async fn unreadable_target_reports_real_error_without_treating_it_as_empty() -> Result<()> {
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let fixture = Fixture::new().await?;
    let source = "Inbox/New/song.wav";
    let target = fixture.root.join("Library/Record");
    track(&fixture.root.join(source), "Record", 1, RELEASE)?;
    track(&target.join("preexisting.wav"), "Record", 1, OTHER_RELEASE)?;
    let original = identity(&target.join("preexisting.wav"))?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o000))?;
    let result = fixture
        .submit(archive_into("Inbox", "Library", "{album}"))
        .await;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
    let (job, rows) = result?;
    let item = row(&rows, source);
    assert_eq!(job.updated, 0, "{rows:?}");
    assert!(matches!(
        item.status,
        ItemStatus::Skipped | ItemStatus::Failed
    ));
    assert_ne!(item.reason.as_deref(), Some("album_merged"));
    let details = fixture.details(&job, source).await?;
    let [error] = details.file_errors.as_slice() else {
        anyhow::bail!("missing target diagnostic: {details:?}");
    };
    assert_eq!(error.stage, FileErrorStage::Plan);
    assert!(
        error.message.contains("Library/Record") && error.message.contains("Permission denied"),
        "{error:?}"
    );
    assert!(fixture.root.join(source).is_file());
    assert_eq!(identity(&target.join("preexisting.wav"))?, original);
    assert_eq!(fs::read_dir(fixture.root.join("Library"))?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn mixed_directory_counts_and_shortcut_selection_span_every_page() -> Result<()> {
    let fixture = Fixture::new().await?;
    for index in 0..19 {
        let directory = fixture.root.join(format!("Inbox/Mixed{index:02}"));
        track(&directory.join("first.wav"), "Record", 1, RELEASE)?;
        track(&directory.join("second.wav"), "Record", 2, OTHER_RELEASE)?;
        fs::write(directory.join("cover.jpg"), b"shared attachment")?;
    }
    track(
        &fixture.root.join("Inbox/Ready/normal.wav"),
        "Normal",
        1,
        RELEASE,
    )?;

    let (job, rows) = fixture
        .submit(archive_into("Inbox", "Library", "{album}"))
        .await?;
    assert_eq!(
        (job.updated, job.skipped, job.failed),
        (1, 38, 0),
        "{rows:?}"
    );
    let prefix = format!("/api/jobs/{}", job.id);
    let (status, counts) = fixture
        .request("GET", &format!("{prefix}/reason-counts"), Value::Null)
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(counts["album_mixed_releases"], 38, "{counts}");
    assert_eq!(counts["album_mixed_directories"], 19, "{counts}");

    let mut paged = BTreeSet::new();
    let mut second_tracks = BTreeSet::new();
    for (offset, expected) in [(0, 17), (17, 17), (34, 4)] {
        let (status, body) = fixture
            .request(
                "GET",
                &format!("{prefix}/items?reason=album_mixed_releases&offset={offset}&limit=17"),
                Value::Null,
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        let page: Vec<JobFile> = serde_json::from_value(body)?;
        assert_eq!(page.len(), expected);
        for row in page {
            let id = row
                .current
                .context("mixed file must still be selectable")?
                .id;
            if row.result.path.ends_with("/second.wav") {
                second_tracks.insert(id.clone());
            }
            assert!(paged.insert(id));
        }
    }

    let (status, before) = fixture.request("GET", "/api/jobs", Value::Null).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(paged.len(), 38);
    assert_eq!(second_tracks.len(), 19);
    for (query, expected) in [("", &paged), ("second.wav", &second_tracks)] {
        let (status, selected) = fixture
            .request(
                "POST",
                &format!("{prefix}/selection"),
                json!({"reason":"album_mixed_releases","q":query}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        let selected: BTreeSet<String> = serde_json::from_value(selected["ids"].clone())?;
        assert_eq!(&selected, expected);
    }
    let (status, after) = fixture.request("GET", "/api/jobs", Value::Null).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before, after);
    for index in 0..19 {
        let directory = fixture.root.join(format!("Inbox/Mixed{index:02}"));
        assert_eq!(fs::read(directory.join("cover.jpg"))?, b"shared attachment");
    }
    Ok(())
}

#[test]
fn archive_preserves_verified_online_date_across_restart_and_outage() -> Result<()> {
    archive_with_local_date_after_outage("2004", "2004-03-15", ItemStatus::Unchanged)
}

#[test]
fn archive_prefers_conflicting_local_date_for_same_mbid_after_outage() -> Result<()> {
    archive_with_local_date_after_outage("2005-02-01", "2005-02-01", ItemStatus::Updated)
}

fn archive_with_local_date_after_outage(
    local_date: &str,
    expected_date: &str,
    expected_status: ItemStatus,
) -> Result<()> {
    let source = "Inbox/Searching/song.wav";
    let target = "Library/Record (2004-03-15)/song.wav";
    let mut request = archive_into("Inbox", "Library", "{album} ({date})");
    request["archive_albums"]["lookup_release_date"] = json!(true);
    request["archive_albums"]["catalogs"] = json!(["musicbrainz"]);

    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    };
    let (temp, initial, bytes) = runtime()?.block_on(async {
        let (fixture, requests) = release_date_fixture().await?;
        let path = fixture.root.join(source);
        track(&path, "Record", 1, RELEASE)?;
        let initial = identity(&path)?;
        let bytes = fs::read(&path)?;
        let (job, rows) = fixture.submit(request.clone()).await?;
        assert_eq!(
            (job.updated, job.skipped, job.failed),
            (1, 0, 0),
            "{rows:?}"
        );
        assert_eq!(row(&rows, source).actual_path, target);
        assert_eq!(
            *requests.lock().unwrap(),
            [format!("GET /ws/2/release/{RELEASE}")]
        );
        assert_eq!(
            fixture.details(&job, source).await?.sources[0].outcome,
            LookupOutcome::Found
        );
        let root_key = fixture
            .store
            .root_key(&job.id)
            .await?
            .context("archive job root")?;
        let registration = fixture
            .store
            .album_by_key(&root_key, "Library", &format!("mb:{RELEASE}"))
            .await?
            .context("successful archive registered the dated album")?;
        assert!(
            registration
                .evidence
                .as_deref()
                .is_some_and(|evidence| evidence.contains("2004-03-15")),
            "{registration:?}"
        );
        anyhow::Ok((fixture._temp.clone(), initial, bytes))
    })?;

    // Reopen the same library and refresh against an unavailable provider.
    runtime()?.block_on(async {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let outage = Router::new().fallback({
            let requests = requests.clone();
            move |request: Request<Body>| {
                let requests = requests.clone();
                async move {
                    requests
                        .lock()
                        .unwrap()
                        .push(request.uri().path().to_owned());
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, outage).await });
        let fixture = Fixture::open(temp, local_providers(&base)?).await?;
        request["directory"] = json!("Library");
        request["archive_albums"]["prefer_cache"] = json!(false);
        let (job, rows) = fixture.submit(request.clone()).await?;
        let details = fixture.details(&job, target).await?;
        assert_eq!(details.sources[0].outcome, LookupOutcome::Failed);
        assert_eq!(details.sources[0].usage.network_requests, 1);
        assert_eq!(details.sources[0].usage.cache_hits, 0);
        assert_eq!(
            *requests.lock().unwrap(),
            [format!("/ws/2/release/{RELEASE}")]
        );
        assert_eq!(
            (job.unchanged, job.updated, job.skipped, job.failed),
            (1, 0, 0, 0),
            "{rows:?}"
        );
        assert_eq!(row(&rows, target).actual_path, target);
        assert_eq!(identity(&fixture.root.join(target))?, initial);
        assert_eq!(fs::read(fixture.root.join(target))?, bytes);
        assert!(!fixture.root.join("Library/Record").exists());

        let dated_track = fixture.root.join(target);
        write_track(
            &dated_track,
            "Record",
            1,
            Some(RELEASE),
            Some((ItemKey::ReleaseDate, local_date)),
            Some("Album Artist"),
        )?;
        assert_eq!(identity(&dated_track)?, initial);
        let edited_bytes = fs::read(&dated_track)?;
        assert_ne!(edited_bytes, bytes);
        let (job, rows) = fixture.submit(request.clone()).await?;
        assert_eq!((job.skipped, job.failed), (0, 0), "{rows:?}");
        let item = row(&rows, target);
        assert_eq!(item.status, expected_status, "{rows:?}");
        let expected_directory = format!("Library/Record ({expected_date})");
        let expected_track = format!("{expected_directory}/song.wav");
        assert_eq!(item.actual_path, expected_track);
        assert_eq!(identity(&fixture.root.join(&expected_track))?, initial);
        assert_eq!(fs::read(fixture.root.join(&expected_track))?, edited_bytes);
        let root_key = fixture
            .store
            .root_key(&job.id)
            .await?
            .context("archive job root")?;
        let registration = fixture
            .store
            .album_by_key(&root_key, "Library", &format!("mb:{RELEASE}"))
            .await?
            .context("archive registration after local date edit")?;
        assert_eq!(registration.directory, expected_directory);
        let evidence: Value = serde_json::from_str(
            registration
                .evidence
                .as_deref()
                .context("saved date evidence")?,
        )?;
        let saved_date = evidence["release"]["naming_date"]
            .as_str()
            .or_else(|| evidence["release"]["local_date"].as_str());
        assert_eq!(saved_date, Some(expected_date), "{evidence:#}");

        request["archive_albums"]["directory_template"] = json!("{album}");
        let (job, rows) = fixture.submit(request).await?;
        assert_eq!(
            (job.updated, job.skipped, job.failed),
            (1, 0, 0),
            "{rows:?}"
        );
        assert_eq!(
            row(&rows, &expected_track).actual_path,
            "Library/Record/song.wav"
        );
        assert_eq!(
            identity(&fixture.root.join("Library/Record/song.wav"))?,
            initial
        );
        assert!(!fixture.root.join(expected_track).exists());
        Ok(())
    })
}
