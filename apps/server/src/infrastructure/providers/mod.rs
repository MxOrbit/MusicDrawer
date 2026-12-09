mod http;
mod musicbrainz;

use anyhow::{Context, Result};
use reqwest::Url;
use serde::Deserialize;
use uuid::Uuid;

use crate::domain::tagging::{Artwork, MatchCriteria, MatchMode, SearchHints, TagValues, text};

use self::http::{Http, Service, endpoint};

pub const DEFAULT_MUSICBRAINZ: &str = "https://musicbrainz.org";
pub const DEFAULT_COVER_ART: &str = "https://coverartarchive.org";
pub const DEFAULT_LRCLIB: &str = "https://lrclib.net";

const ART_BYTES: usize = 5 * 1024 * 1024;
const LYRICS_BYTES: usize = 256 * 1024;

#[derive(Clone)]
pub struct Providers {
    http: Http,
    musicbrainz: Url,
    cover_art: Url,
    lrclib: Url,
}

impl Providers {
    pub fn new() -> Result<Self> {
        Self::with_endpoints(DEFAULT_MUSICBRAINZ, DEFAULT_COVER_ART, DEFAULT_LRCLIB)
    }

    /// Accepts service origins. The application determines which origins operators may override.
    pub fn with_endpoints(musicbrainz: &str, cover_art: &str, lrclib: &str) -> Result<Self> {
        Ok(Self {
            http: Http::new()?,
            musicbrainz: endpoint(musicbrainz).context("invalid MusicBrainz origin")?,
            cover_art: endpoint(cover_art).context("invalid Cover Art Archive origin")?,
            lrclib: endpoint(lrclib).context("invalid LRCLIB origin")?,
        })
    }

    pub async fn lookup(
        &self,
        hints: &SearchHints,
        mode: MatchMode,
    ) -> Result<Result<TagValues, &'static str>> {
        let criteria = match MatchCriteria::new(hints, mode) {
            Ok(criteria) => criteria,
            Err(reason) => return Ok(Err(reason)),
        };
        let mut track = match self.musicbrainz_match(&criteria).await? {
            Ok(track) => track,
            Err(reason) => return Ok(Err(reason)),
        };

        let duration_ms = criteria.duration_ms.or(track.duration_ms);
        let (artwork, lyrics) = tokio::join!(
            self.artwork(track.release_id),
            self.lyrics(&track.tags, duration_ms),
        );
        track.tags.artwork = optional_result("Cover Art Archive", track.release_id, artwork);
        track.tags.lyrics = optional_result("LRCLIB", track.release_id, lyrics);
        Ok(Ok(track.tags))
    }

    async fn artwork(&self, release_id: Uuid) -> Result<Option<Artwork>> {
        let url = self
            .cover_art
            .join(&format!("/release/{release_id}/front-500"))?;
        let Some(data) = self.http.get(url, ART_BYTES, Service::CoverArt).await? else {
            return Ok(None);
        };
        let mime = if data.starts_with(&[0xff, 0xd8, 0xff]) {
            "image/jpeg"
        } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else {
            anyhow::bail!("Cover Art Archive returned an unsupported image");
        };
        Ok(Some(Artwork {
            mime: mime.to_owned(),
            data,
        }))
    }

    async fn lyrics(&self, tags: &TagValues, duration_ms: Option<u64>) -> Result<Option<String>> {
        let (Some(title), Some(artist), Some(album), Some(duration_ms)) = (
            tags.title.as_deref(),
            tags.artist.as_deref(),
            tags.album.as_deref(),
            duration_ms,
        ) else {
            return Ok(None);
        };
        let duration = duration_ms / 1000 + u64::from(duration_ms % 1000 >= 500);
        let mut url = self.lrclib.join("/api/get")?;
        url.query_pairs_mut()
            .append_pair("track_name", title)
            .append_pair("artist_name", artist)
            .append_pair("album_name", album)
            .append_pair("duration", &duration.to_string());
        let Some(bytes) = self.http.get(url, LYRICS_BYTES, Service::Lrclib).await? else {
            return Ok(None);
        };
        let lyrics: Lyrics = serde_json::from_slice(&bytes).context("invalid LRCLIB response")?;
        if lyrics
            .duration
            .is_some_and(|actual| (actual - duration_ms as f64 / 1000.0).abs() > 2.0)
        {
            anyhow::bail!("LRCLIB returned lyrics for a different track duration");
        }
        Ok(lyrics
            .synced_lyrics
            .as_deref()
            .and_then(text)
            .or_else(|| lyrics.plain_lyrics.as_deref().and_then(text))
            .map(str::to_owned))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lyrics {
    duration: Option<f64>,
    synced_lyrics: Option<String>,
    plain_lyrics: Option<String>,
}

fn optional_result<T>(provider: &str, release_id: Uuid, result: Result<Option<T>>) -> Option<T> {
    match result {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(provider, %release_id, error = %format_args!("{error:#}"), "optional tagging lookup failed");
            None
        }
    }
}

#[cfg(test)]
mod tests;
