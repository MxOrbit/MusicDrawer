pub mod acoustid;
mod cache;
use crate::domain::{
    matching::{Contributions, TrackTable},
    source_cache::AssetKeys,
};
pub(crate) use cache::association_used;
mod catalog;
pub(crate) use catalog::{AlbumMatch, AlbumQuery};
mod discogs;
mod enrichment;
mod http;
mod kugou;
mod kuwo;
mod lyrics;
mod migu;
mod musicbrainz;
mod netease;
mod qqmusic;

use anyhow::{Context, Result};
use reqwest::Url;
use serde::Deserialize;
use uuid::Uuid;

#[cfg(test)]
use crate::domain::tagging::SearchHints;
use crate::domain::tagging::{
    Artwork, MatchCriteria, MatchMode, TagField, TagValues, lyrics_have_body,
};

use self::http::{Http, Service, endpoint};
pub(crate) use self::http::{ProviderBackoff, ProviderCooldown, ProviderRequestError};
pub use self::kugou::DEFAULT_KUGOU;
pub use self::kuwo::DEFAULT_KUWO;
pub use self::migu::DEFAULT_MIGU;
pub use self::netease::DEFAULT_NETEASE as NETEASE;
pub use self::qqmusic::DEFAULT_QQMUSIC;

pub const DEFAULT_MUSICBRAINZ: &str = "https://musicbrainz.org";
pub const DEFAULT_COVER_ART: &str = "https://coverartarchive.org";
pub const DEFAULT_LRCLIB: &str = "https://lrclib.net";
pub const DEFAULT_DISCOGS: &str = "https://api.discogs.com";
pub const DEFAULT_ACOUSTID: &str = "https://api.acoustid.org";

const ART_BYTES: usize = 5 * 1024 * 1024;
const LYRICS_BYTES: usize = 256 * 1024;
const QQMUSIC_COVER_ORIGIN: &str = "https://y.gtimg.cn";

#[derive(Clone)]
pub struct Providers {
    http: Http,
    cache: Option<cache::Cache>,
    cache_ttl_days: u64,
    musicbrainz: Url,
    cover_art: Url,
    lrclib: Url,
    discogs: Option<discogs::Discogs>,
    qqmusic: qqmusic::QqMusic,
    qqmusic_cover_origin: Url,
    netease: netease::NetEase,
    kugou: kugou::Kugou,
    migu: migu::Migu,
    kuwo: kuwo::Kuwo,
    pub(crate) acoustid: Option<acoustid::AcoustId>,
}

#[derive(Debug, Default)]
pub(crate) struct TagLookup {
    pub values: TagValues,
    pub table: Option<TrackTable>,
    pub matched: Option<crate::domain::source_cache::MatchedSource>,
    pub assets: AssetKeys,
    pub field_providers: std::collections::BTreeMap<String, crate::domain::stats::Provider>,
    pub asset_errors: Vec<(TagField, anyhow::Error)>,
}

impl TagLookup {
    pub(crate) fn optional_asset<T>(
        &mut self,
        field: TagField,
        provider: &str,
        result: Result<Option<T>>,
    ) -> Option<T> {
        match result {
            Ok(value) => value,
            Err(error) => {
                self.asset_errors.push((
                    field,
                    error.context(format!("{provider} {} lookup failed", field.as_str())),
                ));
                None
            }
        }
    }
}

impl Providers {
    pub(crate) fn use_cooldown_store(&mut self, store: crate::infrastructure::storage::Store) {
        self.http.use_cooldown_store(store);
        if let Some(acoustid) = &mut self.acoustid {
            acoustid.use_http(self.http.clone());
        }
    }

    pub fn new() -> Result<Self> {
        Self::with_endpoints(DEFAULT_MUSICBRAINZ, DEFAULT_COVER_ART, DEFAULT_LRCLIB)
    }

    /// Accepts service origins. The application determines which origins operators may override.
    pub fn with_endpoints(musicbrainz: &str, cover_art: &str, lrclib: &str) -> Result<Self> {
        Ok(Self {
            http: Http::new()?,
            cache: None,
            cache_ttl_days: 30,
            musicbrainz: endpoint(musicbrainz).context("invalid MusicBrainz origin")?,
            cover_art: endpoint(cover_art).context("invalid Cover Art Archive origin")?,
            lrclib: endpoint(lrclib).context("invalid LRCLIB origin")?,
            discogs: None,
            qqmusic: qqmusic::QqMusic::new(DEFAULT_QQMUSIC)?,
            qqmusic_cover_origin: endpoint(QQMUSIC_COVER_ORIGIN)?,
            netease: netease::NetEase::new(NETEASE)?,
            kugou: kugou::Kugou::new(DEFAULT_KUGOU)?,
            migu: migu::Migu::new(DEFAULT_MIGU)?,
            kuwo: kuwo::Kuwo::new(DEFAULT_KUWO)?,
            acoustid: None,
        })
    }

    pub fn with_discogs(mut self, base: &str, token: String) -> Result<Self> {
        self.discogs = Some(discogs::Discogs::new(base, token)?);
        Ok(self)
    }

    pub fn with_acoustid(
        mut self,
        base: &str,
        client_key: String,
        user_key: String,
    ) -> Result<Self> {
        self.acoustid = Some(acoustid::AcoustId::new(base, client_key, user_key)?);
        Ok(self)
    }

    pub fn with_qqmusic(mut self, base: &str) -> Result<Self> {
        self.qqmusic = qqmusic::QqMusic::new(base)?;
        let origin = endpoint(base)?;
        self.qqmusic_cover_origin = if origin == endpoint(DEFAULT_QQMUSIC)? {
            endpoint(QQMUSIC_COVER_ORIGIN)?
        } else {
            origin
        };
        Ok(self)
    }

    pub fn with_netease(mut self, base: &str) -> Result<Self> {
        self.netease = netease::NetEase::new(base)?;
        Ok(self)
    }

    pub fn with_kugou(mut self, base: &str) -> Result<Self> {
        self.kugou = kugou::Kugou::new(base)?;
        Ok(self)
    }

    pub fn with_migu(mut self, base: &str) -> Result<Self> {
        self.migu = migu::Migu::new(base)?;
        Ok(self)
    }

    pub fn with_kuwo(mut self, base: &str) -> Result<Self> {
        self.kuwo = kuwo::Kuwo::new(base)?;
        Ok(self)
    }

    #[cfg(test)]
    pub(crate) async fn lookup_fields(
        &self,
        hints: &SearchHints,
        mode: MatchMode,
        fields: &[TagField],
    ) -> Result<Result<TagLookup, &'static str>> {
        self.lookup_recording(
            MatchCriteria::new(hints, mode),
            fields,
            &Contributions::default(),
            |_| {},
        )
        .await
    }

    pub(crate) async fn lookup_recording(
        &self,
        criteria: Result<MatchCriteria<'_>, &'static str>,
        fields: &[TagField],
        prior: &Contributions,
        confirmed: impl FnOnce(String),
    ) -> Result<Result<TagLookup, &'static str>> {
        let criteria = match criteria {
            Ok(criteria) => criteria,
            Err(reason) => return Ok(Err(reason)),
        };
        let track = match self.musicbrainz_match(&criteria).await? {
            Ok(track) => track,
            Err(reason) => return Ok(Err(reason)),
        };

        let duration_ms = criteria.duration_ms.or(track.duration_ms);
        let matched = crate::domain::source_cache::MatchedSource {
            catalog: crate::domain::refinement::Catalog::Musicbrainz,
            album_id: track.release_id.to_string(),
            track_id: track.tags.recording_id.clone(),
            confidence: track.grade.confidence(),
        };
        if let Err(reason) = prior
            .check(matched.confidence, &track.tags)
            .and_then(|()| prior.check_table(track.table.as_ref()))
        {
            return Ok(Err(reason));
        }
        let mut lookup = TagLookup {
            values: track.tags,
            table: track.table,
            matched: Some(matched),
            ..Default::default()
        };
        confirmed(track.release_id.to_string());
        self.enrich(&mut lookup, None, fields, duration_ms).await;
        Ok(Ok(lookup))
    }

    pub(crate) async fn artwork(&self, release_id: Uuid) -> Result<Option<Artwork>> {
        let url = self
            .cover_art
            .join(&format!("/release/{release_id}/front-500"))?;
        self.fetch_artwork(url, Service::CoverArt, "Cover Art Archive")
            .await
    }

    async fn fetch_artwork(
        &self,
        url: Url,
        service: Service<'_>,
        provider: &str,
    ) -> Result<Option<Artwork>> {
        let Some(data) = self.http.get(url, ART_BYTES, service).await? else {
            return Ok(None);
        };
        let mime = if data.starts_with(&[0xff, 0xd8, 0xff]) {
            "image/jpeg"
        } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else {
            anyhow::bail!("{provider} returned an unsupported image");
        };
        Ok(Some(Artwork {
            mime: mime.to_owned(),
            data,
        }))
    }

    pub(crate) async fn lyrics(
        &self,
        tags: &TagValues,
        duration_ms: Option<u64>,
    ) -> Result<Option<String>> {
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
        if lyrics.instrumental {
            return Ok(None);
        }
        for (reported, requested) in [
            (lyrics.track_name.as_deref(), title),
            (lyrics.artist_name.as_deref(), artist),
            (lyrics.album_name.as_deref(), album),
        ] {
            if reported
                .and_then(crate::domain::tagging::text)
                .is_some_and(|name| !MatchMode::Strict.same_text(name, requested))
            {
                anyhow::bail!("LRCLIB returned lyrics for a different track");
            }
        }
        if lyrics
            .duration
            .is_some_and(|actual| (actual - duration_ms as f64 / 1000.0).abs() > 2.0)
        {
            anyhow::bail!("LRCLIB returned lyrics for a different track duration");
        }
        Ok(lyrics
            .synced_lyrics
            .as_deref()
            .filter(|value| lyrics_have_body(value))
            .or_else(|| {
                lyrics
                    .plain_lyrics
                    .as_deref()
                    .filter(|value| lyrics_have_body(value))
            })
            .map(|value| value.trim().to_owned()))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lyrics {
    id: Option<u64>,
    #[serde(default)]
    instrumental: bool,
    track_name: Option<String>,
    artist_name: Option<String>,
    album_name: Option<String>,
    duration: Option<f64>,
    synced_lyrics: Option<String>,
    plain_lyrics: Option<String>,
}

#[cfg(test)]
mod tests;
