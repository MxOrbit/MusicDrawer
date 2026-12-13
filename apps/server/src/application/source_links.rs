use anyhow::Result;

use super::Application;
use crate::domain::{
    media::Media,
    refinement::Catalog,
    source_cache::{MatchedSource, SourceLink, album_key, compatible_dates, release_date},
    tagging::MatchMode,
};

impl Application {
    pub(super) async fn source_links(
        &self,
        file_id: &str,
        catalog: Catalog,
    ) -> Result<Vec<SourceLink>> {
        self.store
            .source_links(self.inventory_root_key()?, file_id, catalog)
            .await
    }

    pub(super) async fn confirmed_links(
        &self,
        file_id: &str,
        media: &Media,
        matches: &[MatchedSource],
        before: &Media,
    ) -> Result<Vec<SourceLink>> {
        let mut links = Vec::with_capacity(matches.len());
        for matched in matches {
            let previous = self.source_links(file_id, matched.catalog).await?;
            let prior = previous
                .iter()
                .find(|link| link.matched.album_id == matched.album_id);
            links.push(SourceLink::confirmed(matched.clone(), media, prior, before));
        }
        Ok(links)
    }

    /// For already-current files, including explicit manual matches that did
    /// not need a rewrite. A stale observation cannot claim a newer version.
    pub(super) async fn remember_links(
        &self,
        file_id: &str,
        expected_identity: &str,
        media: &Media,
        matches: &[MatchedSource],
    ) {
        if matches.is_empty() {
            return;
        }
        let save = async {
            let root = self.inventory_root_key()?;
            let Some((record, version)) = self.store.inventory_target(root, file_id).await? else {
                return Ok(());
            };
            if version.identity != expected_identity
                || record.media.as_ref().is_none_or(|current| {
                    let evidence = SourceLink::new(matches[0].clone(), media);
                    !evidence.album_current(current)
                        || (evidence.matched.track_id.is_some() && !evidence.track_current(current))
                })
            {
                return Ok(());
            }
            for link in self.confirmed_links(file_id, media, matches, media).await? {
                self.store.save_source_link(root, &version, &link).await?;
            }
            anyhow::Ok(())
        };
        if let Err(error) = save.await {
            tracing::warn!(%error, %file_id, "could not save confirmed provider match");
        }
    }

    /// Other songs provide possible *release* IDs only. A later lookup still
    /// needs a unique row in the corresponding track list for the current song.
    pub(super) async fn album_suggestions(
        &self,
        catalog: Catalog,
        media: &Media,
        mode: MatchMode,
    ) -> Result<Vec<String>> {
        let key = album_key(media);
        let mut candidates = Vec::new();
        let mut after = None::<(String, String)>;
        loop {
            let page = self
                .store
                .source_album_candidates(
                    self.inventory_root_key()?,
                    catalog,
                    &key,
                    after
                        .as_ref()
                        .map(|(file, release)| (file.as_str(), release.as_str())),
                    64,
                )
                .await?;
            if let Some(last) = page.last() {
                after = Some((last.file_id.clone(), last.link.matched.album_id.clone()));
            }
            let done = page.len() < 64;
            for entry in page {
                let link = entry.link;
                if link.slot != 0
                    || !link.album_current(&entry.media)
                    || !link.matched.confidence.permits(mode)
                    || !same_album_context(media, &entry.media)
                {
                    continue;
                }
                if !candidates.contains(&link.matched.album_id) {
                    candidates.push(link.matched.album_id);
                    if candidates.len() > 8 {
                        return Ok(candidates);
                    }
                }
            }
            if done {
                return Ok(candidates);
            }
        }
    }
}

fn same_album_context(left: &Media, right: &Media) -> bool {
    if !compatible_dates(
        release_date(left).or(left.date.as_deref()),
        release_date(right).or(right.date.as_deref()),
    ) {
        return false;
    }
    let mode = MatchMode::Strict;
    if let Some((a, b)) = left
        .album_artist
        .as_deref()
        .zip(right.album_artist.as_deref())
    {
        return mode.same_text(a, b);
    }
    left.artist
        .as_deref()
        .zip(right.artist.as_deref())
        .is_some_and(|(a, b)| mode.same_text(a, b))
}
