//! Provider identities remain useful after the corresponding response expires.
//! The two stamps deliberately contain only the fields used for matching.
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use super::{
    media::Media,
    refinement::{Catalog, EditableTags},
    tagging::MatchMode,
};

#[derive(Default, Debug)]
pub(crate) struct AssetKeys {
    pub artwork: Option<String>,
    pub lyrics: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Manual,
    Strict,
    Relaxed,
}

impl From<MatchMode> for Confidence {
    fn from(mode: MatchMode) -> Self {
        match mode {
            MatchMode::Strict => Self::Strict,
            MatchMode::Relaxed => Self::Relaxed,
        }
    }
}

impl Confidence {
    pub(crate) fn permits(self, mode: MatchMode) -> bool {
        self != Self::Relaxed || mode == MatchMode::Relaxed
    }

    fn stronger_than(self, current: Self) -> bool {
        self == Self::Manual || (self == Self::Strict && current == Self::Relaxed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchedSource {
    pub catalog: Catalog,
    pub album_id: String,
    pub track_id: Option<String>,
    pub confidence: Confidence,
}

impl MatchedSource {
    pub(crate) fn from_track(
        catalog: Catalog,
        album_id: &str,
        track: &EditableTags,
        confidence: Confidence,
    ) -> Self {
        // A position is meaningful only within this provider's exact release.
        // Never treat it as a recording ID when searching another release.
        let track_id = track.recording_id.clone().or_else(|| {
            track
                .track
                .map(|number| format!("position:{}:{number}", track.disc.unwrap_or(1)))
        });
        Self {
            catalog,
            album_id: album_id.into(),
            track_id,
            confidence,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLink {
    pub matched: MatchedSource,
    pub slot: u32,
    pub album_key: String,
    distinct_release_date: Option<String>,
    album_stamp: String,
    track_stamp: Option<String>,
    track_confidence: Option<Confidence>,
}

impl SourceLink {
    pub fn new(matched: MatchedSource, media: &Media) -> Self {
        let slot = media
            .cache
            .as_ref()
            .filter(|_| matched.catalog == Catalog::Musicbrainz)
            .and_then(|cache| {
                cache
                    .albums
                    .release_ids
                    .iter()
                    .position(|id| id.eq_ignore_ascii_case(&matched.album_id))
            })
            .unwrap_or_default() as u32;
        Self {
            slot,
            album_key: album_key(media),
            distinct_release_date: distinct_release_date(media).map(str::to_owned),
            album_stamp: album_stamp(media),
            track_stamp: matched.track_id.as_ref().map(|_| track_stamp(media)),
            track_confidence: matched.track_id.as_ref().map(|_| matched.confidence),
            matched,
        }
    }

    pub(crate) fn confirmed(
        matched: MatchedSource,
        media: &Media,
        prior: Option<&Self>,
        before: &Media,
    ) -> Self {
        let mut next = Self::new(matched, media);
        if let Some(prior) = prior {
            // Validate the old match against the input, then stamp the actual
            // output. Filling a date must not undo a manual edition choice.
            if prior.album_current(before)
                && prior
                    .matched
                    .confidence
                    .stronger_than(next.matched.confidence)
            {
                next.matched.confidence = prior.matched.confidence;
            }
            // An album information lookup can confirm a release without confirming any song.
            // It must not erase or raise the confidence of the recording proof.
            if next.matched.track_id.is_none() {
                next.matched.track_id.clone_from(&prior.matched.track_id);
                next.track_stamp.clone_from(&prior.track_stamp);
                next.track_confidence = prior.track_confidence;
            } else if next.matched.track_id == prior.matched.track_id
                && prior.track_current(before)
                && prior
                    .track_confidence
                    .zip(next.track_confidence)
                    .is_some_and(|(old, new)| old.stronger_than(new))
            {
                next.track_confidence = prior.track_confidence;
            }
        }
        next
    }

    pub fn album_current(&self, media: &Media) -> bool {
        self.album_stamp == album_stamp(media)
            && (media.cache.is_none()
                || self.distinct_release_date.as_deref() == distinct_release_date(media))
    }

    pub fn track_current(&self, media: &Media) -> bool {
        self.track_stamp
            .as_ref()
            .is_some_and(|stamp| *stamp == track_stamp(media))
    }

    pub(crate) fn trusted_track(&self, media: &Media, mode: MatchMode) -> bool {
        self.track_current(media)
            && self
                .track_confidence
                .is_some_and(|level| level.permits(mode))
    }
}

/// Only an explicit release date (or a verified edition date) can narrow a
/// search. A recording year alone cannot select an edition.
pub(crate) fn release_date(media: &Media) -> Option<&str> {
    let tags = &media.cache.as_ref()?.albums;
    let dates = tags.release_dates.as_ref()?;
    dates.first().map(String::as_str)
}

// The common date is already in album_stamp. A verified provider write can
// lend that same date to the local album cache without adding a second tag.
// Re-reading the file must not make that association stale.
fn distinct_release_date(media: &Media) -> Option<&str> {
    release_date(media).filter(|&date| Some(date) != media.date.as_deref())
}

pub(crate) fn compatible_dates(left: Option<&str>, right: Option<&str>) -> bool {
    let normalize = super::organization::normalized_date;
    left.and_then(normalize)
        .zip(right.and_then(normalize))
        .is_none_or(|(a, b)| super::quality::date_precision(&a, &b).is_some())
}

pub(crate) fn album_key(media: &Media) -> String {
    let title = media.album.as_deref().unwrap_or_default();
    let normalized: String = title.nfkc().flat_map(char::to_lowercase).collect();
    let key = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
    // Keep even pathological embedded titles within the index entry budget.
    if key.len() > 512 {
        blake3::hash(key.as_bytes()).to_hex().to_string()
    } else {
        key
    }
}

fn album_stamp(media: &Media) -> String {
    stamp(&(&media.album, &media.album_artist, &media.date))
}

fn track_stamp(media: &Media) -> String {
    stamp(&(&media.title, &media.artist, media.track, media.disc))
}

fn stamp(fields: &impl Serialize) -> String {
    let bytes =
        serde_json::to_vec(fields).expect("matching fields contain only strings and numbers");
    blake3::hash(&bytes).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matched() -> MatchedSource {
        MatchedSource {
            catalog: Catalog::Netease,
            album_id: "201".into(),
            track_id: Some("34".into()),
            confidence: Confidence::Strict,
        }
    }

    #[test]
    fn changed_fields_revalidate_only_their_own_identity() {
        let media = Media::default();
        let link = SourceLink::new(matched(), &media);
        for edited in [
            Media {
                title: Some("Track".into()),
                ..media.clone()
            },
            Media {
                artist: Some("Artist".into()),
                ..media.clone()
            },
            Media {
                track: Some(5),
                ..media.clone()
            },
            Media {
                disc: Some(2),
                ..media.clone()
            },
        ] {
            assert!(!link.track_current(&edited));
            assert!(link.album_current(&edited));
        }
        for edited in [
            Media {
                album: Some("Record".into()),
                ..media.clone()
            },
            Media {
                album_artist: Some("Band".into()),
                ..media.clone()
            },
            Media {
                date: Some("2026".into()),
                ..media.clone()
            },
        ] {
            assert!(link.track_current(&edited));
            assert!(!link.album_current(&edited));
        }
        let enriched = Media {
            has_cover: true,
            lyrics_bytes: Some(128),
            ..media
        };
        assert!(link.track_current(&enriched));
        assert!(link.album_current(&enriched));
    }

    #[test]
    fn confirming_an_album_does_not_upgrade_the_recording() {
        let media = Media::default();
        let track = SourceLink::new(
            MatchedSource {
                confidence: Confidence::Relaxed,
                ..matched()
            },
            &media,
        );
        let album = SourceLink::confirmed(
            MatchedSource {
                track_id: None,
                ..matched()
            },
            &media,
            Some(&track),
            &media,
        );
        assert_eq!(album.matched.confidence, Confidence::Strict);
        assert_eq!(album.matched.track_id, track.matched.track_id);
        assert!(album.trusted_track(&media, MatchMode::Relaxed));
        assert!(!album.trusted_track(&media, MatchMode::Strict));
    }
}
