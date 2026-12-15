use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{
    organization::AlbumTags,
    tagging::{SearchHints, TagField},
};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Media {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub date: Option<String>,
    pub disc: Option<u32>,
    pub track: Option<u32>,
    pub has_cover: bool,
    /// UTF-8 bytes of valid embedded lyrics plus the sizes of valid paired lyrics.
    pub lyrics_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lyrics_unknown: bool,
    #[serde(skip)]
    #[schema(ignore)]
    pub cache: Option<Box<MediaCache>>,
}

impl Media {
    pub(crate) fn sidecar_issue(&self) -> Option<&str> {
        self.cache.as_ref()?.lyrics.as_ref()?.issue.as_deref()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaCache {
    pub albums: AlbumTags,
    pub changed: (i64, i64),
    pub present: Vec<TagField>,
    /// Only a full tagging inspection reads duration and strict provider identifiers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hints: Option<SearchHints>,
    extension: String,
    lyrics: Option<PreferredLyrics>,
    #[serde(default)]
    lyric_version: u8,
    #[serde(default)]
    album_version: u8,
}

impl MediaCache {
    const LYRIC_VERSION: u8 = 3;
    const ALBUM_VERSION: u8 = 1;

    pub(crate) fn new(
        albums: AlbumTags,
        changed: (i64, i64),
        present: Vec<TagField>,
        extension: &str,
        lyrics: Option<PreferredLyrics>,
    ) -> Self {
        Self {
            albums,
            changed,
            present,
            hints: None,
            extension: extension.into(),
            lyrics,
            lyric_version: Self::LYRIC_VERSION,
            album_version: Self::ALBUM_VERSION,
        }
    }

    pub(crate) fn matches(
        &self,
        changed: (i64, i64),
        extension: &str,
        lyrics: Option<&PreferredLyrics>,
    ) -> bool {
        self.lyric_version == Self::LYRIC_VERSION
            && self.album_version == Self::ALBUM_VERSION
            && self.changed == changed
            && self.extension == extension
            && self.lyrics.as_ref() == lyrics
            && (self.albums.dates.is_empty() || self.albums.release_dates.is_some())
    }
}

/// Unknown sidecars still protect the local lyrics from fill-only edits.
/// Only verified lyrics contribute bytes to the display and ranking.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PreferredLyrics {
    #[serde(default)]
    pub(crate) digest: String,
    pub(crate) size: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lyrics_unknown: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) issue: Option<String>,
}
