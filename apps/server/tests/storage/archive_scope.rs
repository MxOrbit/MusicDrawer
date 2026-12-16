use anyhow::{Context, Result};
use musicdrawer::{
    domain::{
        inventory::{InventoryInput, InventoryObservation, ObservationChange},
        media::Media,
    },
    infrastructure::storage::{ArchiveScopeTarget, ManagedLink, Store},
};
use serde_json::json;
use sqlx::Connection;

use super::{Fixture, published_id, read_observation};

const ROOT: &str = "archive-scope-root";
const SOURCE: &str = "Inbox/唱片/one.wav";
const COPY: &str = "Library/one.wav";
const SOURCE_IDENTITY: &str = "7:42:1700000000:12";
const OTHER_IDENTITY: &str = "7:43:1700000000:12";

fn managed_alias(path: &str, source: &str, target_inode: u64, link_inode: u64) -> ManagedLink {
    ManagedLink {
        link_path: path.into(),
        target_path: source.into(),
        receipt: json!({
            "link_path": path,
            "target": {
                "path": source,
                "identity": {"device": 7, "inode": target_inode},
                "born": [1700000000_i64, 12],
            },
            "link": {"inode": link_inode},
        })
        .to_string(),
    }
}

async fn observe(
    store: &Store,
    root: &str,
    path: &str,
    identity: &str,
    version: &str,
) -> Result<InventoryInput> {
    let expected = store.inventory_path(root, path).await?;
    let receipt = store
        .observe_file(
            root,
            &read_observation(path, expected, identity, version, Media::default()),
        )
        .await?;
    store
        .inventory_input(root, &published_id(receipt))
        .await?
        .context("active inventory observation")
}

async fn targets_for_input(
    store: &Store,
    root: &str,
    scope: &str,
    input_id: &str,
) -> Result<Vec<ArchiveScopeTarget>> {
    let mut targets = Vec::<ArchiveScopeTarget>::new();
    loop {
        let after = targets
            .last()
            .map(|row| (row.input.file.id.as_str(), row.slot.as_str()));
        let page = store
            .archive_scope_target_page(root, scope, after, 1)
            .await?;
        if page.is_empty() {
            break;
        }
        targets.extend(page);
    }
    targets.retain(|row| row.input.file.id == input_id);
    Ok(targets)
}

async fn retire(store: &Store, input: &InventoryInput) -> Result<()> {
    store
        .observe_file(
            ROOT,
            &InventoryObservation {
                path: input.path.clone(),
                expected: Some(input.file.clone()),
                change: ObservationChange::Missing,
            },
        )
        .await?;
    Ok(())
}

pub(super) async fn contract(url: &str, store: &Store, fixture: &mut Fixture) -> Result<()> {
    let input = observe(store, ROOT, SOURCE, SOURCE_IDENTITY, "source-v1").await?;
    let copy = observe(store, ROOT, COPY, "copy-inode", "copy-v1").await?;
    let deep = format!(
        "Inbox/{}/two.wav",
        "nested/".repeat(500).trim_end_matches('/')
    );
    let other = observe(store, ROOT, &deep, OTHER_IDENTITY, "other-v1").await?;
    observe(store, ROOT, "Inbox-sibling/one.wav", "sibling", "v1").await?;
    observe(store, "foreign", SOURCE, "foreign", "v1").await?;
    assert_eq!(
        store
            .archive_scope_changes(ROOT, "rule-a", "Inbox", None, 1)
            .await?,
        std::slice::from_ref(&other),
    );
    assert_eq!(
        store
            .archive_scope_changes(ROOT, "rule-a", "Inbox", Some(&other.path), 10)
            .await?,
        std::slice::from_ref(&input),
    );

    let mut target = ArchiveScopeTarget {
        input: input.clone(),
        slot: "physical".into(),
        target_path: COPY.into(),
        target_file: Some(copy.file.clone()),
        proof: json!({"companions": {"one.lrc": "digest"}}).to_string(),
    };
    let alias = ArchiveScopeTarget {
        slot: "alias".into(),
        target_path: "Other/one.wav".into(),
        target_file: None,
        ..target.clone()
    };
    let link = managed_alias(&alias.target_path, SOURCE, 42, 100);
    assert!(store.save_managed_link(ROOT, &link, None).await?);
    assert!(
        store
            .save_archive_scope_target(ROOT, "rule-a", &target)
            .await?
    );
    assert!(
        store
            .save_archive_scope_target(ROOT, "rule-a", &target)
            .await?
    );
    assert!(
        store
            .save_archive_scope_target(ROOT, "rule-a", &alias)
            .await?
    );
    assert!(
        store
            .save_archive_scope_target(ROOT, "rule-b", &target)
            .await?
    );
    assert!(
        !store
            .save_archive_scope_target("foreign", "rule-a", &target)
            .await?
    );

    let reopened = Store::connect(url).await?;
    assert_eq!(
        reopened
            .archive_scope_changes(ROOT, "rule-a", "Inbox", None, 10)
            .await?,
        std::slice::from_ref(&other),
    );
    assert_eq!(
        reopened
            .archive_scope_changes(ROOT, "unmapped-rule", "Inbox", None, 10)
            .await?,
        [other.clone(), input.clone()],
    );
    assert!(
        reopened
            .archive_scope_changes(ROOT, "rule-a", "Library", None, 10)
            .await?
            .is_empty()
    );
    assert_eq!(
        reopened
            .archive_scope_target_page(ROOT, "rule-a", None, 1)
            .await?,
        std::slice::from_ref(&alias),
    );
    assert_eq!(
        reopened
            .archive_scope_target_page(ROOT, "rule-a", Some((&input.file.id, &alias.slot)), 1)
            .await?,
        [target.clone()],
    );
    assert_eq!(
        targets_for_input(&reopened, ROOT, "rule-b", &input.file.id).await?,
        [target.clone()],
    );
    assert!(
        reopened
            .archive_scope_target_page("foreign", "rule-a", None, 5)
            .await?
            .is_empty()
    );

    store
        .observe_file(
            ROOT,
            &InventoryObservation {
                path: copy.path.clone(),
                expected: Some(copy.file.clone()),
                change: ObservationChange::Unreadable {
                    identity: Some(copy.file.identity.clone()),
                },
            },
        )
        .await?;
    let unreadable = store
        .inventory_input(ROOT, &copy.file.id)
        .await?
        .context("unreadable but active target")?;
    assert_eq!(unreadable.file.version, copy.file.version);
    assert_ne!(unreadable.file.revision, copy.file.revision);
    assert_eq!(
        store
            .archive_scope_changes(ROOT, "rule-a", "Missing", None, 1)
            .await?,
        [unreadable],
    );

    // Same-object edits leave the original observations available for comparison.
    let edited_input = observe(store, ROOT, SOURCE, SOURCE_IDENTITY, "source-v2").await?;
    let edited_copy = observe(store, ROOT, COPY, "copy-inode", "copy-v2").await?;
    assert_eq!(edited_input.file.id, input.file.id);
    assert_eq!(edited_copy.file.id, copy.file.id);
    assert_eq!(
        targets_for_input(store, ROOT, "rule-a", &input.file.id).await?,
        [alias.clone(), target.clone()],
    );
    assert_eq!(
        store
            .archive_scope_changes(ROOT, "rule-a", "Inbox/唱片", None, 1)
            .await?,
        std::slice::from_ref(&edited_input),
    );
    assert_eq!(
        store
            .archive_scope_changes(ROOT, "rule-a", "Inbox/唱片", Some(SOURCE), 1)
            .await?,
        std::slice::from_ref(&edited_copy),
    );
    assert!(
        store
            .archive_scope_changes(ROOT, "rule-a", "Inbox/唱片", Some(COPY), 1)
            .await?
            .is_empty()
    );
    assert_eq!(
        store
            .archive_scope_changes(ROOT, "rule-a", "Missing", None, 10)
            .await?,
        std::slice::from_ref(&edited_copy),
    );
    assert!(
        store
            .archive_scope_changes(ROOT, "unmapped-rule", "Missing", None, 10)
            .await?
            .is_empty()
    );
    assert!(
        !store
            .save_archive_scope_target(ROOT, "rule-a", &target)
            .await?
    );
    target.input = edited_input.clone();
    assert!(
        !store
            .save_archive_scope_target(ROOT, "rule-a", &target)
            .await?
    );
    target.target_file = Some(edited_copy.file.clone());
    target.proof = "new verified companion evidence".into();
    assert!(
        store
            .save_archive_scope_target(ROOT, "rule-a", &target)
            .await?
    );
    assert_eq!(
        targets_for_input(store, ROOT, "rule-a", &input.file.id).await?,
        [alias.clone(), target.clone()],
    );

    // A verified move in another scope invalidates mappings at the old path.
    let moved_path = "Reorganized/one.wav";
    let moved_id = published_id(
        store
            .observe_file(
                ROOT,
                &InventoryObservation {
                    path: moved_path.into(),
                    expected: None,
                    change: ObservationChange::Move {
                        source: edited_copy.path.clone(),
                        prior: edited_copy.file.clone(),
                        identity: edited_copy.file.identity.clone(),
                        version: "copy-v3".into(),
                        media: Media::default(),
                    },
                },
            )
            .await?,
    );
    assert_eq!(moved_id, edited_copy.file.id);
    let moved = store
        .inventory_input(ROOT, &moved_id)
        .await?
        .context("moved inventory")?;
    assert_eq!(
        targets_for_input(store, ROOT, "rule-a", &input.file.id).await?,
        std::slice::from_ref(&alias),
    );
    let in_place = ArchiveScopeTarget {
        input: moved.clone(),
        target_path: moved.path.clone(),
        target_file: Some(moved.file.clone()),
        ..target.clone()
    };
    assert!(
        store
            .save_archive_scope_target(ROOT, "rule-move", &in_place)
            .await?
    );
    assert!(
        store
            .archive_scope_changes(ROOT, "rule-a", "Missing", None, 10)
            .await?
            .is_empty()
    );
    let moved_edit = observe(store, ROOT, moved_path, "copy-inode", "copy-v4").await?;
    assert_eq!(
        store
            .archive_scope_changes(ROOT, "rule-move", "Missing", None, 10)
            .await?,
        std::slice::from_ref(&moved_edit),
    );
    let moved = moved_edit;
    let in_place = ArchiveScopeTarget {
        input: moved.clone(),
        target_file: Some(moved.file.clone()),
        ..in_place
    };
    assert!(
        store
            .save_archive_scope_target(ROOT, "rule-move", &in_place)
            .await?
    );

    // Reuse of the old source path produces a different ID and cannot reuse proof.
    let replacement = observe(store, ROOT, SOURCE, "replacement", "new").await?;
    assert_ne!(replacement.file.id, input.file.id);
    assert!(
        targets_for_input(store, ROOT, "rule-a", &input.file.id)
            .await?
            .is_empty()
    );
    assert!(
        targets_for_input(store, ROOT, "rule-a", &replacement.file.id)
            .await?
            .is_empty()
    );
    assert_eq!(
        store
            .archive_scope_changes(ROOT, "rule-a", "Inbox/唱片", None, 10)
            .await?,
        std::slice::from_ref(&replacement),
    );
    let replacement_copy = observe(store, ROOT, COPY, "unrelated-copy", "new").await?;
    assert_ne!(replacement_copy.file.id, copy.file.id);
    assert!(
        store
            .archive_scope_changes(ROOT, "rule-a", "Inbox/唱片", Some(SOURCE), 10)
            .await?
            .is_empty()
    );

    let old = ArchiveScopeTarget {
        input: other.clone(),
        target_path: "Other/two.wav".into(),
        ..alias
    };
    let expiring_link = managed_alias(&old.target_path, &other.path, 43, 101);
    assert!(store.save_managed_link(ROOT, &expiring_link, None).await?);
    assert!(
        store
            .save_archive_scope_target(ROOT, "rule-expired", &old)
            .await?
    );
    fixture
        .execute(
            "UPDATE archive_scope_targets SET verified_at = 1 WHERE scope_key = 'rule-expired'",
        )
        .await?;
    let mut cursor = None;
    let mut examined = 0;
    loop {
        let after = cursor
            .as_ref()
            .map(|(scope, id, slot): &(String, String, String)| {
                (scope.as_str(), id.as_str(), slot.as_str())
            });
        cursor = store.prune_archive_scope_targets(ROOT, 2, after, 1).await?;
        if cursor.is_none() {
            break;
        }
        examined += 1;
        assert!(examined <= 5);
    }
    assert_eq!(examined, 5);
    let remaining: i64 = with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let count = sqlx::query_scalar(
            "SELECT COUNT(*) FROM archive_scope_targets WHERE root_key = 'archive-scope-root'",
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        count
    });
    assert_eq!(remaining, 1);

    // Source retirement and physical reclamation affect only the relation.
    // The independent copy still exists in inventory.
    let moved_link = ArchiveScopeTarget {
        input: replacement.clone(),
        target_path: moved.path.clone(),
        target_file: Some(moved.file.clone()),
        ..target
    };
    assert!(
        store
            .save_archive_scope_target(ROOT, "foreign-target", &moved_link)
            .await?
    );
    let independently_edited_copy =
        observe(store, ROOT, moved_path, "copy-inode", "copy-v5").await?;
    assert_eq!(
        store
            .archive_scope_changes(ROOT, "foreign-target", "Missing", None, 10)
            .await?,
        std::slice::from_ref(&independently_edited_copy),
    );
    retire(store, &replacement).await?;
    assert!(
        store
            .archive_scope_target_page(ROOT, "foreign-target", None, 10)
            .await?
            .is_empty()
    );
    assert!(
        store
            .archive_scope_changes(ROOT, "foreign-target", "Missing", None, 10)
            .await?
            .is_empty()
    );
    fixture.execute("DELETE FROM inventory_files WHERE root_key = 'archive-scope-root' AND availability IN ('removed', 'replaced')").await?;
    assert_eq!(
        store.inventory_input(ROOT, &moved_id).await?,
        Some(independently_edited_copy.clone())
    );
    assert_eq!(
        store
            .archive_scope_target_page(ROOT, "rule-move", None, 10)
            .await?,
        [in_place],
    );
    assert!(
        store
            .save_archive_scope_target(
                ROOT,
                "target-cascade",
                &ArchiveScopeTarget {
                    input: other.clone(),
                    target_file: Some(independently_edited_copy.file.clone()),
                    ..moved_link
                }
            )
            .await?
    );
    retire(store, &independently_edited_copy).await?;
    fixture.execute("DELETE FROM inventory_files WHERE root_key = 'archive-scope-root' AND availability = 'removed'").await?;
    let remaining: i64 = with_fixture!(fixture, conn, {
        let mut tx = conn.begin().await?;
        let count = sqlx::query_scalar(
            "SELECT COUNT(*) FROM archive_scope_targets WHERE root_key = 'archive-scope-root'",
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        count
    });
    assert_eq!(remaining, 0);
    managed_link_changes(store).await?;
    outgoing_changes(store).await?;
    partial_copy_loss(store, fixture).await?;
    partial_link_loss(store).await
}

async fn partial_copy_loss(store: &Store, fixture: &mut Fixture) -> Result<()> {
    const ROOT: &str = "archive-scope-partial-copy";
    const SCOPE: &str = "copy";
    let input = observe(store, ROOT, SOURCE, SOURCE_IDENTITY, "v1").await?;
    let first = observe(store, ROOT, COPY, "first-copy", "v1").await?;
    let second = observe(store, ROOT, "Library/secondary.wav", "second-copy", "v1").await?;
    let primary = ArchiveScopeTarget {
        input: input.clone(),
        slot: "copy-primary".into(),
        target_path: first.path.clone(),
        target_file: Some(first.file.clone()),
        proof: "{}".into(),
    };
    let secondary = ArchiveScopeTarget {
        slot: "copy-secondary".into(),
        target_path: second.path.clone(),
        target_file: Some(second.file.clone()),
        ..primary.clone()
    };
    assert!(
        store
            .save_archive_scope_target(ROOT, SCOPE, &primary)
            .await?
    );
    assert!(
        store
            .save_archive_scope_target(ROOT, SCOPE, &secondary)
            .await?
    );
    assert!(
        store
            .save_archive_scope_target(ROOT, "primary-only", &primary)
            .await?
    );
    let assert_changed = async || -> Result<()> {
        assert_eq!(
            store
                .archive_scope_changes(ROOT, SCOPE, "Inbox", None, 1)
                .await?,
            std::slice::from_ref(&input),
        );
        assert!(
            store
                .archive_scope_changes(ROOT, "primary-only", "Inbox", None, 1)
                .await?
                .is_empty()
        );
        Ok(())
    };
    assert!(
        store
            .archive_scope_changes(ROOT, SCOPE, "Inbox", None, 1)
            .await?
            .is_empty()
    );
    let foreign = observe(store, ROOT, &second.path, "unrelated-file", "v1").await?;
    assert_ne!(foreign.file.id, second.file.id);
    assert_changed().await?;
    fixture
        .execute(
            "DELETE FROM inventory_files WHERE root_key = 'archive-scope-partial-copy'
                      AND availability = 'replaced'",
        )
        .await?;
    assert_changed().await?;
    let live = targets_for_input(store, ROOT, SCOPE, &input.file.id).await?;
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].target_file.as_ref(), Some(&first.file));
    assert!(
        !store
            .save_archive_scope_target(ROOT, SCOPE, &secondary)
            .await?
    );
    assert_eq!(
        store.inventory_input(ROOT, &foreign.file.id).await?,
        Some(foreign)
    );
    Ok(())
}

async fn partial_link_loss(store: &Store) -> Result<()> {
    const ROOT: &str = "archive-scope-partial-link";
    const SCOPE: &str = "link";
    let input = observe(store, ROOT, SOURCE, SOURCE_IDENTITY, "v1").await?;
    let primary = managed_alias("Library/one.wav", SOURCE, 42, 1);
    let second = managed_alias("Library/secondary.wav", SOURCE, 42, 2);
    let lyric = managed_alias("Library/one.zh.lrc", "Inbox/唱片/one.zh.lrc", 43, 3);
    let output = ArchiveScopeTarget {
        input: input.clone(),
        slot: "link-primary".into(),
        target_path: primary.link_path.clone(),
        target_file: None,
        proof: "{}".into(),
    };
    let secondary = ArchiveScopeTarget {
        slot: "link-secondary".into(),
        target_path: second.link_path.clone(),
        ..output.clone()
    };
    assert!(store.save_managed_link(ROOT, &primary, None).await?);
    assert!(store.save_managed_link(ROOT, &second, None).await?);
    assert!(store.save_managed_link(ROOT, &lyric, None).await?);
    assert!(
        store
            .save_archive_scope_target(ROOT, SCOPE, &output)
            .await?
    );
    assert!(
        store
            .save_archive_scope_target(ROOT, SCOPE, &secondary)
            .await?
    );
    assert!(
        store
            .save_archive_scope_companion(ROOT, SCOPE, &input, &lyric)
            .await?
    );
    assert!(
        store
            .archive_scope_changes(ROOT, SCOPE, "Inbox", None, 1)
            .await?
            .is_empty()
    );
    let assert_changed = async || -> Result<()> {
        assert_eq!(
            store
                .archive_scope_changes(ROOT, SCOPE, "Inbox", None, 1)
                .await?,
            std::slice::from_ref(&input),
        );
        assert_eq!(
            store.managed_link(ROOT, &primary.link_path).await?.as_ref(),
            Some(&primary)
        );
        Ok(())
    };

    let replaced = managed_alias(&second.link_path, "Inbox/user.wav", 99, 4);
    assert!(
        store
            .save_managed_link(ROOT, &replaced, Some(&second))
            .await?
    );
    assert_changed().await?;
    let mut cursor = None;
    loop {
        let after = cursor
            .as_ref()
            .map(|(scope, id, slot): &(String, String, String)| {
                (scope.as_str(), id.as_str(), slot.as_str())
            });
        cursor = store.prune_archive_scope_targets(ROOT, 0, after, 1).await?;
        if cursor.is_none() {
            break;
        }
    }
    assert_changed().await?;
    assert_eq!(
        store.managed_link(ROOT, &replaced.link_path).await?,
        Some(replaced)
    );

    // Republish the surviving audio and lyric, then lose only the lyric.
    assert!(
        store
            .save_archive_scope_target(ROOT, SCOPE, &output)
            .await?
    );
    assert!(
        store
            .save_archive_scope_companion(ROOT, SCOPE, &input, &lyric)
            .await?
    );
    assert!(
        store
            .archive_scope_changes(ROOT, SCOPE, "Inbox", None, 1)
            .await?
            .is_empty()
    );
    assert!(store.forget_managed_link(ROOT, &lyric).await?);
    assert_changed().await?;
    store.prune_archive_scope_targets(ROOT, 0, None, 10).await?;
    assert_changed().await?;
    assert!(
        !store
            .save_archive_scope_companion(ROOT, SCOPE, &input, &lyric)
            .await?
    );
    assert!(store.forget_managed_link(ROOT, &primary).await?);
    store.prune_archive_scope_targets(ROOT, 0, None, 10).await?;
    assert!(
        store
            .archive_scope_target_page(ROOT, SCOPE, None, 10)
            .await?
            .is_empty()
    );
    assert_eq!(
        store
            .archive_scope_changes(ROOT, SCOPE, "Inbox", None, 1)
            .await?,
        [input]
    );
    Ok(())
}

async fn managed_link_changes(store: &Store) -> Result<()> {
    const ROOT: &str = "archive-scope-links";
    const SCOPE: &str = "managed-alias";
    let source = observe(store, ROOT, SOURCE, SOURCE_IDENTITY, "v1").await?;
    let alias = ArchiveScopeTarget {
        input: source.clone(),
        slot: "link-0".into(),
        target_path: "Library/Alias.wav".into(),
        target_file: None,
        proof: json!({"companions": "proof"}).to_string(),
    };
    let valid = managed_alias(&alias.target_path, SOURCE, 42, 1);
    assert!(store.save_managed_link("foreign", &valid, None).await?);
    assert!(!store.save_archive_scope_target(ROOT, SCOPE, &alias).await?);
    let stale_identity = managed_alias(&alias.target_path, SOURCE, 43, 1);
    assert!(store.save_managed_link(ROOT, &stale_identity, None).await?);
    assert!(!store.save_archive_scope_target(ROOT, SCOPE, &alias).await?);
    assert!(
        store
            .save_managed_link(ROOT, &valid, Some(&stale_identity))
            .await?
    );
    assert!(store.save_archive_scope_target(ROOT, SCOPE, &alias).await?);
    assert!(
        store
            .archive_scope_changes(ROOT, SCOPE, "Inbox", None, 1)
            .await?
            .is_empty()
    );
    let assert_invalid = async || -> Result<()> {
        assert!(
            store
                .archive_scope_target_page(ROOT, SCOPE, None, 10)
                .await?
                .is_empty()
        );
        assert_eq!(
            store
                .archive_scope_changes(ROOT, SCOPE, "Inbox", None, 1)
                .await?,
            std::slice::from_ref(&source),
        );
        Ok(())
    };

    // Replacing a receipt invalidates the scope's captured proof even when
    // the registry still reports the same target path and physical identity.
    let replacement = managed_alias(&alias.target_path, SOURCE, 42, 2);
    assert!(
        store
            .save_managed_link(ROOT, &replacement, Some(&valid))
            .await?
    );
    assert_invalid().await?;
    assert!(store.save_archive_scope_target(ROOT, SCOPE, &alias).await?);

    let retargeted = managed_alias(&alias.target_path, "Inbox/Other.wav", 42, 3);
    assert!(
        store
            .save_managed_link(ROOT, &retargeted, Some(&replacement))
            .await?
    );
    assert_invalid().await?;

    assert!(
        store
            .save_managed_link(ROOT, &replacement, Some(&retargeted))
            .await?
    );
    assert!(store.save_archive_scope_target(ROOT, SCOPE, &alias).await?);
    assert!(store.forget_managed_link(ROOT, &replacement).await?);
    assert_invalid().await?;
    assert!(
        store
            .prune_archive_scope_targets(ROOT, 0, None, 10)
            .await?
            .is_some()
    );
    assert!(
        store
            .prune_archive_scope_targets(ROOT, 0, None, 10)
            .await?
            .is_none()
    );
    Ok(())
}

async fn outgoing_changes(store: &Store) -> Result<()> {
    const ROOT: &str = "archive-scope-chain";
    const SCOPE: &str = "copy";
    let a = observe(store, ROOT, "In/A.wav", "a", "v1").await?;
    let b = observe(store, ROOT, "Out/B.wav", "b", "v1").await?;
    let c = observe(store, ROOT, "Out/C.wav", "c", "v1").await?;
    let incoming = ArchiveScopeTarget {
        input: a,
        slot: "copy-0".into(),
        target_path: b.path.clone(),
        target_file: Some(b.file.clone()),
        proof: "{}".into(),
    };
    let outgoing = ArchiveScopeTarget {
        input: b.clone(),
        target_path: c.path.clone(),
        target_file: Some(c.file.clone()),
        ..incoming.clone()
    };
    assert!(
        store
            .save_archive_scope_target(ROOT, SCOPE, &incoming)
            .await?
    );
    assert!(
        store
            .save_archive_scope_target(ROOT, SCOPE, &outgoing)
            .await?
    );

    let edited_b = observe(store, ROOT, &b.path, "b", "v2").await?;
    let verified_outgoing = ArchiveScopeTarget {
        input: edited_b.clone(),
        ..outgoing
    };
    // An outgoing version from a different scope cannot settle B.
    assert!(
        store
            .save_archive_scope_target(ROOT, "other-copy", &verified_outgoing)
            .await?
    );
    assert_eq!(
        store
            .archive_scope_changes(ROOT, SCOPE, "In", None, 10)
            .await?,
        std::slice::from_ref(&edited_b),
    );
    assert!(
        store
            .save_archive_scope_target(ROOT, SCOPE, &verified_outgoing)
            .await?
    );
    assert!(
        store
            .archive_scope_changes(ROOT, SCOPE, "In", None, 10)
            .await?
            .is_empty()
    );
    assert_eq!(
        targets_for_input(store, ROOT, SCOPE, &incoming.input.file.id).await?,
        [incoming],
    );

    let edited_c = observe(store, ROOT, &c.path, "c", "v2").await?;
    assert_eq!(
        store
            .archive_scope_changes(ROOT, SCOPE, "In", None, 10)
            .await?,
        [edited_c],
    );

    // C's replacement cannot carry the verified outgoing record for B.
    let replacement_c = observe(store, ROOT, &c.path, "replacement", "v1").await?;
    assert_ne!(replacement_c.file.id, c.file.id);
    assert_eq!(
        store
            .archive_scope_changes(ROOT, SCOPE, "In", None, 10)
            .await?,
        [edited_b],
    );
    Ok(())
}
