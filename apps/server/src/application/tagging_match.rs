use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use anyhow::Result;
use tokio::sync::watch;

use super::{Application, telemetry::HttpAdmission};
use crate::{
    domain::{
        matching::{Candidate, TrackTable},
        media::Media,
        refinement::{Catalog, ReleaseDetail},
        source_cache::{Confidence, MatchedSource, SourceLink, album_key, release_date},
        tagging::{
            AMBIGUOUS_MATCH, MatchCriteria, MatchMode, NO_MATCH, SearchHints, TagValues,
            TrackChoices, TrackGrade, text,
        },
    },
    infrastructure::providers::association_used,
};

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
        let mut found = TrackChoices::new();
        for id in ids {
            association_used(input.catalog);
            let detail = if input.catalog == Catalog::Musicbrainz {
                let criteria = MatchCriteria::from_hints(input.hints, MatchMode::Strict);
                self.providers
                    .musicbrainz_candidate_detail(&id, &criteria)
                    .await?
                    .map(|(detail, table)| {
                        let ids = detail
                            .tracks
                            .iter()
                            .map(|track| track.recording_id.clone())
                            .collect();
                        ((detail, table), ids)
                    })
            } else {
                self.providers
                    .release_detail_with_ids(input.catalog, &id)
                    .await?
                    .map(|(detail, ids)| {
                        let table = TrackTable::from_tracks(&detail.tracks);
                        ((detail, table), ids)
                    })
            };
            let Some((detail, track_ids)) = detail else {
                if multiple {
                    return Ok(Err(AMBIGUOUS_MATCH));
                }
                continue;
            };
            if input
                .consider(&mut found, &id, detail, track_ids, own, true)
                .is_err()
            {
                return Ok(Err(AMBIGUOUS_MATCH));
            }
        }
        Ok(input.associated_result(found, own, multiple))
    }
}

impl MatchInput<'_> {
    fn associated_result(
        &self,
        choices: TrackChoices<Candidate>,
        own: Option<&SourceLink>,
        multiple: bool,
    ) -> Result<Candidate, &'static str> {
        let current = own.filter(|link| link.album_current(self.media));
        match choices.finish() {
            Err(_) if multiple => Err(AMBIGUOUS_MATCH),
            Err(_)
                if own.is_some()
                    && !current.is_some_and(|link| {
                        link.matched.confidence.permits(MatchMode::Strict)
                            && link.trusted_track(self.media, MatchMode::Strict)
                    }) =>
            {
                Err(NO_MATCH)
            }
            Ok(candidate)
                if candidate.matched.confidence == Confidence::Relaxed
                    && !current.is_some_and(|link| {
                        link.trusted_track(self.media, self.mode)
                            && link.matched.track_id == candidate.matched.track_id
                    }) =>
            {
                Err(NO_MATCH)
            }
            other => other,
        }
    }

    pub(super) fn consider(
        &self,
        choices: &mut TrackChoices<Candidate>,
        id: &str,
        (detail, table): (ReleaseDetail, Option<TrackTable>),
        track_ids: Vec<Option<String>>,
        own: Option<&SourceLink>,
        associated: bool,
    ) -> Result<(), &'static str> {
        let release = detail.release;
        if release.id != id
            || release.source != self.catalog
            || track_ids.len() != detail.tracks.len()
        {
            return Err(AMBIGUOUS_MATCH);
        }
        let mut criteria = MatchCriteria::from_hints(self.hints, self.mode)
            .with_edition(self.media, release_date(self.media));
        let current = own.filter(|link| link.album_current(self.media));
        if associated && current.is_none() {
            criteria.release_date = criteria.release_date.or(self.media.date.as_deref());
        }
        let trusted_album =
            current.is_some_and(|link| link.matched.confidence.permits(MatchMode::Strict));
        let known = own.filter(|link| link.trusted_track(self.media, MatchMode::Strict));
        let manual = current.is_some_and(|link| link.matched.confidence == Confidence::Manual);
        let trusted_song = known.is_some_and(|link| {
            link.matched
                .track_id
                .as_deref()
                .is_some_and(|id| manual || !id.starts_with("position:"))
        });
        let repeated_recording = self.catalog == Catalog::Musicbrainz
            && trusted_album
            && trusted_song
            && known.is_some_and(|link| {
                track_ids
                    .iter()
                    .filter(|id| **id == link.matched.track_id)
                    .nth(1)
                    .is_some()
            });
        for (track, track_id) in detail.tracks.into_iter().zip(track_ids) {
            if repeated_recording
                && (criteria
                    .track
                    .or(self.media.track)
                    .is_some_and(|expected| track.track != Some(expected))
                    || criteria
                        .disc
                        .is_some_and(|expected| track.disc != Some(expected)))
            {
                continue;
            }
            let mut matched =
                MatchedSource::from_track(self.catalog, id, &track, Confidence::Strict);
            if track_id.is_some() {
                matched.track_id = track_id;
            }
            if known.is_some_and(|link| link.matched.track_id != matched.track_id)
                || (self.catalog == Catalog::Musicbrainz
                    && self
                        .hints
                        .recording_id
                        .as_ref()
                        .is_some_and(|id| Some(id) != matched.track_id.as_ref()))
            {
                continue;
            }
            let Some(mut grade) =
                criteria.grade(&TagValues::from(&track), None, trusted_album, trusted_song)
            else {
                continue;
            };
            if associated && !trusted_album && criteria.album.is_none() {
                if self.mode != MatchMode::Relaxed
                    || !current.is_some_and(|link| {
                        link.trusted_track(self.media, self.mode)
                            && link.matched.track_id == matched.track_id
                    })
                {
                    continue;
                }
                grade = TrackGrade::SAVED_RELAXED;
            }
            matched.confidence = if manual && trusted_song {
                Confidence::Manual
            } else {
                grade.confidence()
            };
            choices.consider(
                grade,
                Candidate {
                    matched,
                    track,
                    table: table.clone(),
                },
            );
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::refinement::{EditableTags, ReleaseSummary};

    fn hints() -> SearchHints {
        SearchHints {
            title: Some("First–Light".into()),
            artist: Some("Singer".into()),
            album: Some("Summer Dreams".into()),
            track: Some(3),
            ..Default::default()
        }
    }

    fn edition(id: &str, title: &str, artist: &str) -> ReleaseDetail {
        let release = ReleaseSummary {
            source: Catalog::Netease,
            id: id.into(),
            title: "Summer Dreams".into(),
            artist: None,
            date: Some("2004".into()),
            country: None,
            catalog_number: None,
            format: None,
        };
        let track = EditableTags {
            album: Some(release.title.clone()),
            date: release.date.clone(),
            title: Some(title.into()),
            artist: Some(artist.into()),
            track: Some(3),
            disc: Some(2),
            ..Default::default()
        };
        ReleaseDetail {
            release,
            tracks: vec![track],
        }
    }

    fn choose(
        media: &Media,
        mode: MatchMode,
        own: Option<&SourceLink>,
        editions: &[ReleaseDetail],
    ) -> Result<MatchedSource, &'static str> {
        let input = MatchInput {
            catalog: Catalog::Netease,
            media,
            hints: &hints(),
            mode,
        };
        let mut choices = TrackChoices::new();
        for edition in editions {
            input.consider(
                &mut choices,
                &edition.release.id,
                (edition.clone(), None),
                vec![Some("17".into())],
                own,
                own.is_some(),
            )?;
        }
        Ok(choices.finish()?.matched)
    }

    #[test]
    fn catalog_tracks_rank_strict_then_corroborated_relaxed_in_either_order() {
        let media = Media {
            disc: Some(2),
            ..Default::default()
        };
        let strict = edition("1", "First–Light", "Singer");
        let alias = edition("2", "First–Light", "歌手 (Singer)");
        let partial = edition("3", "First-Light", "Singer feat. Guest");
        for editions in [
            [alias.clone(), strict.clone()],
            [strict.clone(), alias.clone()],
        ] {
            let winner = choose(&media, MatchMode::Relaxed, None, &editions).unwrap();
            assert_eq!(winner.confidence, Confidence::Strict);
            assert_eq!(winner.album_id, "1");
        }
        for editions in [
            [partial.clone(), alias.clone()],
            [alias.clone(), partial.clone()],
        ] {
            let winner = choose(&media, MatchMode::Relaxed, None, &editions).unwrap();
            assert_eq!(winner.confidence, Confidence::Relaxed);
            assert_eq!(winner.album_id, "2");
            assert_eq!(
                choose(&media, MatchMode::Strict, None, &editions),
                Err(NO_MATCH)
            );
        }
        let close = edition("4", "First–Light", "Singer & Guest");
        assert_eq!(
            choose(&media, MatchMode::Relaxed, None, &[alias, close]),
            Err(AMBIGUOUS_MATCH)
        );
        let mut wrong_disc = strict;
        wrong_disc.tracks[0].disc = Some(1);
        let live = edition("5", "First–Light (Live)", "Singer");
        assert_eq!(
            choose(&media, MatchMode::Relaxed, None, &[wrong_disc, live]),
            Err(NO_MATCH)
        );
    }

    #[test]
    fn relaxed_song_id_cannot_pick_a_row_when_strict_revalidation_is_ambiguous() {
        let media = Media::default();
        let mut detail = edition("1", "First–Light", "Singer");
        let mut other = detail.tracks[0].clone();
        other.disc = Some(1);
        detail.tracks.push(other);
        let own = SourceLink::new(
            MatchedSource {
                catalog: Catalog::Netease,
                album_id: "1".into(),
                track_id: Some("17".into()),
                confidence: Confidence::Relaxed,
            },
            &media,
        );
        let input = MatchInput {
            catalog: Catalog::Netease,
            media: &media,
            hints: &hints(),
            mode: MatchMode::Strict,
        };
        let mut choices = TrackChoices::new();
        input
            .consider(
                &mut choices,
                "1",
                (detail, None),
                vec![Some("17".into()), Some("18".into())],
                Some(&own),
                true,
            )
            .unwrap();
        assert!(matches!(
            input.associated_result(choices, Some(&own), false),
            Err(NO_MATCH)
        ));
        let single = edition("1", "First–Light", "Singer");
        let confirmed = choose(&media, MatchMode::Strict, Some(&own), &[single]).unwrap();
        assert_eq!(confirmed.confidence, Confidence::Strict);
    }

    #[test]
    fn confirming_only_the_album_cannot_upgrade_a_relaxed_track() {
        let media = Media::default();
        let detail = edition("1", "First-Light", "Singer");
        let matched = MatchedSource {
            catalog: Catalog::Netease,
            album_id: "1".into(),
            track_id: Some("17".into()),
            confidence: Confidence::Relaxed,
        };
        let weak = SourceLink::new(matched.clone(), &media);
        let album_only = SourceLink::confirmed(
            MatchedSource {
                track_id: None,
                confidence: Confidence::Strict,
                ..matched
            },
            &media,
            Some(&weak),
            &media,
        );
        for prior in [&weak, &album_only] {
            assert_eq!(
                choose(
                    &media,
                    MatchMode::Strict,
                    Some(prior),
                    std::slice::from_ref(&detail)
                ),
                Err(NO_MATCH)
            );
            let replay = choose(
                &media,
                MatchMode::Relaxed,
                Some(prior),
                std::slice::from_ref(&detail),
            )
            .unwrap();
            assert_eq!(replay.confidence, Confidence::Relaxed);
        }
    }
}
