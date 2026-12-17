use crate::{
    application::telemetry::HttpBranch,
    domain::{
        matching::{Candidate, Contributions},
        refinement::{Catalog, EditableTags},
        stats::Provider,
        tagging::{TagField, TagValues, lyrics_have_body},
    },
};
use futures_util::future::BoxFuture;
use uuid::Uuid;

use super::{Providers, TagLookup, cache};

impl Providers {
    fn asset_origin(&self, catalog: Catalog) -> &str {
        match catalog {
            Catalog::Musicbrainz => self.cover_art.as_str(),
            Catalog::Qqmusic => self.qqmusic.origin(),
            Catalog::Netease => self.netease.origin(),
            Catalog::Kugou => self.kugou.origin(),
            Catalog::Migu => self.migu.origin(),
            Catalog::Kuwo => self.kuwo.origin(),
            Catalog::Discogs => "",
        }
    }

    pub(crate) async fn enrich_track(
        &self,
        candidate: Candidate,
        fields: &[TagField],
        duration_ms: Option<u64>,
        prior: &Contributions,
        confirmed: impl FnOnce(&str),
    ) -> Result<TagLookup, &'static str> {
        let Candidate {
            matched,
            track,
            table,
        } = candidate;
        let values = TagValues::from(&track);
        prior.check(matched.confidence, &values)?;
        prior.check_table(table.as_ref())?;
        confirmed(&matched.album_id);
        let mut lookup = TagLookup {
            matched: Some(matched),
            values,
            table,
            ..Default::default()
        };
        self.enrich(&mut lookup, Some(&track), fields, duration_ms)
            .await;
        Ok(lookup)
    }

    // The parallel asset futures belong to the enrichment phase, separate
    // from the serial recording lookup that decides whether to enter it.
    pub(super) fn enrich<'a>(
        &'a self,
        lookup: &'a mut TagLookup,
        selected: Option<&'a EditableTags>,
        fields: &'a [TagField],
        duration_ms: Option<u64>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.enrich_assets(lookup, selected, fields, duration_ms))
    }

    async fn enrich_assets(
        &self,
        lookup: &mut TagLookup,
        selected: Option<&EditableTags>,
        fields: &[TagField],
        duration_ms: Option<u64>,
    ) {
        let Some(matched) = &lookup.matched else {
            return;
        };
        let source = matched.catalog;
        let catalog_provider = cache::catalog_provider(source);
        let artwork_provider = if source == Catalog::Musicbrainz {
            Provider::CoverArt
        } else {
            catalog_provider
        };
        let id = matched.album_id.as_str();
        let origin = self.asset_origin(source);
        let cover_key = cache::key(&("album.cover", source, origin, id));
        let song_id = matched
            .track_id
            .as_deref()
            .filter(|song| !song.starts_with("position:"));
        let song_key = song_id.map(|song| cache::key(&("track.lyrics", source, origin, id, song)));
        // LRCLIB receives descriptive fields, but two distinct recordings
        // can have exactly the same title, artists, album and duration.
        let values = &lookup.values;
        let lrc_key = song_id.map(|song| {
            cache::key(&(
                "lrclib.track",
                self.lrclib.as_str(),
                source,
                origin,
                id,
                song,
                &values.title,
                &values.artist,
                &values.album,
                duration_ms,
            ))
        });
        let direct_lrc = matches!(
            source,
            Catalog::Musicbrainz | Catalog::Discogs | Catalog::Qqmusic
        );
        let artwork_branch = HttpBranch::start();
        let lyrics_branch = HttpBranch::start();
        let (artwork, lyrics) = tokio::join!(
            async {
                let _branch = artwork_branch;
                if !fields.contains(&TagField::Artwork) || source == Catalog::Discogs {
                    return Ok(None);
                }
                cache::artwork(artwork_provider, &cover_key, async {
                    if source == Catalog::Musicbrainz {
                        self.artwork(Uuid::parse_str(id)?).await
                    } else {
                        self.catalog_artwork(source, id).await
                    }
                })
                .await
            },
            async {
                let _branch = lyrics_branch;
                if !fields.contains(&TagField::Lyrics) {
                    return Ok(None);
                }
                if direct_lrc {
                    return cache::lyrics(
                        Provider::Lrclib,
                        lrc_key.as_deref(),
                        self.lyrics(values, duration_ms),
                    )
                    .await;
                }
                let Some(track) = selected else {
                    return Ok(None);
                };
                let query = self.catalog_lyrics(source, id, track, song_id);
                cache::lyrics(catalog_provider, song_key.as_deref(), query).await
            },
        );
        let cover_provider = if source == Catalog::Musicbrainz {
            "Cover Art Archive"
        } else {
            "catalog"
        };
        lookup.values.artwork = lookup.optional_asset(TagField::Artwork, cover_provider, artwork);
        if lookup.values.artwork.is_some() {
            lookup.assets.artwork = Some(cover_key);
            if artwork_provider != catalog_provider {
                lookup
                    .field_providers
                    .insert(TagField::Artwork.as_str().into(), artwork_provider);
            }
        }
        let mut from_lrclib = direct_lrc;
        let lyrics_provider = if direct_lrc { "LRCLIB" } else { "catalog" };
        lookup.values.lyrics = lookup
            .optional_asset(TagField::Lyrics, lyrics_provider, lyrics)
            .filter(|value| lyrics_have_body(value));
        if lookup.values.lyrics.is_some() {
            lookup.assets.lyrics = if direct_lrc { lrc_key } else { song_key };
        } else if !direct_lrc && fields.contains(&TagField::Lyrics) {
            from_lrclib = true;
            let result = cache::lyrics(
                Provider::Lrclib,
                lrc_key.as_deref(),
                self.lyrics(&lookup.values, duration_ms),
            )
            .await;
            lookup.values.lyrics = lookup.optional_asset(TagField::Lyrics, "LRCLIB", result);
            if lookup.values.lyrics.is_some() {
                lookup.assets.lyrics = lrc_key;
            }
        }
        if lookup.values.lyrics.is_some() && from_lrclib {
            lookup
                .field_providers
                .insert(TagField::Lyrics.as_str().into(), Provider::Lrclib);
        }
    }
}
