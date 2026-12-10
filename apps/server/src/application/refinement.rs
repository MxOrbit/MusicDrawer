use std::{collections::HashSet, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use super::{Application, Operation, queued, root_key};
use crate::{
    domain::{
        jobs::{ItemStatus, Job, JobItem, JobKind, TagSelection},
        refinement::{
            Catalog, CatalogAccessError, RefinementEdit, RefinementFile, RefinementFolder,
            ReleaseDetail, ReleaseSummary, RevisionChanged, SearchKind, TagPatch,
        },
        tagging::Artwork,
    },
    infrastructure::{
        audio::{self, tagging},
        discovery,
    },
};

#[derive(Debug)]
pub(crate) enum RefinementError {
    Invalid,
    FileUnavailable,
    Changed,
    CatalogUnavailable,
    CatalogFailed,
    CatalogAccess(CatalogAccessError),
    ReleaseNotFound,
    CoverNotFound,
}

impl std::fmt::Display for RefinementError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid tag edit or release query",
            Self::FileUnavailable => "music file or folder unavailable",
            Self::Changed => "file changed since inspection",
            Self::CatalogUnavailable => "catalog is not configured",
            Self::CatalogFailed => "catalog request failed",
            Self::CatalogAccess(error) => error.code(),
            Self::ReleaseNotFound => "release not found",
            Self::CoverNotFound => "no supported embedded cover",
        })
    }
}
impl std::error::Error for RefinementError {}

#[derive(Serialize, Deserialize)]
struct SavedEdit {
    revision: String,
    patch: TagPatch,
}

fn valid_path(path: &str) -> bool {
    path.split('/')
        .all(|part| !matches!(part, "" | "." | "..") && !part.contains(['\\', '\0']))
}

fn valid_file(path: &str) -> bool {
    valid_path(path) && audio::is_music(Path::new(path))
}

fn valid_revision(revision: &str) -> bool {
    blake3::Hash::from_hex(revision).is_ok()
}

fn catalog_failure(err: anyhow::Error) -> RefinementError {
    tracing::warn!(%err, "could not read release catalog");
    err.downcast_ref::<CatalogAccessError>().copied().map_or(
        RefinementError::CatalogFailed,
        RefinementError::CatalogAccess,
    )
}

impl Application {
    /// Hold the permit on the blocking thread even if the browser closes the editor.
    async fn read_refinement<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Path) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self.refinement_reads.clone().acquire_owned().await?;
        let root = self.root.clone();
        spawn_blocking(move || {
            let _permit = permit;
            read(&root)
        })
        .await?
        .map_err(|error| {
            if error.is::<RevisionChanged>() {
                RefinementError::Changed.into()
            } else {
                tracing::debug!(%error, "could not inspect local music for editing");
                RefinementError::FileUnavailable.into()
            }
        })
    }

    pub(crate) async fn refinement_folder(&self, path: &str) -> Result<RefinementFolder> {
        ensure!(
            path.is_empty() || valid_path(path),
            RefinementError::Invalid
        );
        let path = path.to_owned();
        self.read_refinement(move |root| discovery::music_folder(root, &path))
            .await
    }

    pub(crate) async fn refinement_file(&self, path: &str) -> Result<RefinementFile> {
        ensure!(valid_file(path), RefinementError::Invalid);
        let path = path.to_owned();
        self.read_refinement(move |root| tagging::inspect_edit(root, &path))
            .await
    }

    pub(crate) async fn refinement_cover(&self, path: &str, revision: &str) -> Result<Artwork> {
        ensure!(
            valid_file(path) && valid_revision(revision),
            RefinementError::Invalid
        );
        let (path, revision) = (path.to_owned(), revision.to_owned());
        self.read_refinement(move |root| tagging::read_cover(root, &path, &revision))
            .await?
            .ok_or_else(|| RefinementError::CoverNotFound.into())
    }

    pub(crate) fn catalogs(&self) -> Vec<Catalog> {
        self.providers.catalogs()
    }

    pub(crate) async fn search_releases(
        &self,
        source: Catalog,
        kind: SearchKind,
        query: &str,
    ) -> Result<Vec<ReleaseSummary>> {
        let query = query.trim();
        ensure!(
            !query.is_empty()
                && query.chars().count() <= 512
                && !query.chars().any(char::is_control),
            RefinementError::Invalid
        );
        ensure!(
            self.catalogs().contains(&source),
            RefinementError::CatalogUnavailable
        );
        Ok(self
            .providers
            .search_releases(source, kind, query)
            .await
            .map_err(catalog_failure)?)
    }

    pub(crate) async fn release_detail(&self, source: Catalog, id: &str) -> Result<ReleaseDetail> {
        ensure!(
            self.catalogs().contains(&source),
            RefinementError::CatalogUnavailable
        );
        let valid = match source {
            Catalog::Musicbrainz => Uuid::parse_str(id).is_ok_and(|uuid| !uuid.is_nil()),
            Catalog::Discogs
            | Catalog::Netease
            | Catalog::Kugou
            | Catalog::Kuwo
            | Catalog::Migu => {
                id.len() <= 20
                    && id.bytes().all(|b| b.is_ascii_digit())
                    && id.parse::<u64>().is_ok_and(|number| number > 0)
                    && (source != Catalog::Migu || (!id.starts_with('0') && id != "1"))
            }
            Catalog::Qqmusic => id.len() == 14 && id.bytes().all(|b| b.is_ascii_alphanumeric()),
        };
        ensure!(valid, RefinementError::Invalid);
        self.providers
            .release_detail(source, id)
            .await
            .map_err(catalog_failure)?
            .ok_or_else(|| RefinementError::ReleaseNotFound.into())
    }

    pub(crate) async fn submit_refinement(&self, files: Vec<RefinementEdit>) -> Result<Job> {
        ensure!(!files.is_empty(), RefinementError::Invalid);
        let mut paths = Vec::with_capacity(files.len());
        let mut inputs = Vec::with_capacity(files.len());
        let mut seen = HashSet::new();
        for edit in files {
            let patch = TagPatch {
                set: edit.set,
                clear: edit.clear,
            };
            ensure!(
                valid_file(&edit.path)
                    && seen.insert(edit.path.clone())
                    && valid_revision(&edit.revision)
                    && patch.valid(),
                RefinementError::Invalid
            );
            paths.push(edit.path.clone());
            let saved = SavedEdit {
                revision: edit.revision,
                patch,
            };
            inputs.push((edit.path, serde_json::to_string(&saved)?));
        }
        let mut job = queued(JobKind::Refine, String::new())?;
        job.selection = Some(TagSelection::Paths { paths });
        self.store
            .create_refinement(&job, &root_key(&self.root)?, &inputs)
            .await?;
        self.wake.notify_one();
        Ok(job)
    }

    pub(super) async fn refine(&self, job: &Job, path: String) -> Result<()> {
        let payload = self
            .store
            .refinement_input(&job.id, &path)
            .await?
            .context("missing tag edit for queued file")?;
        let edit: SavedEdit = serde_json::from_str(&payload)?;
        let source = path.clone();
        let root = self.root.clone();
        let plan = self
            .telemetry
            .track(&job.id, &path)
            .stage(
                super::telemetry::Stage::Read,
                spawn_blocking(move || {
                    tagging::plan_edit(&root, &source, &edit.revision, &edit.patch)
                }),
            )
            .await?;
        match plan {
            Ok(tagging::Plan::Write(intent)) => {
                self.store
                    .save_intent(&job.id, &path, &serde_json::to_string(&intent)?)
                    .await?;
                self.apply(job, path, Operation::Tag(intent)).await
            }
            Ok(tagging::Plan::Done(item)) => self.store.put_item(&job.id, &item).await,
            Err(error) => {
                tracing::debug!(job=%job.id, %path, %error, "could not plan tag edit");
                let mut item = JobItem::failed(path, "tag_failed");
                item.actual_path.clear();
                if error.is::<RevisionChanged>() {
                    item.status = ItemStatus::Skipped;
                    item.reason = Some("refinement_changed".to_owned());
                }
                self.store.put_item(&job.id, &item).await
            }
        }
    }
}
