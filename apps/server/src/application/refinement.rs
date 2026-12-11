use std::path::Path;

use anyhow::{Result, ensure};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use super::{Application, root_key};
use crate::{
    domain::{
        refinement::{
            Catalog, CatalogAccessError, RefinementFileView, ReleaseSummary, RevisionChanged,
            SearchKind, VersionedRelease,
        },
        tagging::Artwork,
    },
    infrastructure::audio::tagging,
};

mod commands;

#[derive(Debug)]
pub(crate) enum RefinementError {
    Invalid,
    FileUnavailable,
    Changed,
    ConfirmationUnavailable,
    ReleaseChanged,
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
            Self::FileUnavailable => "music file unavailable",
            Self::Changed => "file changed since inspection",
            Self::ConfirmationUnavailable => "edit confirmation missing or expired",
            Self::ReleaseChanged => "release changed since inspection",
            Self::CatalogUnavailable => "catalog is not configured",
            Self::CatalogFailed => "catalog request failed",
            Self::CatalogAccess(error) => error.code(),
            Self::ReleaseNotFound => "release not found",
            Self::CoverNotFound => "no supported embedded cover",
        })
    }
}
impl std::error::Error for RefinementError {}

fn valid_id(id: &str) -> bool {
    // IDs are opaque to callers. A simple bound prevents arbitrary query keys.
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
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

    pub(crate) async fn refinement_file(&self, file_id: &str) -> Result<RefinementFileView> {
        ensure!(valid_id(file_id), RefinementError::Invalid);
        let input = self
            .store
            .inventory_input(&root_key(&self.root)?, file_id)
            .await?
            .ok_or(RefinementError::FileUnavailable)?;
        let file = self
            .read_refinement(move |root| {
                tagging::inspect_inventory_edit(root, &input.path, &input.file.identity)
            })
            .await?;
        Ok(RefinementFileView {
            file_id: file_id.to_owned(),
            file,
        })
    }

    pub(crate) async fn refinement_cover(&self, file_id: &str, revision: &str) -> Result<Artwork> {
        ensure!(
            valid_id(file_id) && valid_revision(revision),
            RefinementError::Invalid
        );
        let input = self
            .store
            .inventory_input(&root_key(&self.root)?, file_id)
            .await?
            .ok_or(RefinementError::FileUnavailable)?;
        let revision = revision.to_owned();
        self.read_refinement(move |root| {
            tagging::read_inventory_cover(root, &input.path, &input.file.identity, &revision)
        })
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

    pub(crate) async fn release_detail(
        &self,
        source: Catalog,
        id: &str,
    ) -> Result<VersionedRelease> {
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
            .ok_or(RefinementError::ReleaseNotFound)?
            .versioned()
    }
}
