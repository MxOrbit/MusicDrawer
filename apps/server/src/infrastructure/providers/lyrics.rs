use anyhow::{Context, Result};

use super::{LYRICS_BYTES, Lyrics, Providers, Service, catalog::SEARCH_LIMIT};
use crate::domain::lyrics::search::{LyricCandidate, LyricSearch};

impl Providers {
    pub(crate) async fn search_lyrics(&self, query: &LyricSearch) -> Result<Vec<LyricCandidate>> {
        let mut url = self.lrclib.join("/api/search")?;
        url.query_pairs_mut()
            .append_pair("track_name", query.title.trim());
        if let Some(artist) = &query.artist {
            url.query_pairs_mut()
                .append_pair("artist_name", artist.trim());
        }
        let Some(bytes) = self.http.get(url, 2 * 1024 * 1024, Service::Lrclib).await? else {
            return Ok(Vec::new());
        };
        let language = query.language.clone();
        tokio::task::spawn_blocking(move || {
            let rows: Vec<Lyrics> =
                serde_json::from_slice(&bytes).context("invalid LRCLIB search response")?;
            Ok(rows
                .into_iter()
                .take(SEARCH_LIMIT)
                .filter_map(|row| row.candidate())
                .filter(|row| language.is_none() || row.language == language)
                .collect())
        })
        .await?
    }
}

impl Lyrics {
    fn candidate(self) -> Option<LyricCandidate> {
        if self.instrumental {
            return None;
        }
        let title = self.track_name.filter(|name| !name.trim().is_empty())?;
        let duration_ms = self
            .duration
            .filter(|seconds| *seconds > 0.0)
            .map(|seconds| (seconds * 1000.0).round() as u64);
        [self.synced_lyrics, self.plain_lyrics]
            .into_iter()
            .flatten()
            .filter(|text| text.len() <= LYRICS_BYTES)
            .find_map(|text| {
                LyricCandidate::new(
                    "lrclib",
                    self.id
                        .filter(|id| *id > 0)
                        .map(|id| format!("https://lrclib.net/tracks/{id}")),
                    title.clone(),
                    self.artist_name.clone(),
                    self.album_name.clone(),
                    duration_ms,
                    &text,
                )
            })
    }
}
