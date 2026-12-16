use super::*;
use crate::{
    domain::organization::{AlbumTags, release_identities},
    infrastructure::{
        filesystem::{identity, links},
        providers::Providers,
        storage::{ManagedLink, Store},
    },
};
use lofty::{
    config::WriteOptions,
    id3::v2::Id3v2Tag,
    prelude::{Accessor, ItemKey, TagExt},
    tag::{Tag, TagType},
};
use std::fs;

const RELEASE: &str = "ce8bc458-d683-4ae3-a1f1-e0a17b0f07d8";
const OTHER: &str = "1f2a8d0f-2124-4c24-b8d0-c7f59e4510b1";

async fn fixture() -> Result<(tempfile::TempDir, Application)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::create_dir(root.join("Library"))?;
    fs::create_dir_all(root.join("Inbox/FLAC"))?;
    fs::create_dir(root.join("Inbox/MP3"))?;
    fs::create_dir(root.join("Unrelated"))?;
    let local = "http://127.0.0.1:9";
    let app = Application::start(
        root,
        Store::connect("sqlite::memory:").await?,
        Providers::with_endpoints(local, local, local)?,
    );
    app.queue.wait_ready().await;
    Ok((temp, app))
}

fn release() -> ReleaseIdentity {
    release_identities(&AlbumTags {
        albums: vec!["Record".into()],
        album_artists: vec!["Artist".into()],
        release_ids: vec![RELEASE.into()],
        ..Default::default()
    })
    .remove(0)
}

fn check_confirmed(mut row: AlbumDirectory, plan: &FolderPlan) -> Result<()> {
    let mut proof: serde_json::Value = serde_json::from_str(row.evidence.as_deref().unwrap())?;
    let target = proof
        .as_object_mut()
        .unwrap()
        .remove("target_identity")
        .context("confirmed target identity")?;
    assert!(target.as_str().is_some_and(|key| key.starts_with("dir:")));
    let planned: serde_json::Value =
        serde_json::from_str(plan.output.evidence.as_deref().unwrap())?;
    assert_eq!(proof, planned);
    row.evidence.clone_from(&plan.output.evidence);
    assert_eq!(row, plan.output);
    Ok(())
}

fn write_audio(app: &Application, path: &str, id: &str) -> Result<()> {
    let path = app.root.join(path);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(
        &path,
        b"RIFF\x34\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0\
          data\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    )?;
    let mut tags = Tag::new(TagType::Id3v2);
    tags.set_title("Song".into());
    tags.set_album("Record".into());
    tags.insert_text(ItemKey::AlbumArtist, "Artist".into());
    let mut id3 = Id3v2Tag::from(tags);
    id3.insert_user_text("MusicBrainz Album Id".into(), id.into());
    id3.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

async fn plan(
    app: &Application,
    proposed: &str,
    source: &str,
    container: Option<&str>,
    disc: Option<&str>,
) -> Result<FolderPlan> {
    let relative = disc.map_or_else(|| "one.wav".into(), |name| format!("{name}/one.wav"));
    let destination = app
        .music_destination(
            "Library",
            proposed,
            &relative,
            &release(),
            source,
            container,
            &[],
            &AlbumRule::default(),
            AlbumRule::default().primary_output(),
            false,
        )
        .await?;
    let folder = destination
        .folder_plan()
        .context("Expected an album folder")?;
    assert_eq!(
        destination.path,
        format!("{}/one.wav", folder.member_directory)
    );
    Ok(folder.clone())
}

#[tokio::test]
async fn destination_rechecks_unseen_custom_and_unknown_disc_siblings() -> Result<()> {
    use crate::domain::organization::DiscMode;

    for foreign in [
        "Unknown Disc",
        "Volume 2",
        "VOLUME 10",
        "Bonus",
        "Set 12/Part 12",
    ] {
        let (_temp, app) = fixture().await?;
        let custom = foreign != "Unknown Disc";
        let template = if foreign.contains('/') {
            "Set {disc}/Part {disc}"
        } else {
            "Volume {disc}"
        };
        let rule = AlbumRule {
            destination: Some("Library".into()),
            directory_template: "{album}".into(),
            disc_mode: if custom {
                DiscMode::Custom
            } else {
                DiscMode::Auto
            },
            disc_template: custom.then(|| template.into()),
            fallback_disc: custom.then(|| "Bonus".into()),
            ..Default::default()
        };
        let target = "Library/Record";
        let relative = if custom {
            format!("{}/one.wav", template.replace("{disc}", "1"))
        } else {
            "CD1/one.wav".into()
        };
        let candidate = app
            .music_destination(
                "Library",
                target,
                &relative,
                &release(),
                "Inbox",
                None,
                &[],
                &rule,
                rule.primary_output(),
                false,
            )
            .await?;
        let mut pending: AlbumDestination =
            serde_json::from_str(&serde_json::to_string(&candidate)?)?;
        write_audio(&app, &format!("{target}/{foreign}/peer.wav"), OTHER)?;
        assert!(!pending.recheck(&app, &mut Vec::new()).await?, "{foreign}");
        let adjusted = app
            .music_destination(
                "Library",
                target,
                &relative,
                &release(),
                "Inbox",
                None,
                &[],
                &rule,
                rule.primary_output(),
                false,
            )
            .await?;
        assert_eq!(
            adjusted.folder_plan().unwrap().target,
            "Library/Record - Artist",
            "{foreign}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn custom_discs_are_verified_again_after_the_rule_changes() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let rule = AlbumRule {
        destination: Some("Library".into()),
        disc_mode: crate::domain::organization::DiscMode::Custom,
        disc_template: Some("Parts/Vol {disc}".into()),
        ..Default::default()
    };
    let target = "Library/Record";
    let peer = "Library/Record/Parts/Vol 2/peer.wav";
    write_audio(&app, peer, RELEASE)?;
    let destination = app
        .music_destination(
            "Library",
            target,
            "Parts/Vol 1/song.wav",
            &release(),
            "Inbox",
            None,
            &[],
            &rule,
            rule.primary_output(),
            false,
        )
        .await?;
    let first = destination.folder_plan().unwrap();
    assert_eq!(first.target, target);
    write_audio(&app, &destination.path, RELEASE)?;
    app.confirm_folder(first).await?;
    assert_eq!(
        app.music_registration(peer).await?.unwrap().directory,
        target
    );
    let flat = plan(&app, target, "Inbox", None, None).await?;
    write_audio(&app, "Library/Record/another.wav", RELEASE)?;
    app.confirm_folder(&flat).await?;
    write_audio(&app, peer, OTHER)?;
    assert!(!app.merge_target_valid(&flat).await?);
    assert_ne!(
        plan(&app, target, "Inbox", None, None).await?.target,
        target
    );
    Ok(())
}

#[tokio::test]
async fn multidisc_evidence_includes_existing_unregistered_peers_and_verified_online_matches()
-> Result<()> {
    let (_temp, app) = fixture().await?;
    let rule = AlbumRule {
        destination: Some("Library".into()),
        directory_template: "{album}".into(),
        ..Default::default()
    };
    let peer = "Library/Record/CD2/peer.wav";
    write_audio(&app, peer, RELEASE)?;
    let mut tags = Id3v2Tag::new();
    tags.set_album("Record".into());
    tags.set_disk(2);
    tags.insert_user_text("MusicBrainz Album Id".into(), RELEASE.into());
    tags.save_to_path(app.root.join(peer), WriteOptions::default())?;
    assert!(
        app.music_multi_disc("Library", &release(), None, &rule)
            .await?
    );
    assert!(
        !app.music_multi_disc("Library", &release(), Some("Inbox"), &rule)
            .await?
    );
    assert!(app.music_registration(peer).await?.is_none());
    fs::rename(app.root.join(peer), app.root.join("Retired.wav"))?;
    assert!(
        !app.music_multi_disc("Library", &release(), None, &rule)
            .await?
    );
    let destination = app
        .music_destination(
            "Library",
            "Library/Record",
            "CD1/first.wav",
            &release(),
            "Inbox",
            None,
            &[],
            &rule,
            rule.primary_output(),
            true,
        )
        .await?;
    write_audio(&app, &destination.path, RELEASE)?;
    app.confirm_folder(destination.folder_plan().unwrap())
        .await?;
    assert!(
        app.music_multi_disc("Library", &release(), None, &rule)
            .await?
    );
    let rerun = app
        .music_destination(
            "Library",
            "Library/Record",
            "CD1/first.wav",
            &release(),
            "Library/Record",
            None,
            &[],
            &rule,
            rule.primary_output(),
            false,
        )
        .await?;
    app.confirm_folder(rerun.folder_plan().unwrap()).await?;
    assert!(
        app.music_multi_disc("Library", &release(), None, &rule)
            .await?
    );
    write_audio(&app, &destination.path, OTHER)?;
    assert!(
        !app.music_multi_disc("Library", &release(), None, &rule)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn registered_multidisc_requires_a_current_member_from_the_same_set() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let source = "Inbox/FLAC";
    let rule = AlbumRule {
        destination: Some("Library".into()),
        directory_template: "{album}".into(),
        ..Default::default()
    };
    let folder = plan(&app, "Library/Record", source, Some(source), Some("CD2")).await?;
    let member = "Library/Record/CD2/one.wav";
    write_audio(&app, member, RELEASE)?;
    let mut tags = Id3v2Tag::new();
    tags.set_album("Record".into());
    tags.set_disk(2);
    tags.insert_user_text("MusicBrainz Album Id".into(), RELEASE.into());
    tags.save_to_path(app.root.join(member), WriteOptions::default())?;
    app.confirm_folder(&folder).await?;
    assert!(
        app.music_multi_disc("Library", &release(), None, &rule)
            .await?
    );
    for container in [source, folder.target.as_str()] {
        assert!(
            app.music_multi_disc("Library", &release(), Some(container), &rule)
                .await?
        );
    }
    assert!(
        !app.music_multi_disc("Library", &release(), Some("Inbox/MP3"), &rule)
            .await?
    );
    fs::rename(app.root.join(source), app.root.join("Retired"))?;
    assert!(
        app.music_multi_disc("Library", &release(), Some("Retired"), &rule)
            .await?
    );
    let continued = plan(
        &app,
        "Library/Record",
        "Retired",
        Some("Retired"),
        Some("CD1"),
    )
    .await?;
    assert_eq!(continued.target, folder.target);
    fs::create_dir(app.root.join(source))?;
    assert!(
        !app.music_multi_disc("Library", &release(), Some(source), &rule)
            .await?
    );
    write_audio(&app, member, OTHER)?;
    assert!(
        !app.music_multi_disc("Library", &release(), None, &rule)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn replacing_a_directory_revokes_both_planned_and_registered_membership() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let source = "Inbox/FLAC";
    let base = "Library/Record";
    let mut pending = app
        .music_destination(
            "Library",
            base,
            "one.wav",
            &release(),
            source,
            Some(source),
            &[],
            &AlbumRule::default(),
            AlbumRule::default().primary_output(),
            false,
        )
        .await?;
    fs::rename(app.root.join(source), app.root.join("Old input"))?;
    fs::create_dir(app.root.join(source))?;
    assert!(!pending.recheck(&app, &mut Vec::new()).await?);
    let fresh = plan(&app, base, source, Some(source), None).await?;
    let output = "Library/Record/one.wav";
    write_audio(&app, output, RELEASE)?;
    app.confirm_folder(&fresh).await?;
    assert!(app.merge_target_valid(&fresh).await?);
    fs::rename(app.root.join(base), app.root.join("Old output"))?;
    write_audio(&app, output, RELEASE)?;
    assert!(app.music_registration(output).await?.is_none());
    assert!(!app.merge_target_valid(&fresh).await?);
    let separate = plan(&app, base, source, Some(source), None).await?;
    assert_eq!(separate.target, "Library/Record - Artist");
    Ok(())
}

#[tokio::test]
async fn independent_sets_survive_lower_vacancies_and_stale_replays() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let root = app.inventory_root_key()?;
    let base = "Library/Record";
    let first = plan(&app, base, "Inbox/FLAC", Some("Inbox/FLAC"), Some("CD1")).await?;
    assert_eq!(first.target, base);
    write_audio(&app, "Library/Record/CD1/one.wav", RELEASE)?;
    app.confirm_folder(&first).await?;
    let next = plan(&app, base, "Inbox/FLAC", Some("Inbox/FLAC"), Some("CD2")).await?;
    assert_eq!(next.target, base);
    let second = plan(&app, base, "Inbox/MP3", Some("Inbox/MP3"), Some("Part Two")).await?;
    assert_eq!(second.target, "Library/Record - Artist");
    let member = "Library/Record - Artist/Part Two/song.wav";
    write_audio(&app, member, RELEASE)?;
    app.confirm_folder(&second).await?;
    let rows = app
        .store
        .album_candidates(root, "Library", "record")
        .await?;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.release_key == release().key()));
    check_confirmed(app.music_registration(member).await?.unwrap(), &second)?;
    assert_eq!(app.music_prior(member, &release()).await?, Some(release()));
    assert!(
        app.music_registration("Library/Record - Artist/Other/file.wav")
            .await?
            .is_none()
    );
    assert!(
        app.store
            .album_by_container(root, "Library", &release().key(), None)
            .await?
            .is_none()
    );
    fs::rename(app.root.join(base), app.root.join("Vacated"))?;
    let same = plan(
        &app,
        base,
        &second.target,
        Some(&second.target),
        Some("PART TWO"),
    )
    .await?;
    assert_eq!(same.target, second.target);
    assert_eq!(same.member_directory, "Library/Record - Artist/Part Two");
    app.confirm_folder(&same).await?;
    app.confirm_folder(&second).await?;
    check_confirmed(app.music_registration(member).await?.unwrap(), &same)?;
    assert!(
        !app.store
            .release_album_directory(root, &second.output)
            .await?
    );
    let changed = plan(
        &app,
        "Library/Artist/Record",
        &second.target,
        Some(&second.target),
        None,
    )
    .await?;
    assert_eq!(changed.target, "Library/Artist/Record");
    write_audio(&app, "Library/Artist/Record/song.wav", RELEASE)?;
    app.confirm_folder(&changed).await?;
    let proof: serde_json::Value =
        serde_json::from_str(changed.output.evidence.as_deref().unwrap())?;
    check_confirmed(
        app.store
            .album_by_container(
                root,
                "Library",
                &release().key(),
                Some(proof["container"].as_str().unwrap()),
            )
            .await?
            .unwrap(),
        &changed,
    )?;
    Ok(())
}

#[tokio::test]
async fn concurrent_independent_container_and_root_input_recheck_the_same_vacancy() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let root = app.inventory_root_key()?;
    let base = "Library/Record";
    let loose = plan(&app, base, "", Some(""), None).await?;
    let set = plan(&app, base, "Inbox", Some("Inbox"), None).await?;
    assert_eq!(loose.target, set.target);
    write_audio(&app, "Library/Record/one.wav", RELEASE)?;
    let (first, second) = tokio::try_join!(
        app.store.confirm_album_directory(root, &loose.output, &[]),
        app.store.confirm_album_directory(root, &set.output, &[]),
    )?;
    assert_ne!(first, second);
    let winner = if first { &loose } else { &set };
    assert_eq!(
        app.music_registration("Library/Record/one.wav").await?,
        Some(winner.output.clone())
    );
    assert!(
        app.store
            .album_by_container(root, "Library", &release().key(), None)
            .await?
            .is_none()
    );
    let (source, container) = if first { ("Inbox", "Inbox") } else { ("", "") };
    let retry = plan(&app, base, source, Some(container), None).await?;
    assert_eq!(retry.target, "Library/Record - Artist");
    let replay: FolderPlan = serde_json::from_str(&serde_json::to_string(&retry)?)?;
    assert!(retry.same_target(&replay));
    let pending = app
        .music_destination(
            "Library",
            base,
            "one.wav",
            &release(),
            source,
            Some(container),
            &[],
            &AlbumRule::default(),
            AlbumRule::default().primary_output(),
            false,
        )
        .await?;
    let mut saved: AlbumDestination = serde_json::from_str(&serde_json::to_string(&pending)?)?;
    write_audio(&app, "Library/Record - Artist/other.wav", OTHER)?;
    assert!(!saved.recheck(&app, &mut vec![]).await?);
    let late = plan(&app, base, source, Some(container), None).await?;
    assert!(!replay.same_target(&late));
    assert_eq!(late.target, "Library/Record - Artist (2)");
    Ok(())
}

#[tokio::test]
async fn flat_paths_never_claim_the_library_or_reserve_a_release() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let flat = app
        .music_destination(
            "Library",
            "Library",
            "song.wav",
            &release(),
            "",
            Some(""),
            &[],
            &AlbumRule::default(),
            AlbumRule::default().primary_output(),
            false,
        )
        .await?;
    assert_eq!(flat.path, "Library/song.wav");
    assert!(flat.folder_plan().is_none());
    let mut track = AlbumDestination::plain(
        String::new(),
        "song.wav".into(),
        AlbumRule::default().primary_output(),
    );
    let mut reserved = vec![];
    assert!(track.recheck(&app, &mut reserved).await?);
    assert!(reserved.is_empty());
    Ok(())
}

#[tokio::test]
async fn independent_secondary_reuses_only_its_own_verified_links_and_copies() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let key = app.inventory_root_key()?;
    let base = "Library/Record";
    let primary_path = "Library/Record/one.wav";
    let primary = plan(&app, base, "Inbox", Some("Inbox"), None).await?;
    write_audio(&app, primary_path, RELEASE)?;
    let mut tags = Id3v2Tag::new();
    tags.set_album("Record\0Collection".into());
    tags.insert_user_text("MusicBrainz Album Id".into(), format!("{RELEASE}\0{OTHER}"));
    tags.save_to_path(app.root.join(primary_path), WriteOptions::default())?;
    app.confirm_folder(&primary).await?;
    let collection = "Library/Collection";
    let second = release_identities(&AlbumTags {
        albums: vec!["Collection".into()],
        release_ids: vec![OTHER.into()],
        ..Default::default()
    })
    .remove(0);
    let source = identity(&app.root, primary_path)?;
    let link = "Library/Collection/one.wav";
    let links::Preparation::Ready(mut intent) =
        links::prepare_create(&app.root, link, "Library", primary_path, &source)?
    else {
        anyhow::bail!("expected a new managed link");
    };
    let receipt = loop {
        match links::advance(&app.root, &intent)? {
            links::Step::Checkpoint(next) => intent = next,
            links::Step::Done(receipt) => break receipt,
            other => anyhow::bail!("unexpected managed link step {other:?}"),
        }
    };
    let managed = ManagedLink {
        link_path: link.into(),
        target_path: primary_path.into(),
        receipt: serde_json::to_string(&receipt)?,
    };
    assert!(app.store.save_managed_link(key, &managed, None).await?);
    let next = app
        .music_destination(
            "Library",
            collection,
            "two.wav",
            &second,
            "Inbox",
            Some("Inbox"),
            std::slice::from_ref(&primary),
            &AlbumRule::default(),
            AlbumRule::default().primary_output(),
            false,
        )
        .await?;
    let folder = next.folder_plan().unwrap();
    assert_eq!(folder.target, collection);
    app.confirm_folder(folder).await?;
    assert!(app.music_registration(link).await?.is_none());
    let foreign = plan(&app, base, "Unrelated", Some("Unrelated"), None).await?;
    let other = app
        .music_destination(
            "Library",
            collection,
            "two.wav",
            &second,
            "Unrelated",
            Some("Unrelated"),
            &[foreign],
            &AlbumRule::default(),
            AlbumRule::default().primary_output(),
            false,
        )
        .await?;
    assert_ne!(other.folder_plan().unwrap().target, collection);

    fs::copy(app.root.join(primary_path), app.root.join(&next.path))?;
    app.confirm_folder(folder).await?;
    let owner = app.music_registration(&next.path).await?.unwrap();
    assert_eq!(owner.release_key, second.key());
    let regrouped = plan(&app, base, base, Some(base), None).await?;
    app.confirm_folder(&regrouped).await?;
    let alternate = app
        .music_destination(
            "Library",
            collection,
            "two.wav",
            &second,
            base,
            Some(base),
            &[regrouped],
            &AlbumRule::default(),
            AlbumRule::default().primary_output(),
            false,
        )
        .await?;
    assert_eq!(alternate.path, next.path);
    assert!(
        alternate
            .has_matching_copy(&app, key, primary_path, &source)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn unified_template_wins_and_requires_physical_consistent_outputs() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let old = plan(&app, "Library/Record", "Inbox", None, None).await?;
    app.confirm_folder(&old).await?;
    assert!(
        app.music_registration("Library/Record/song.wav")
            .await?
            .is_none()
    );
    write_audio(&app, "Library/Record/song.wav", RELEASE)?;
    app.confirm_folder(&old).await?;
    let new_target = "Library/Artist/Record";
    let new = plan(&app, new_target, "Library/Record", None, None).await?;
    assert_eq!(new.target, new_target);
    let member = "Library/Artist/Record/one.wav";
    write_audio(&app, member, RELEASE)?;
    write_audio(&app, "Library/Artist/Record/two.wav", OTHER)?;
    app.confirm_folder(&new).await?;
    assert!(app.music_registration(member).await?.is_none());
    assert_eq!(
        app.music_registration("Library/Record/song.wav").await?,
        Some(old.output)
    );
    let alternative = plan(&app, new_target, "Inbox", None, None).await?;
    assert_eq!(alternative.target, "Library/Artist/Record (2)");
    Ok(())
}

#[tokio::test]
async fn independent_set_does_not_assume_an_unregistered_same_release_is_its_own() -> Result<()> {
    let (_temp, app) = fixture().await?;
    let base = "Library/Record";
    write_audio(&app, "Library/Record/Vol 2/song.wav", RELEASE)?;
    let independent = plan(&app, base, "Inbox", Some("Inbox"), Some("Vol 2")).await?;
    assert_ne!(independent.target, base);
    let merged = plan(&app, base, "Inbox", None, Some("Vol 2")).await?;
    assert_eq!(merged.target, base);
    let current = plan(&app, base, base, Some(base), Some("Vol 2")).await?;
    assert_eq!(current.target, base);
    app.confirm_folder(&current).await?;
    let next = plan(&app, base, "Inbox", Some("Inbox"), Some("Vol 3")).await?;
    assert_eq!(next.target, independent.target);
    Ok(())
}
