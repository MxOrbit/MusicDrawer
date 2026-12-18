use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::json;

use super::{ProtectedPaths, RecoveryEvidence, inspect_link};
use crate::{
    application::{
        Application,
        cleanup::scan::{self, ScanInput},
        queued,
    },
    domain::{
        cleanup::{CleanupCategory, CleanupFindingKind as Finding, CleanupOptions},
        jobs::{JobKind, JobStatus},
    },
    infrastructure::{
        filesystem::{
            album_copy::{self, CopyProof, ProofContext},
            identity, links,
        },
        providers::Providers,
        storage::{ArchiveOutputRecord, ManagedLink, Store},
    },
};

#[tokio::test]
async fn direct_cleanup_protection_follows_normalized_managed_link_paths() -> Result<()> {
    let store = Store::connect("sqlite::memory:").await?;
    let root = "direct-cleanup-protection";
    for (link, target) in [
        ("Aliases/Track.lrc", "music/Ａlbum/Track.lrc"),
        ("Z/Forward.lrc", "aliases/TRACK.lrc"),
        ("Z/Unrelated.lrc", "Music/Albums/Track.lrc"),
    ] {
        assert!(
            store
                .save_managed_link(
                    root,
                    &ManagedLink {
                        link_path: link.into(),
                        target_path: target.into(),
                        receipt: "protection fixture".into(),
                    },
                    None
                )
                .await?
        );
    }
    let mut protected = ProtectedPaths::default();
    protected.tree("MUSIC/Album");
    protected.follow_managed_aliases(&store, root).await?;
    assert!(protected.contains("aliases/track.lrc"));
    assert!(protected.contains("z/forward.lrc"));
    assert!(!protected.contains("z/unrelated.lrc"));
    Ok(())
}

#[test]
fn link_diagnosis_resolves_paths_and_reports_inaccessible_targets() -> Result<()> {
    let test = tempfile::tempdir()?;
    let root = test.path().canonicalize()?;
    fs::create_dir_all(root.join("a/b"))?;
    fs::create_dir(root.join("aliases"))?;
    fs::write(root.join("a/track.flac"), b"audio")?;
    symlink("../a/b/../track.flac", root.join("aliases/valid"))?;
    symlink("../a/missing", root.join("aliases/missing"))?;
    symlink("../a/missing/leaf", root.join("aliases/missing-parent"))?;
    symlink("missing-parent", root.join("aliases/nested-missing-parent"))?;
    symlink("loop2/next", root.join("aliases/loop1"))?;
    symlink("loop1", root.join("aliases/loop2"))?;
    for n in 0..66 {
        symlink(
            format!("long-{}", n + 1),
            root.join(format!("aliases/long-{n}")),
        )?;
    }
    symlink("valid", root.join("aliases/long-66"))?;

    let (valid, finding) = inspect_link(&root, "aliases/valid", false)?;
    assert_eq!(valid.raw_target, "../a/b/../track.flac");
    assert_eq!(Path::new(&valid.resolved_target), root.join("a/track.flac"));
    assert_eq!(finding, None);
    for (name, expected) in [
        ("missing", Finding::TargetMissing),
        ("missing-parent", Finding::TargetParentMissing),
        ("nested-missing-parent", Finding::TargetParentMissing),
        ("loop1", Finding::LinkLoop),
        ("long-0", Finding::LinkUnverifiable),
    ] {
        let (link, finding) = inspect_link(&root, &format!("aliases/{name}"), false)?;
        assert_eq!(finding, Some(expected), "{name}: {link:?}");
        assert_eq!(link.detail.is_some(), expected == Finding::LinkUnverifiable);
    }

    let external = tempfile::tempdir()?;
    let outside = external.path().join("track.flac");
    fs::write(&outside, b"unrelated audio")?;
    symlink(&outside, root.join("aliases/external"))?;
    assert_eq!(inspect_link(&root, "aliases/external", false)?.1, None);
    if !rustix::process::geteuid().is_root() {
        let permissions = fs::metadata(external.path())?.permissions();
        fs::set_permissions(external.path(), fs::Permissions::from_mode(0o0))?;
        let result = inspect_link(&root, "aliases/external", false);
        fs::set_permissions(external.path(), permissions)?;
        let (link, finding) = result?;
        assert_eq!(finding, Some(Finding::LinkUnverifiable));
        assert_eq!(
            link.detail.as_deref(),
            Some(rustix::io::Errno::ACCESS.to_string().as_str())
        );
    }
    Ok(())
}

#[tokio::test]
async fn managed_alias_survives_missing_target_but_loses_status_after_replacement() -> Result<()> {
    let test = tempfile::tempdir()?;
    let root = test.path().canonicalize()?;
    let alias = "Aliases/Track.flac";
    let target = "Source/Track.flac";
    fs::create_dir(root.join("Aliases"))?;
    fs::create_dir(root.join("Source"))?;
    fs::write(root.join(target), b"audio")?;
    let links::Preparation::Ready(mut intent) =
        links::prepare_create(&root, alias, "Aliases", target, &identity(&root, target)?)?
    else {
        bail!("expected fresh link intent")
    };
    let receipt = loop {
        match links::advance(&root, &intent)? {
            links::Step::Checkpoint(next) => intent = next,
            links::Step::Done(receipt) => break receipt,
            outcome => bail!("unexpected link outcome {outcome:?}"),
        }
    };
    let app = isolated_app(&root).await?;
    let key = app.inventory_root_key()?;
    let row = ManagedLink {
        link_path: alias.into(),
        target_path: target.into(),
        receipt: serde_json::to_string(&receipt)?,
    };
    assert!(app.store.save_managed_link(key, &row, None).await?);
    fs::remove_file(root.join(target))?;
    let evidence = RecoveryEvidence::load(&app, "Aliases").await?;
    assert!(evidence.managed(&root, alias));
    assert_eq!(
        inspect_link(&root, alias, true)?.1,
        Some(Finding::TargetMissing)
    );
    let raw = fs::read_link(root.join(alias))?;
    fs::rename(root.join(alias), root.join("original-link"))?;
    symlink(raw, root.join(alias))?;
    assert!(!evidence.managed(&root, alias));
    assert_eq!(app.store.managed_link(key, alias).await?, Some(row));
    Ok(())
}

const CRASH_FIXTURE: &str = "MUSICDRAWER_T06_COPY_CHECKPOINT_DIR";
const SOURCE: &str = "Source/Track.wav";
const TARGET: &str = "Output/Track.wav";
const AUDIO: &[u8] = b"original test track";

#[tokio::test]
async fn interrupted_album_copy_retains_proven_abandoned_stage() -> Result<()> {
    if let Some(fixture) = std::env::var_os(CRASH_FIXTURE) {
        let fixture = Path::new(&fixture);
        let root = fixture.join("music");
        album_copy::ensure_recorded(
            &root,
            SOURCE,
            &identity(&root, SOURCE)?,
            "Output",
            TARGET,
            None,
            ProofContext {
                previous: None,
                preexisting_audio: None,
                save: &mut |proof| {
                    fs::write(
                        fixture.join("copy-checkpoint.json"),
                        serde_json::to_vec(proof)?,
                    )?;
                    std::process::exit(0);
                },
            },
        )?;
        bail!("copy did not checkpoint its stage");
    }

    let test = tempfile::tempdir()?;
    let fixture = test.path().canonicalize()?;
    let root = fixture.join("music");
    fs::create_dir_all(root.join("Source"))?;
    fs::create_dir(root.join("Output"))?;
    fs::write(root.join(SOURCE), AUDIO)?;
    let crash = Command::new(std::env::current_exe()?)
        .args(["--exact", "application::cleanup::recovery::tests::interrupted_album_copy_retains_proven_abandoned_stage"])
        .env(CRASH_FIXTURE, &fixture)
        .output()?;
    assert!(
        crash.status.success(),
        "{}",
        String::from_utf8_lossy(&crash.stderr)
    );
    let checkpoint: CopyProof =
        serde_json::from_slice(&fs::read(fixture.join("copy-checkpoint.json"))?)?;
    let stage = checkpoint.stages[0].directory().to_owned();
    let slot = format!("{stage}/audio");
    assert_eq!(fs::read(root.join(&slot))?, AUDIO);
    assert!(!root.join(TARGET).exists());

    let app = isolated_app(&root).await?;
    let key = app.inventory_root_key()?;
    let input = identity(&root, SOURCE)?;
    let mut job = queued(JobKind::ArchiveMusic, "Source".into())?;
    job.archive_music = Some(serde_json::from_value(json!({
        "tracks": {"output": "copy", "destination": "Output"}
    }))?);
    app.store.create_scoped(&job, key).await?;
    assert!(
        !RecoveryEvidence::load(&app, "Output")
            .await?
            .protects("Output/unrelated")
    );
    app.store
        .set_status(&job.id, JobStatus::Running, None)
        .await?;
    assert!(
        RecoveryEvidence::load(&app, "Output")
            .await?
            .protects("Output/unrelated")
    );
    app.store
        .save_intent(
            &job.id,
            SOURCE,
            &crate::application::albums::GroupPlan::track_checkpoint(
                &root, &job, SOURCE, TARGET, None,
            )?,
        )
        .await?;
    app.store
        .mark_file_inventory_scope(&job.id, SOURCE, SOURCE, SOURCE)
        .await?;
    app.store
        .save_copy_proof(
            &job.id,
            SOURCE,
            TARGET,
            &serde_json::to_string(&checkpoint)?,
        )
        .await?;
    app.store
        .set_status(&job.id, JobStatus::Interrupted, None)
        .await?;
    let pending = RecoveryEvidence::load(&app, "Output").await?;
    assert!(pending.protects(&stage));
    assert!(!pending.protects("Output/unrelated"));
    assert!(!pending.artifact(&root, &stage));

    let mut verified = None;
    assert!(matches!(
        album_copy::ensure_recorded(
            &root,
            SOURCE,
            &input,
            "Output",
            TARGET,
            None,
            ProofContext {
                previous: Some(&checkpoint),
                preexisting_audio: None,
                save: &mut |proof| {
                    verified = Some(proof.clone());
                    Ok(())
                },
            },
        )?,
        album_copy::Outcome::Verified { .. }
    ));
    let mut verified = verified.context("missing resumed copy receipt")?;
    verified.stages.retain(|stage| stage.attached(&root));
    verified.seal_verified();
    assert_eq!(verified.stages.len(), 1);
    let row = ArchiveOutputRecord {
        source: SOURCE.into(),
        proposed: TARGET.into(),
        target: TARGET.into(),
        proof: serde_json::to_string(&json!({ "copy": verified }))?,
    };
    assert!(app.store.save_archive_output(key, &row, None).await?);
    assert!(
        !RecoveryEvidence::load(&app, "Output")
            .await?
            .artifact(&root, &stage)
    );
    app.store.clear_intent(&job.id, SOURCE).await?;

    let foreign = format!("Output/.musicdrawer-copy-{}", uuid::Uuid::new_v4().simple());
    fs::create_dir(root.join(&foreign))?;
    let rescue = format!(
        "Output/.musicdrawer-attachment-{}",
        uuid::Uuid::new_v4().simple()
    );
    fs::create_dir(root.join(&rescue))?;
    let evidence = RecoveryEvidence::load(&app, "Output").await?;
    assert!(evidence.artifact(&root, &stage));
    assert!(evidence.artifact(&root, &slot));
    assert!(!evidence.artifact(&root, &foreign));
    assert!(
        RecoveryEvidence::load(&app, &stage)
            .await?
            .artifact(&root, &stage)
    );
    let mut found = Vec::new();
    scan::scan(
        ScanInput {
            root: root.clone(),
            directory: "Output".into(),
            options: CleanupOptions {
                categories: vec![
                    CleanupCategory::TemporaryArtifact,
                    CleanupCategory::EmptyDirectory,
                ],
                ..CleanupOptions::default()
            },
            protected_dirs: vec![String::new()],
            ignores: std::sync::Arc::new(|_| false),
            event_directories: None,
            busy_timeout: Duration::ZERO,
            active_files: None,
            live_activity: None,
            progress: None,
            recovery: evidence,
        },
        |record| {
            found.push(record);
            Ok(())
        },
        || Ok(()),
    )?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].candidate.entry.path, stage);
    assert_eq!(
        found[0].candidate.categories,
        [CleanupCategory::TemporaryArtifact]
    );
    assert_eq!(found[0].members[0].entry.path, slot);
    assert_eq!(fs::read(root.join(SOURCE))?, AUDIO);
    assert_eq!(fs::read(root.join(TARGET))?, AUDIO);
    assert_eq!(fs::read(root.join(&slot))?, AUDIO);
    assert!(root.join(&foreign).is_dir());
    assert!(root.join(&rescue).is_dir());

    fs::rename(root.join(&stage), root.join("displaced"))?;
    fs::create_dir(root.join(&stage))?;
    fs::set_permissions(root.join(&stage), fs::Permissions::from_mode(0o700))?;
    fs::write(root.join(&slot), AUDIO)?;
    let evidence = RecoveryEvidence::load(&app, "Output").await?;
    assert!(!evidence.artifact(&root, &stage));
    assert!(!evidence.artifact(&root, &slot));
    assert_eq!(app.store.archive_output(key, TARGET).await?, Some(row));
    Ok(())
}

async fn isolated_app(root: &Path) -> Result<Application> {
    let mut app = Application::start(
        root.to_owned(),
        Store::connect("sqlite::memory:").await?,
        Providers::new()?,
    );
    app.queue.wait_ready().await;
    app.store = Store::connect("sqlite::memory:").await?;
    Ok(app)
}
