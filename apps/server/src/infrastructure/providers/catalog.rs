use anyhow::{Context, Result, ensure};
use uuid::Uuid;

use crate::domain::refinement::{Catalog, EditableTags, ReleaseDetail, ReleaseSummary, SearchKind};
use crate::domain::tagging::Artwork;

use super::{Providers, http::Service};

mod album_date;
pub(crate) use album_date::{AlbumMatch, AlbumQuery};

pub(super) const SEARCH_LIMIT: usize = 25;
pub(super) const MAX_RELEASE_TRACKS: usize = 2_000;
const MAX_QUERY_CHARS: usize = 512;
const MAX_FIELD_BYTES: usize = 2_048;

impl Providers {
    pub fn catalogs(&self) -> Vec<Catalog> {
        let mut sources = vec![
            Catalog::Musicbrainz,
            Catalog::Qqmusic,
            Catalog::Netease,
            Catalog::Kugou,
            Catalog::Migu,
            Catalog::Kuwo,
        ];
        if self.discogs.is_some() {
            sources.push(Catalog::Discogs);
        }
        sources
    }

    pub async fn search_releases(
        &self,
        source: Catalog,
        kind: SearchKind,
        q: &str,
    ) -> Result<Vec<ReleaseSummary>> {
        let q = search_query(q)?;
        match source {
            Catalog::Musicbrainz => self.musicbrainz_search(kind, q).await,
            Catalog::Qqmusic => self.qqmusic.search(&self.http, kind, q).await,
            Catalog::Netease => self.netease.search(&self.http, kind, q).await,
            Catalog::Kugou => self.kugou.search(&self.http, kind, q).await,
            Catalog::Migu => self.migu.search(&self.http, kind, q).await,
            Catalog::Kuwo => self.kuwo.search(&self.http, kind, q).await,
            Catalog::Discogs => {
                self.discogs
                    .as_ref()
                    .context("Discogs is disabled")?
                    .search(&self.http, kind, q)
                    .await
            }
        }
    }

    pub(crate) async fn complete_album_search(
        &self,
        source: Catalog,
        q: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        self.complete_search(source, SearchKind::Album, q).await
    }

    pub async fn complete_track_search(
        &self,
        source: Catalog,
        title: &str,
        artist: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        let title = search_query(title)?;
        let artist = search_query(artist)?;
        if source == Catalog::Discogs {
            // Discogs artist filters can omit compilations. Use the track title and let the
            // caller verify the exact track artist in the returned editions.
            return self.complete_search(source, SearchKind::Track, title).await;
        }
        self.complete_search(source, SearchKind::Track, &format!("{artist} {title}"))
            .await
    }

    async fn complete_search(
        &self,
        source: Catalog,
        kind: SearchKind,
        q: &str,
    ) -> Result<Option<Vec<ReleaseSummary>>> {
        let q = search_query(q)?;
        match (source, kind) {
            (Catalog::Musicbrainz, _) => Ok(None),
            (Catalog::Qqmusic, SearchKind::Album) => {
                self.qqmusic.complete_album_search(&self.http, q).await
            }
            (Catalog::Qqmusic, SearchKind::Track) => {
                self.qqmusic.complete_track_search(&self.http, q).await
            }
            (Catalog::Netease, SearchKind::Album) => {
                self.netease.complete_album_search(&self.http, q).await
            }
            (Catalog::Netease, SearchKind::Track) => {
                self.netease.complete_track_search(&self.http, q).await
            }
            (Catalog::Kugou, SearchKind::Album) => {
                self.kugou.complete_album_search(&self.http, q).await
            }
            (Catalog::Kugou, SearchKind::Track) => {
                self.kugou.complete_track_search(&self.http, q).await
            }
            (Catalog::Migu, SearchKind::Album) => {
                self.migu.complete_album_search(&self.http, q).await
            }
            (Catalog::Migu, SearchKind::Track) => {
                self.migu.complete_track_search(&self.http, q).await
            }
            (Catalog::Kuwo, SearchKind::Album) => {
                self.kuwo.complete_album_search(&self.http, q).await
            }
            (Catalog::Kuwo, SearchKind::Track) => {
                self.kuwo.complete_track_search(&self.http, q).await
            }
            (Catalog::Discogs, _) => match &self.discogs {
                Some(discogs) => discogs.complete_search(&self.http, kind, q).await,
                None => Ok(None),
            },
        }
    }

    pub async fn release_detail(&self, source: Catalog, id: &str) -> Result<Option<ReleaseDetail>> {
        Ok(self
            .release_detail_with_ids(source, id)
            .await?
            .map(|(detail, _)| detail))
    }

    /// Keep provider-native song IDs parallel to the tracks. Only MusicBrainz
    /// identifiers are editable fields in the file.
    pub(crate) async fn release_detail_with_ids(
        &self,
        source: Catalog,
        id: &str,
    ) -> Result<Option<(ReleaseDetail, Vec<Option<String>>)>> {
        let detail = match source {
            Catalog::Musicbrainz => {
                let release_id = Uuid::parse_str(id).context("invalid MusicBrainz release ID")?;
                ensure!(!release_id.is_nil(), "invalid MusicBrainz release ID");
                self.musicbrainz_detail(release_id).await
            }
            Catalog::Qqmusic => return self.qqmusic.detail_with_ids(&self.http, id).await,
            Catalog::Netease => return self.netease.detail_with_ids(&self.http, id).await,
            Catalog::Kugou => return self.kugou.detail_with_ids(&self.http, id).await,
            Catalog::Migu => return self.migu.detail_with_ids(&self.http, id).await,
            Catalog::Kuwo => return self.kuwo.detail_with_ids(&self.http, id).await,
            Catalog::Discogs => {
                let release_id: u64 = id.parse().context("invalid Discogs release ID")?;
                ensure!(
                    release_id > 0 && id.bytes().all(|byte| byte.is_ascii_digit()),
                    "invalid Discogs release ID"
                );
                self.discogs
                    .as_ref()
                    .context("Discogs is disabled")?
                    .detail(&self.http, release_id)
                    .await
            }
        }?;
        Ok(detail.map(|detail| {
            let ids = detail
                .tracks
                .iter()
                .map(|row| row.recording_id.clone())
                .collect();
            (detail, ids)
        }))
    }

    pub(crate) async fn catalog_artwork(
        &self,
        source: Catalog,
        id: &str,
    ) -> Result<Option<Artwork>> {
        let (url, service, provider) = match source {
            Catalog::Qqmusic => {
                ensure!(
                    id.len() == 14 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()),
                    "invalid QQ Music album MID"
                );
                let mut url = self.qqmusic_cover_origin.clone();
                url.set_path(&format!("/music/photo_new/T002R500x500M000{id}.jpg"));
                (Some(url), Service::QqMusic, "QQ Music")
            }
            Catalog::Netease => (
                self.netease.cover_url(&self.http, id).await?,
                Service::Netease,
                "NetEase",
            ),
            Catalog::Kugou => (
                self.kugou.album_cover(&self.http, id).await?,
                Service::Kugou,
                "Kugou",
            ),
            Catalog::Migu => (
                self.migu.cover_url(&self.http, id).await?,
                Service::Migu,
                "Migu",
            ),
            Catalog::Kuwo => (
                self.kuwo.album_cover(&self.http, id).await?,
                Service::Kuwo,
                "Kuwo",
            ),
            _ => return Ok(None),
        };
        match url {
            Some(url) => self.fetch_artwork(url, service, provider).await,
            None => Ok(None),
        }
    }

    pub(crate) async fn catalog_lyrics(
        &self,
        source: Catalog,
        id: &str,
        selected: &EditableTags,
        expected_song: Option<&str>,
    ) -> Result<Option<String>> {
        match source {
            Catalog::Netease => {
                self.netease
                    .track_lyrics(&self.http, id, selected, expected_song)
                    .await
            }
            Catalog::Kugou => {
                self.kugou
                    .track_lyrics(&self.http, id, selected, expected_song)
                    .await
            }
            Catalog::Migu => {
                self.migu
                    .track_lyrics(&self.http, id, selected, expected_song)
                    .await
            }
            Catalog::Kuwo => {
                self.kuwo
                    .track_lyrics(&self.http, id, selected, expected_song)
                    .await
            }
            _ => Ok(None),
        }
    }
}

fn search_query(q: &str) -> Result<&str> {
    let q = q.trim();
    ensure!(
        !q.is_empty() && q.chars().count() <= MAX_QUERY_CHARS && !q.chars().any(char::is_control),
        "invalid release search query"
    );
    Ok(q)
}

pub(super) fn metadata_text(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= MAX_FIELD_BYTES && !value.contains('\0')).then_some(value)
}

pub(super) fn edition_values<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut distinct = Vec::new();
    let mut bytes = 0;
    for value in values.into_iter().filter_map(metadata_text) {
        if distinct.contains(&value) {
            continue;
        }
        bytes += value.len() + 2 * usize::from(!distinct.is_empty());
        if bytes > MAX_FIELD_BYTES || distinct.len() == 20 {
            break;
        }
        distinct.push(value);
    }
    (!distinct.is_empty()).then(|| distinct.join(", "))
}

#[cfg(test)]
mod tests;
