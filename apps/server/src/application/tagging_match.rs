use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use anyhow::Result;
use tokio::sync::watch;

use super::{Application, telemetry::HttpAdmission};
use crate::{
    domain::{
        media::Media,
        refinement::{Catalog, EditableTags},
        source_cache::{MatchedSource, SourceLink, album_key, compatible_dates, release_date},
        tagging::{AMBIGUOUS_MATCH, MatchCriteria, MatchMode, NO_MATCH, SearchHints, text},
    },
    infrastructure::providers::association_used,
};

pub(super) struct Candidate {
    pub matched: MatchedSource,
    pub track: EditableTags,
}

pub(super) struct MatchInput<'a> {
    pub catalog: Catalog,
    pub media: &'a Media,
    pub hints: &'a SearchHints,
    pub mode: MatchMode,
}

impl Application {
    /// Stored IDs provide a bounded candidate set, never evidence for a
    /// different recording or a better match grade by themselves.
    pub(super) async fn associated_track(
        &self,
        input: &MatchInput<'_>,
        links: &[SourceLink],
        shared: Option<String>,
    ) -> Result<Result<Candidate, &'static str>> {
        let own = links.iter().find(|link| link.slot == 0);
        if let Some(link) = own
            && input.catalog == Catalog::Musicbrainz
            && (input
                .hints
                .release_id
                .as_ref()
                .is_some_and(|id| *id != link.matched.album_id)
                || input
                    .hints
                    .recording_id
                    .as_ref()
                    .zip(link.matched.track_id.as_ref())
                    .is_some_and(|(a, b)| a != b))
        {
            return Ok(Err(NO_MATCH));
        }
        let ids = if let Some(link) = own {
            vec![link.matched.album_id.clone()]
        } else if input.catalog == Catalog::Musicbrainz && input.hints.release_id.is_some() {
            // The file itself has stronger, version-specific evidence.
            return Ok(Err(NO_MATCH));
        } else {
            let mut ids = self
                .album_suggestions(input.catalog, input.media, input.mode)
                .await?;
            if let Some(id) = shared
                && !ids.contains(&id)
            {
                ids.push(id);
            }
            ids
        };
        if ids.len() > 8 {
            return Ok(Err(AMBIGUOUS_MATCH));
        }
        let multiple = ids.len() > 1;
        let mut found = None;
        for id in ids {
            association_used();
            let detail = if input.catalog == Catalog::Musicbrainz {
                let criteria = MatchCriteria::new(input.hints, input.mode).ok();
                self.providers
                    .musicbrainz_candidate_detail(&id, criteria.as_ref())
                    .await?
                    .map(|detail| {
                        let ids = detail
                            .tracks
                            .iter()
                            .map(|track| track.recording_id.clone())
                            .collect();
                        (detail, ids)
                    })
            } else {
                self.providers
                    .release_detail_with_ids(input.catalog, &id)
                    .await?
            };
            let Some((detail, track_ids)) = detail else {
                if multiple {
                    return Ok(Err(AMBIGUOUS_MATCH));
                }
                continue;
            };
            if detail.release.id != id || detail.release.source != input.catalog {
                return Ok(Err(AMBIGUOUS_MATCH));
            }
            let trusted_album = own.is_some_and(|link| {
                link.album_current(input.media) && link.matched.confidence.permits(input.mode)
            });
            if !trusted_album && !input.matches_album(&detail.release, own) {
                continue;
            }
            let known_song = own
                .filter(|link| link.trusted_track(input.media, input.mode))
                .and_then(|link| link.matched.track_id.as_deref());
            for (track, track_id) in detail.tracks.into_iter().zip(track_ids) {
                let candidate = input.candidate(&id, track, track_id);
                let matches = if let Some(known) = known_song {
                    candidate.matched.track_id.as_deref() == Some(known)
                        && (!known.starts_with("position:")
                            || input.matches_track(&candidate.track)
                            || own.is_some_and(|link| {
                                link.matched.confidence
                                    == crate::domain::source_cache::Confidence::Manual
                            }))
                } else {
                    input.matches_track(&candidate.track)
                };
                if !matches {
                    continue;
                }
                if found.replace(candidate).is_some() {
                    return Ok(Err(AMBIGUOUS_MATCH));
                }
            }
        }
        Ok(found.ok_or(if multiple { AMBIGUOUS_MATCH } else { NO_MATCH }))
    }
}

impl MatchInput<'_> {
    fn matches_album(
        &self,
        release: &crate::domain::refinement::ReleaseSummary,
        prior: Option<&SourceLink>,
    ) -> bool {
        let media = self.media;
        if let Some(title) = self.hints.album.as_deref().and_then(text)
            && !self.mode.same_text(title, &release.title)
        {
            return false;
        }
        if let Some((local, remote)) = media.album_artist.as_deref().zip(release.artist.as_deref())
            && !self.mode.same_text(local, remote)
        {
            return false;
        }
        let date = release_date(media).or_else(|| {
            // A changed date or a conflicting year is sufficient to decline a
            // borrowed ID. Only explicit edition dates narrow a fresh search.
            prior
                .is_none_or(|link| !link.album_current(media))
                .then_some(media.date.as_deref())
                .flatten()
        });
        compatible_dates(date, release.date.as_deref())
    }

    pub(super) fn matches_track(&self, row: &EditableTags) -> bool {
        let (Some(title), Some(artist)) = (
            self.hints.title.as_deref().and_then(text),
            self.hints.artist.as_deref().and_then(text),
        ) else {
            return false;
        };
        self.mode
            .matches_catalog_track(row, title, artist, self.media.disc, self.hints.track)
            && (self.catalog != Catalog::Musicbrainz
                || self
                    .hints
                    .recording_id
                    .as_ref()
                    .is_none_or(|id| row.recording_id.as_ref() == Some(id)))
    }

    pub(super) fn candidate(
        &self,
        album: &str,
        track: EditableTags,
        song_id: Option<String>,
    ) -> Candidate {
        let mut matched = MatchedSource::from_track(self.catalog, album, &track, self.mode.into());
        if song_id.is_some() {
            matched.track_id = song_id;
        }
        Candidate { matched, track }
    }
}

type AlbumKey = (String, String, String);
type PendingAlbums = HashMap<AlbumKey, watch::Receiver<Option<String>>>;

/// MusicBrainz recording searches differ by song, even for a single edition.
/// Let sibling searches borrow the first verified release ID while it is in
/// flight. Each sibling must still resolve its own unique recording.
#[derive(Clone, Default)]
pub(super) struct AlbumLookups {
    pending: Arc<Mutex<PendingAlbums>>,
}

pub(super) struct AlbumLead<'a> {
    registry: &'a AlbumLookups,
    key: AlbumKey,
    sender: watch::Sender<Option<String>>,
}

impl Drop for AlbumLead<'_> {
    fn drop(&mut self) {
        self.registry.pending.lock().unwrap().remove(&self.key);
    }
}

impl AlbumLead<'_> {
    pub(super) fn confirm(&self, id: String) {
        self.sender.send_replace(Some(id));
    }
}

impl AlbumLookups {
    pub(super) async fn join(
        &self,
        job_id: &str,
        media: &Media,
        native: bool,
    ) -> (Option<AlbumLead<'_>>, Option<String>) {
        let album = album_key(media);
        let Some(artist) = media
            .album_artist
            .as_deref()
            .or(media.artist.as_deref())
            .and_then(text)
        else {
            return (None, None);
        };
        if album.is_empty() {
            return (None, None);
        }
        let key = (job_id.to_owned(), album, artist.trim().to_lowercase());
        let mut receiver = {
            let mut pending = self.pending.lock().unwrap();
            match pending.get(&key) {
                Some(_) if native => return (None, None),
                Some(receiver) => receiver.clone(),
                None => {
                    let (sender, receiver) = watch::channel(None);
                    pending.insert(key.clone(), receiver);
                    return (
                        Some(AlbumLead {
                            registry: self,
                            key,
                            sender,
                        }),
                        None,
                    );
                }
            }
        };
        let mut slot = HttpAdmission::start().await;
        let _ = slot.wait(receiver.changed()).await;
        (None, receiver.borrow().clone())
    }
}
