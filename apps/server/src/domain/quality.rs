use std::cmp::Ordering;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Compare normalized, validated release dates. A differing month or day
/// represents conflicting evidence, not an opportunity to fill in precision.
pub(crate) fn date_precision(left: &str, right: &str) -> Option<Ordering> {
    (left.starts_with(right) || right.starts_with(left)).then(|| left.len().cmp(&right.len()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AudioQualityReason {
    Decodable,
    Lossless,
    BitDepth,
    SampleRate,
    Bitrate,
    ModifiedTime,
    ValidLyrics,
    StableOrder,
}

#[derive(Clone, Copy, Debug)]
pub struct AudioQuality<'a> {
    pub decodable: bool,
    pub lossless: Option<bool>,
    pub bit_depth: Option<u16>,
    pub sample_rate: Option<u32>,
    pub bitrate_kbps: Option<u32>,
    pub modified_nanos: i128,
    pub valid_lyrics: bool,
    pub path: &'a str,
}

impl AudioQuality<'_> {
    pub fn compare(&self, other: &Self) -> (Ordering, AudioQualityReason) {
        use AudioQualityReason::*;

        let depth = |audio: &Self| {
            audio
                .bit_depth
                .filter(|&bits| bits > 0 && audio.lossless == Some(true))
        };
        let bitrate = |audio: &Self| {
            audio
                .bitrate_kbps
                .filter(|&rate| rate > 0 && audio.lossless == Some(false))
        };
        let rate = |audio: &Self| audio.sample_rate.filter(|&rate| rate > 0);
        [
            (self.decodable.cmp(&other.decodable), Decodable),
            (
                (self.lossless == Some(true)).cmp(&(other.lossless == Some(true))),
                Lossless,
            ),
            (depth(self).cmp(&depth(other)), BitDepth),
            (rate(self).cmp(&rate(other)), SampleRate),
            (bitrate(self).cmp(&bitrate(other)), Bitrate),
            (self.modified_nanos.cmp(&other.modified_nanos), ModifiedTime),
            (self.valid_lyrics.cmp(&other.valid_lyrics), ValidLyrics),
        ]
        .into_iter()
        .find(|(order, _)| !order.is_eq())
        .unwrap_or_else(|| (other.path.cmp(self.path), StableOrder))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentQuality {
    Document { bytes: u64 },
    Image { pixels: Option<u64>, bytes: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachmentQualityReason {
    Decodable,
    Pixels,
    NonEmpty,
    Size,
    Equal,
}

impl AttachmentQuality {
    pub fn compare(self, other: Self) -> Option<(Ordering, AttachmentQualityReason)> {
        use AttachmentQualityReason::*;

        let sizes = match (self, other) {
            (Self::Document { bytes: left }, Self::Document { bytes: right }) => {
                if (left == 0) != (right == 0) {
                    return Some((left.cmp(&right), NonEmpty));
                }
                left.cmp(&right)
            }
            (
                Self::Image {
                    pixels: left,
                    bytes: left_bytes,
                },
                Self::Image {
                    pixels: right,
                    bytes: right_bytes,
                },
            ) => {
                let left = left.filter(|&pixels| pixels > 0);
                let right = right.filter(|&pixels| pixels > 0);
                if left.is_none() && right.is_none() {
                    return None;
                }
                if left != right {
                    let reason = if left.is_some() && right.is_some() {
                        Pixels
                    } else {
                        Decodable
                    };
                    return Some((left.cmp(&right), reason));
                }
                left_bytes.cmp(&right_bytes)
            }
            _ => return None,
        };
        Some((sizes, if sizes.is_eq() { Equal } else { Size }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio() -> AudioQuality<'static> {
        AudioQuality {
            decodable: true,
            lossless: Some(true),
            bit_depth: Some(16),
            sample_rate: Some(48_000),
            bitrate_kbps: Some(256),
            modified_nanos: 1,
            valid_lyrics: false,
            path: "album/track.wav",
        }
    }

    #[test]
    fn audio_reasons_follow_the_first_decisive_evidence_in_both_directions() {
        use AudioQualityReason::*;

        let lossless = audio();
        let lossy = AudioQuality {
            lossless: Some(false),
            ..lossless
        };
        for (better, worse, reason) in [
            (
                lossy,
                AudioQuality {
                    decodable: false,
                    ..lossless
                },
                Decodable,
            ),
            (
                lossless,
                AudioQuality {
                    sample_rate: Some(96_000),
                    ..lossy
                },
                Lossless,
            ),
            (
                AudioQuality {
                    bit_depth: Some(24),
                    sample_rate: Some(44_100),
                    ..lossless
                },
                lossless,
                BitDepth,
            ),
            (
                lossy,
                AudioQuality {
                    bit_depth: Some(32),
                    sample_rate: Some(44_100),
                    bitrate_kbps: Some(320),
                    ..lossy
                },
                SampleRate,
            ),
            (
                lossy,
                AudioQuality {
                    bitrate_kbps: Some(128),
                    modified_nanos: 2,
                    ..lossy
                },
                Bitrate,
            ),
            (
                lossless,
                AudioQuality {
                    bitrate_kbps: Some(1500),
                    modified_nanos: 0,
                    valid_lyrics: true,
                    ..lossless
                },
                ModifiedTime,
            ),
            (
                AudioQuality {
                    valid_lyrics: true,
                    path: "z",
                    ..lossless
                },
                lossless,
                ValidLyrics,
            ),
            (
                lossless,
                AudioQuality {
                    path: "z",
                    ..lossless
                },
                StableOrder,
            ),
        ] {
            assert_eq!(better.compare(&worse), (Ordering::Greater, reason));
            assert_eq!(worse.compare(&better), (Ordering::Less, reason));
        }
        assert_eq!(lossless.compare(&lossless), (Ordering::Equal, StableOrder));
    }

    #[test]
    fn image_quality_needs_a_verified_winner_and_preserves_ties() {
        use AttachmentQuality::{Document, Image};
        use AttachmentQualityReason::*;
        use Ordering::{Equal as Tie, Greater, Less};

        let cover = Image {
            pixels: Some(100),
            bytes: 100,
        };
        let corrupt = Image {
            pixels: None,
            bytes: 1_000,
        };
        assert_eq!(cover.compare(corrupt), Some((Greater, Decodable)));
        assert_eq!(corrupt.compare(corrupt), None);
        assert_eq!(
            cover.compare(Image {
                pixels: Some(120),
                bytes: 90
            }),
            Some((Less, Pixels))
        );
        assert_eq!(
            cover.compare(Image {
                pixels: Some(100),
                bytes: 90
            }),
            Some((Greater, Size))
        );
        assert_eq!(cover.compare(cover), Some((Tie, Equal)));
        assert_eq!(cover.compare(Document { bytes: 1 }), None);
    }
}
