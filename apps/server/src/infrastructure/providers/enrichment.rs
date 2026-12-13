use crate::domain::{
    refinement::{Catalog, EditableTags},
    source_cache::MatchedSource,
    tagging::{TagField, TagValues, lyrics_have_body},
};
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
        matched: MatchedSource,
        track: EditableTags,
        fields: &[TagField],
        duration_ms: Option<u64>,
    ) -> TagLookup {
        let mut lookup = TagLookup {
            matched: Some(matched),
            values: TagValues {
                title: track.title.clone(),
                artist: track.artist.clone(),
                album: track.album.clone(),
                album_artist: track.album_artist.clone(),
                date: track.date.clone(),
                recording_id: track.recording_id.clone(),
                release_id: track.release_id.clone(),
                track: track.track,
                disc: track.disc,
                ..Default::default()
            },
            ..Default::default()
        };
        self.enrich(&mut lookup, Some(&track), fields, duration_ms)
            .await;
        lookup
    }

    pub(super) async fn enrich(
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
        let (artwork, lyrics) = tokio::join!(
            async {
                if !fields.contains(&TagField::Artwork) || source == Catalog::Discogs {
                    return Ok(None);
                }
                cache::artwork(&cover_key, async {
                    if source == Catalog::Musicbrainz {
                        self.artwork(Uuid::parse_str(id)?).await
                    } else {
                        self.catalog_artwork(source, id).await
                    }
                })
                .await
            },
            async {
                if !fields.contains(&TagField::Lyrics) {
                    return Ok(None);
                }
                if direct_lrc {
                    return cache::lyrics(lrc_key.as_deref(), self.lyrics(values, duration_ms))
                        .await;
                }
                let Some(track) = selected else {
                    return Ok(None);
                };
                let query = self.catalog_lyrics(source, id, track, song_id);
                cache::lyrics(song_key.as_deref(), query).await
            }
        );
        let cover_provider = if source == Catalog::Musicbrainz {
            "Cover Art Archive"
        } else {
            "catalog"
        };
        lookup.values.artwork = lookup.optional_asset(TagField::Artwork, cover_provider, artwork);
        if lookup.values.artwork.is_some() {
            lookup.assets.artwork = Some(cover_key);
        }
        let lyrics_provider = if direct_lrc { "LRCLIB" } else { "catalog" };
        lookup.values.lyrics = lookup
            .optional_asset(TagField::Lyrics, lyrics_provider, lyrics)
            .filter(|value| lyrics_have_body(value));
        if lookup.values.lyrics.is_some() {
            lookup.assets.lyrics = if direct_lrc { lrc_key } else { song_key };
        } else if !direct_lrc && fields.contains(&TagField::Lyrics) {
            let result =
                cache::lyrics(lrc_key.as_deref(), self.lyrics(&lookup.values, duration_ms)).await;
            lookup.values.lyrics = lookup.optional_asset(TagField::Lyrics, "LRCLIB", result);
            if lookup.values.lyrics.is_some() {
                lookup.assets.lyrics = lrc_key;
            }
        }
    }
}
