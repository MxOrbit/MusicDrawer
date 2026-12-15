use std::{os::unix::fs::MetadataExt, path::Path, time::Duration};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{Application, Deferred, FileIdentity, GroupPlan, error_message};
use crate::{
    application::album_planning::{
        FolderPlan, LinkFolderTemplate, MusicFolder, UnreadableAudio, disc_templates,
    },
    domain::{
        diagnostics::FileErrorStage,
        jobs::{Job, JobItem},
        organization::{AlbumPlacement, AlbumRule, ReleaseIdentity},
    },
    infrastructure::{
        filesystem::{
            activity::{FileGuard, GuardResult, try_guard},
            links,
        },
        storage::AlbumDirectory,
    },
};

#[cfg(test)]
mod registry_tests;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct AlbumDestination {
    pub(super) path: String,
    pub(super) anchor: String,
    #[serde(default)]
    pub(super) album_rule: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) proposed_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder: Option<AlbumFolder>,
}

#[derive(Clone, Serialize, Deserialize)]
struct AlbumFolder {
    proposed: String,
    release: ReleaseIdentity,
    plan: FolderPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    music: Option<MusicFolder>,
}

impl AlbumFolder {
    async fn resolve(
        &self,
        app: &Application,
        anchor: &str,
        reserved: &[FolderPlan],
    ) -> Result<FolderPlan> {
        if let Some(music) = &self.music {
            app.music_folder(anchor, &self.proposed, &self.release, music, reserved)
                .await
        } else {
            app.group_folder(anchor, &self.proposed, &self.release, reserved)
                .await
        }
    }
}

impl AlbumDestination {
    pub(super) fn plain(anchor: String, path: String) -> Self {
        Self {
            anchor,
            path,
            album_rule: false,
            proposed_output: None,
            folder: None,
        }
    }

    pub(super) fn matches_registration(&self, registration: &AlbumDirectory) -> bool {
        self.folder
            .as_ref()
            .is_some_and(|folder| folder.release.matches_key(&registration.release_key))
    }

    pub(super) fn folder_plan(&self) -> Option<&FolderPlan> {
        self.folder.as_ref().map(|folder| &folder.plan)
    }

    pub(super) async fn confirm_link_folder(
        &self,
        app: &Application,
        receipt: &links::Receipt,
    ) -> Result<()> {
        if let Some(folder) = &self.folder
            && let Some(music) = &folder.music
        {
            app.record_link_folder(&folder.plan, music, receipt).await?;
        }
        Ok(())
    }

    pub(super) async fn has_matching_copy(
        &self,
        app: &Application,
        root_key: &str,
        source: &str,
        expected: &FileIdentity,
    ) -> Result<bool> {
        let Some(row) = app.registered_group_album(root_key, &self.path).await? else {
            return Ok(false);
        };
        if !self.matches_registration(&row) {
            return Ok(false);
        }
        let root = app.root.clone();
        let source = source.to_owned();
        let expected = expected.clone();
        let target = self.path.clone();
        let identical = spawn_blocking(move || identical_audio(&root, &source, &expected, &target))
            .await?
            .unwrap_or(false);
        Ok(identical
            && app
                .registered_group_album(root_key, &self.path)
                .await?
                .as_ref()
                == Some(&row))
    }

    pub(super) async fn recheck(
        &mut self,
        app: &Application,
        reserved: &mut Vec<FolderPlan>,
    ) -> Result<bool> {
        let Some(folder) = self.folder.as_mut() else {
            return Ok(true);
        };
        let current = folder.resolve(app, &self.anchor, reserved).await?;
        if !folder.plan.same_target(&current) {
            return Ok(false);
        }
        reserved.push(current.clone());
        folder.plan = current;
        Ok(true)
    }

    /// A published primary cannot move again to accommodate a secondary.
    /// Keep its recorded output paths and reject an unstarted target whose
    /// folder is no longer suitable. Existing copy/link receipts are replayed
    /// separately by the adapters with their original destination.
    pub(super) async fn check_unstarted(
        &self,
        app: &Application,
        planned: &[FolderPlan],
    ) -> Result<()> {
        let Some(folder) = &self.folder else {
            return Ok(());
        };
        let reserved: Vec<_> = planned
            .iter()
            .filter(|other| !other.same_target(&folder.plan))
            .cloned()
            .collect();
        let current = folder.resolve(app, &self.anchor, &reserved).await?;
        anyhow::ensure!(
            folder.plan.same_target(&current),
            "Album folder for {:?} has changed from {:?} to {:?}",
            self.path,
            folder.plan.target,
            current.target
        );
        Ok(())
    }
}

impl Application {
    pub(super) async fn registered_group_album(
        &self,
        root_key: &str,
        path: &str,
    ) -> Result<Option<AlbumDirectory>> {
        self.album_registration_for_path(root_key, path).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn music_destination(
        &self,
        anchor: &str,
        proposed: &str,
        relative: &str,
        release: &ReleaseIdentity,
        source_album: &str,
        container: Option<&str>,
        reserved: &[FolderPlan],
        rule: &AlbumRule,
        verified_multi_disc: bool,
    ) -> Result<AlbumDestination> {
        anyhow::ensure!(
            relative
                .split('/')
                .all(|part| !matches!(part, "" | "." | "..") && !part.contains(['\\', '\0'])),
            "Invalid album member path {relative:?}"
        );
        if proposed == anchor {
            let path = if anchor.is_empty() {
                relative.to_owned()
            } else {
                format!("{anchor}/{relative}")
            };
            let mut destination = AlbumDestination::plain(anchor.to_owned(), path);
            destination.album_rule = true;
            return Ok(destination);
        }
        let music = MusicFolder {
            source: source_album.to_owned(),
            container: container.map(str::to_owned),
            disc: relative.rsplit_once('/').map(|(disc, _)| disc.to_owned()),
            templates: disc_templates(rule),
            verified_multi_disc,
            link_template: LinkFolderTemplate::from_rule(rule),
        };
        let plan = self
            .music_folder(anchor, proposed, release, &music, reserved)
            .await?;
        let parent = plan
            .member_directory
            .as_ref()
            .context("Missing music destination")?;
        let filename = relative
            .rsplit('/')
            .next()
            .context("Missing music filename")?;
        Ok(AlbumDestination {
            path: format!("{parent}/{filename}"),
            anchor: anchor.to_owned(),
            album_rule: true,
            proposed_output: None,
            folder: Some(AlbumFolder {
                proposed: proposed.to_owned(),
                release: release.clone(),
                plan,
                music: Some(music),
            }),
        })
    }

    pub(super) async fn plan_album_destination(
        &self,
        anchor: &str,
        placement: AlbumPlacement,
        reserved: &[FolderPlan],
    ) -> Result<AlbumDestination> {
        let (path, folder) = if let Some(release) = placement.release {
            let (proposed, name) = placement
                .path
                .rsplit_once('/')
                .context("missing release folder")?;
            let plan = self
                .group_folder(anchor, proposed, &release, reserved)
                .await?;
            (
                format!("{}/{name}", plan.target),
                Some(AlbumFolder {
                    proposed: proposed.to_owned(),
                    release,
                    plan,
                    music: None,
                }),
            )
        } else {
            (placement.path, None)
        };
        Ok(AlbumDestination {
            path,
            anchor: anchor.to_owned(),
            album_rule: false,
            proposed_output: None,
            folder,
        })
    }
}

fn identical_audio(
    root: &Path,
    source: &str,
    expected: &FileIdentity,
    target: &str,
) -> Result<bool> {
    let GuardResult::Ready(source) = try_guard(root, source, Some(expected))? else {
        return Ok(false);
    };
    let GuardResult::Ready(target) = try_guard(root, target, None)? else {
        return Ok(false);
    };
    let source_metadata = source.file().metadata()?;
    let target_metadata = target.file().metadata()?;
    if expected.same_file(&FileIdentity::from_file(target.file())?)
        || source_metadata.nlink() != 1
        || target_metadata.nlink() != 1
        || source_metadata.len() != target_metadata.len()
    {
        return Ok(false);
    }
    let hash = |guard: &FileGuard| -> Result<_> {
        let mut hash = blake3::Hasher::new();
        hash.update_reader(guard.file())?;
        Ok(hash.finalize())
    };
    Ok(hash(&source)? == hash(&target)? && source.recheck()? && target.recheck()?)
}

impl GroupPlan {
    pub(super) async fn recheck(&mut self, app: &Application) -> Result<bool> {
        let mut reserved = Vec::new();
        for destination in self.primary.iter_mut().chain(&mut self.others) {
            if !destination.recheck(app, &mut reserved).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

pub(super) fn group_placement_failure(
    job: &Job,
    mut item: JobItem,
    error: anyhow::Error,
    secondary: Option<FileErrorStage>,
) -> JobItem {
    let stage = match secondary {
        Some(stage) if error.is::<UnreadableAudio>() => stage,
        _ => {
            item.reason = Some("directory_unavailable".into());
            FileErrorStage::Plan
        }
    };
    let detail = error_message(&error);
    tracing::warn!(job=%job.id, path=%item.path, ?stage, %detail, "could not choose album folder");
    item.with_file_error(stage, detail)
}

pub(super) fn replan() -> Deferred {
    Deferred::new("waiting_for_task", Duration::from_millis(100))
}

pub(super) fn annotate_secondary(folder: &FolderPlan, item: &mut JobItem, source: &str) {
    folder.annotate_output(item, Some(source));
}
