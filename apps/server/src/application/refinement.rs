use std::path::Path;

use anyhow::{Result, ensure};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use super::{Application, diagnostics::error_message, root_key};
use crate::{
    domain::{
        jobs::{ItemStatus, JobItem},
        lyrics::search::{LyricCandidate, LyricSearch, deduplicate},
        refinement::{
            Catalog, CatalogAccessError, RefinementFileView, ReleaseSummary, RevisionChanged,
            SearchKind, VersionedRelease,
        },
        tagging::{Artwork, TagField},
    },
    infrastructure::audio::tagging,
};

mod commands;

pub(super) fn finalize_release_refinement(item: &mut JobItem) {
    let Some(details) = &mut item.details else {
        return;
    };
    for source in &mut details.sources {
        match item.status {
            ItemStatus::Updated => {}
            ItemStatus::Unchanged => source.reason = Some("tags_already_complete".into()),
            _ => {
                // The reviewed release remains known even when the local edit fails.
                source.fields.clear();
                source.reason.clone_from(&item.reason);
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum RefinementError {
    Invalid,
    FileUnavailable,
    Changed,
    LyricsLocked,
    ConfirmationUnavailable,
    ReleaseChanged,
    CatalogUnavailable,
    CatalogFailed,
    CatalogPaused(i64),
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
            Self::LyricsLocked => "lyrics are locked",
            Self::ConfirmationUnavailable => "edit confirmation missing or expired",
            Self::ReleaseChanged => "release changed since inspection",
            Self::CatalogUnavailable => "catalog is not configured",
            Self::CatalogFailed => "catalog request failed",
            Self::CatalogPaused(_) => "catalog temporarily unavailable",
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

fn catalog_failure(
    source: impl std::fmt::Debug,
    operation: &str,
    err: anyhow::Error,
) -> RefinementError {
    let detail = error_message(&err);
    tracing::warn!(?source, %operation, error=%detail, "could not read release catalog");
    if let Some(backoff) = err.downcast_ref::<crate::infrastructure::providers::ProviderBackoff>() {
        return RefinementError::CatalogPaused(backoff.0);
    }
    err.downcast_ref::<CatalogAccessError>().copied().map_or(
        RefinementError::CatalogFailed,
        RefinementError::CatalogAccess,
    )
}

impl Application {
    /// Hold the permit on the blocking thread even if the browser closes the editor.
    async fn read_refinement<T: Send + 'static>(
        &self,
        path: String,
        operation: &'static str,
        read: impl FnOnce(&Path, &str) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = self.refinement_reads.clone().acquire_owned().await?;
        let root = self.root.clone();
        let source = path.clone();
        spawn_blocking(move || {
            let _permit = permit;
            read(&root, &source)
        })
        .await?
        .map_err(|error| {
            if error.is::<RevisionChanged>() {
                RefinementError::Changed.into()
            } else if error.is::<tagging::InvalidLyricEdit>() {
                RefinementError::Invalid.into()
            } else {
                let detail = error_message(&error);
                tracing::warn!(%path, %operation, error=%detail, "could not read local music for editing");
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
            .read_refinement(input.path, "inspect tags", move |root, path| {
                tagging::inspect_inventory_edit(root, path, &input.file.identity)
            })
            .await?;
        Ok(RefinementFileView {
            file_id: file_id.to_owned(),
            locked_fields: self
                .store
                .locked_fields(self.inventory_root_key()?, file_id)
                .await?,
            file,
        })
    }

    pub(crate) async fn update_tag_locks(
        &self,
        file_id: &str,
        revision: &str,
        expected: &[TagField],
        fields: &[TagField],
    ) -> Result<Vec<TagField>> {
        fn canonical(fields: &[TagField]) -> Result<Vec<TagField>> {
            let sorted: Vec<_> = crate::domain::refinement::EditField::ALL
                .into_iter()
                .map(TagField::from)
                .chain([TagField::Artwork])
                .filter(|field| fields.contains(field))
                .collect();
            ensure!(sorted.len() == fields.len(), RefinementError::Invalid);
            Ok(sorted)
        }
        ensure!(
            valid_id(file_id) && valid_revision(revision),
            RefinementError::Invalid
        );
        let expected = canonical(expected)?;
        let fields = canonical(fields)?;
        let root = self.inventory_root_key()?;
        let input = self
            .store
            .inventory_input(root, file_id)
            .await?
            .ok_or(RefinementError::FileUnavailable)?;
        let _lease = self
            .queue
            .reserve(&Uuid::new_v4().to_string(), &input.path, &[&input.path])
            .map_err(|_| RefinementError::Changed)?;
        let identity = input.file.identity.clone();
        let file = self
            .read_refinement(
                input.path.clone(),
                "verify file for tag locks",
                move |root, path| tagging::inspect_inventory_edit(root, path, &identity),
            )
            .await?;
        ensure!(file.revision == revision, RefinementError::Changed);
        ensure!(
            self.store
                .update_tag_locks(root, &input, &expected, &fields)
                .await?,
            RefinementError::Changed
        );
        Ok(fields)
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
        self.read_refinement(input.path, "read embedded cover", move |root, path| {
            tagging::read_inventory_cover(root, path, &input.file.identity, &revision)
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
            .lookup_scope(true, self.providers.search_releases(source, kind, query))
            .await
            .0
            .map_err(|error| catalog_failure(source, "search releases", error))?)
    }

    fn validate_release(&self, source: Catalog, id: &str) -> Result<()> {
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
        Ok(())
    }

    pub(crate) async fn release_cover(&self, source: Catalog, id: &str) -> Result<Artwork> {
        self.validate_release(source, id)?;
        let fetch = async {
            if source == Catalog::Musicbrainz {
                self.providers.artwork(Uuid::parse_str(id)?).await
            } else {
                self.providers.catalog_artwork(source, id).await
            }
        };
        self.providers
            .lookup_scope(true, fetch)
            .await
            .0
            .map_err(|error| catalog_failure(source, "read release cover", error))?
            .ok_or_else(|| RefinementError::CoverNotFound.into())
    }

    pub(crate) async fn search_lyrics(&self, query: &LyricSearch) -> Result<Vec<LyricCandidate>> {
        ensure!(query.valid(), RefinementError::Invalid);
        let mut candidates = self
            .providers
            .lookup_scope(true, self.providers.search_lyrics(query))
            .await
            .0
            .map_err(|error| catalog_failure("lrclib", "search lyrics", error))?;
        deduplicate(&mut candidates);
        Ok(candidates)
    }

    pub(crate) async fn release_lyrics(
        &self,
        source: Catalog,
        id: &str,
        revision: &str,
        index: usize,
        file_id: &str,
    ) -> Result<Option<String>> {
        ensure!(
            valid_revision(revision) && valid_id(file_id),
            RefinementError::Invalid
        );
        let release = self.release_detail(source, id, true).await?;
        ensure!(
            release.revision == revision,
            RefinementError::ReleaseChanged
        );
        let track = release.tracks.get(index).ok_or(RefinementError::Invalid)?;
        let song_id = release.track_ids[index].as_deref();
        let lookup = async {
            if let Some(text) = self
                .providers
                .catalog_lyrics(source, id, track, song_id)
                .await?
            {
                return Ok(Some(text));
            }
            let local = self.refinement_file(file_id).await?;
            self.providers
                .lyrics(&track.into(), local.file.duration_ms)
                .await
        };
        let result = self
            .providers
            .lookup_scope(true, lookup)
            .await
            .0
            .map_err(|error| {
                if error.is::<RefinementError>() {
                    error
                } else {
                    catalog_failure(source, "read release lyrics", error).into()
                }
            })?;
        Ok(result.filter(|text| {
            text.len() <= 256 * 1024 && crate::domain::tagging::lyrics_have_body(text)
        }))
    }

    pub(crate) async fn release_detail(
        &self,
        source: Catalog,
        id: &str,
        prefer_cache: bool,
    ) -> Result<VersionedRelease> {
        self.validate_release(source, id)?;
        let (detail, track_ids) = self
            .providers
            .lookup_scope(
                prefer_cache,
                self.providers.release_detail_with_ids(source, id),
            )
            .await
            .0
            .map_err(|error| catalog_failure(source, "read release details", error))?
            .ok_or(RefinementError::ReleaseNotFound)?;
        detail.versioned(track_ids)
    }
}
