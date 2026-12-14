use std::collections::BTreeMap;

use anyhow::Result;

use super::{Application, Member, order::AlbumOrder, queue, root_key};
use crate::{
    application::tagging::lookup_failure,
    domain::{
        diagnostics::{LookupOutcome, SourceLookup},
        jobs::Job,
        matching::{Contributions, same_artist},
        organization::{ArchiveAlbum, ArchiveAlbumsOptions, ArchiveReleaseTrack, ReleaseIdentity},
        refinement::Catalog,
        source_cache::{Confidence, MatchedSource, SourceLink, compatible_dates},
        tagging::{MatchMode, TagField, TagValues},
    },
    infrastructure::providers::AlbumQuery,
};

/// Small per-album checkpoint for a dependency wait or a saturated provider.
/// A later inspection of different members must start matching from scratch.
#[derive(Clone)]
pub(super) struct LookupMemo {
    version: blake3::Hash,
    pending: Vec<TagField>,
    contributions: Contributions,
    pub values: TagValues,
    pub sources: Vec<SourceLookup>,
}

impl LookupMemo {
    pub fn relaxed(&self) -> bool {
        self.contributions.locked()
    }

    fn record(&mut self, order: &AlbumOrder, folder: &str, source: SourceLookup) {
        self.sources.push(source);
        order
            .lookup_memo
            .lock()
            .unwrap()
            .insert(folder.to_owned(), self.clone());
    }

    fn skip_remaining(&mut self, catalogs: &[Catalog], reason: &str) {
        for &catalog in &catalogs[self.sources.len()..] {
            self.sources.push(SourceLookup {
                catalog,
                confidence: None,
                outcome: LookupOutcome::NotQueried,
                fields: Vec::new(),
                field_providers: Default::default(),
                errors: Vec::new(),
                reason: Some(reason.into()),
                usage: Default::default(),
            });
        }
    }
}

pub(super) struct AlbumMembers<'a> {
    pub members: &'a [Member],
    pub tracks: &'a [ArchiveReleaseTrack],
    pub file_ids: &'a BTreeMap<String, Option<String>>,
    pub order: &'a AlbumOrder,
    pub prior: Option<&'a ReleaseIdentity>,
}

impl Application {
    pub(super) async fn lookup_album_info(
        &self,
        job: &Job,
        folder: &str,
        album: &ArchiveAlbum<'_>,
        selections: AlbumMembers<'_>,
        options: &ArchiveAlbumsOptions,
    ) -> Result<LookupMemo> {
        let AlbumMembers {
            members,
            tracks,
            file_ids,
            order,
            prior,
        } = selections;
        let known_date = prior.and_then(ReleaseIdentity::date);
        let known_artist = prior.and_then(ReleaseIdentity::naming_artist);
        let mut version = blake3::Hasher::new();
        serde_json::to_writer(&mut version, &(known_date, known_artist))?;
        for (member, track) in members.iter().zip(tracks) {
            serde_json::to_writer(
                &mut version,
                &(
                    &member.path,
                    &member.version,
                    file_ids.get(&member.path),
                    track.slot,
                ),
            )?;
        }
        let version = version.finalize();
        let mut result = order
            .lookup_memo
            .lock()
            .unwrap()
            .get(folder)
            .filter(|memo| memo.version == version)
            .cloned()
            .unwrap_or_else(|| {
                let mut pending = Vec::new();
                if options.directory_template.contains("{album_artist}") && album.artist.is_none() {
                    pending.push(TagField::AlbumArtist);
                }
                if options.directory_template.contains("{date}") && album.date.is_none() {
                    pending.push(TagField::Date);
                }
                LookupMemo {
                    version,
                    pending,
                    contributions: Contributions::default(),
                    values: TagValues::default(),
                    sources: Vec::new(),
                }
            });
        if !options.lookup_enabled() || result.pending.is_empty() {
            let reason = if !options.lookup_release_date {
                "album_lookup_disabled"
            } else if result.sources.is_empty() {
                "album_info_complete"
            } else {
                "fields_filled_by_previous_sources"
            };
            result.skip_remaining(&options.catalogs, reason);
            return Ok(result);
        }
        let media = members
            .iter()
            .map(|member| {
                let media = &member.media;
                crate::domain::media::Media {
                    title: media.title.clone(),
                    artist: media.artist.clone(),
                    track: media.track,
                    disc: media.disc,
                    ..Default::default()
                }
            })
            .collect::<Vec<_>>();
        let files = file_ids.values().flatten().cloned().collect::<Vec<_>>();
        let root = root_key(&self.root)?;
        let telemetry = self.telemetry.track(&job.id, folder);
        for &catalog in options.catalogs.iter().skip(result.sources.len()) {
            queue::check_cancelled()?;
            if result.relaxed() || result.pending.is_empty() {
                let reason = if result.pending.is_empty() {
                    "fields_filled_by_previous_sources"
                } else {
                    "relaxed_release_locked"
                };
                result.skip_remaining(&options.catalogs, reason);
                break;
            }
            let links = self
                .store
                .source_links_for_files(&root, &files, catalog)
                .await?;
            let mut hints = AlbumHints::default();
            for (member, track) in members.iter().zip(tracks) {
                let native_id = (catalog == Catalog::Musicbrainz)
                    .then(|| track.release_id().map(|id| id.to_string()))
                    .flatten();
                let known = file_ids
                    .get(&member.path)
                    .and_then(Option::as_ref)
                    .and_then(|id| links.get(id))
                    .map_or(&[][..], Vec::as_slice);
                hints.add(member, native_id, track.slot, known);
            }
            let verified = hints.unanimous(members.len());
            let native_release = catalog == Catalog::Musicbrainz
                && verified.is_some_and(|(id, confidence)| {
                    confidence != Confidence::Relaxed
                        && tracks.iter().all(|track| {
                            track
                                .release_id()
                                .is_some_and(|native| native.to_string() == id)
                        })
                });
            let query = self.providers.lookup_scope(
                options.prefer_cache,
                self.providers.album_info(
                    catalog,
                    AlbumQuery {
                        title: album.title,
                        artist: album.artist,
                        date: album.date.or(known_date),
                        tracks: &media,
                        verified,
                        native_release,
                        hints: &hints.ids,
                        mode: options.match_mode,
                    },
                ),
            );
            let (response, usage) =
                queue::interruptible(order.lookup(telemetry.scope(Box::pin(query)))).await??;
            let mut source = SourceLookup {
                catalog,
                confidence: None,
                outcome: LookupOutcome::NoData,
                fields: Vec::new(),
                field_providers: Default::default(),
                errors: Vec::new(),
                reason: None,
                usage,
            };
            match response {
                Ok(Ok(matched)) => {
                    queue::check_cancelled()?;
                    source.confidence = Some(matched.confidence);
                    // A refresh can improve the precision of a known edition,
                    // but cannot splice a different reissue into its folder.
                    if !compatible_dates(known_date, matched.date.as_deref())
                        || known_artist
                            .zip(matched.artist.as_deref())
                            .is_some_and(|(a, b)| !same_artist(a, b, MatchMode::Strict))
                    {
                        source.outcome = LookupOutcome::NoMatch;
                        source.reason = Some("different_release".into());
                        result.record(order, folder, source);
                        continue;
                    }
                    let relaxed = matched.confidence == Confidence::Relaxed;
                    let candidate = TagValues {
                        album: Some(matched.title),
                        album_artist: matched
                            .artist
                            .filter(|_| !relaxed || known_artist.is_none()),
                        date: matched.date.filter(|date| {
                            known_date.is_none_or(|prior| !relaxed && date.len() >= prior.len())
                        }),
                        ..Default::default()
                    };
                    match result.contributions.take_fields(
                        matched.confidence,
                        candidate,
                        matched.table,
                        &mut result.values,
                        &mut result.pending,
                    ) {
                        Ok(fields) => {
                            if !fields.is_empty() {
                                source.outcome = LookupOutcome::Found;
                            }
                            source.fields = fields;
                        }
                        Err(reason) => {
                            source.outcome = LookupOutcome::NoMatch;
                            source.reason = Some(reason.into());
                            result.record(order, folder, source);
                            continue;
                        }
                    }
                    let link = MatchedSource {
                        catalog,
                        album_id: matched.album_id,
                        track_id: None,
                        confidence: matched.confidence,
                    };
                    let unconfirmed = matched
                        .matched_tracks
                        .into_iter()
                        .filter_map(|index| {
                            let member = &members[index];
                            let id = file_ids.get(&member.path)?.as_deref()?;
                            let version = member.version.as_ref()?;
                            (tracks[index].slot == 0
                                && !links.get(id).is_some_and(|known| {
                                    known.iter().any(|prior| {
                                        prior.slot == 0
                                            && prior.matched.album_id == link.album_id
                                            && prior.album_current(&member.media)
                                            && (prior.matched.confidence != Confidence::Relaxed
                                                || link.confidence == Confidence::Relaxed)
                                    })
                                }))
                            .then_some((member, id, version))
                        })
                        .collect::<Vec<_>>();
                    if !unconfirmed.is_empty() {
                        Box::pin(self.remember_album_members(members, unconfirmed, &link)).await?;
                    }
                }
                Ok(Err(reason)) => {
                    source.outcome = LookupOutcome::NoMatch;
                    source.reason = Some(reason.into());
                }
                Err(error) => {
                    let field = match result.pending.as_slice() {
                        [field] => Some(*field),
                        _ => None,
                    };
                    let (detail, reason) = lookup_failure(job, folder, catalog, field, &error);
                    source.outcome = LookupOutcome::Failed;
                    source.reason = Some(reason.into());
                    source.errors.push(detail);
                }
            }
            result.record(order, folder, source);
        }
        Ok(result)
    }

    async fn remember_album_members(
        &self,
        members: &[Member],
        unconfirmed: Vec<(&Member, &str, &super::MemberVersion)>,
        link: &MatchedSource,
    ) -> Result<()> {
        // The provider may have waited for a cooldown. Recheck the same
        // rooted observations before recording the resulting relationship.
        if Member::changed_source(self, members).await?.is_none() {
            for (member, id, version) in unconfirmed {
                queue::check_cancelled()?;
                self.remember_links(
                    id,
                    &version.physical_identity,
                    &member.media,
                    std::slice::from_ref(link),
                )
                .await;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct AlbumHints {
    ids: BTreeMap<String, bool>,
    verified: BTreeMap<String, (usize, Confidence)>,
}

impl AlbumHints {
    fn add(
        &mut self,
        member: &Member,
        native_id: Option<String>,
        slot: usize,
        links: &[SourceLink],
    ) {
        let saved = links.iter().find(|link| link.slot as usize == slot);
        if let Some(link) = saved {
            self.ids.insert(link.matched.album_id.clone(), true);
            if link.album_current(&member.media) {
                self.confirm(&link.matched.album_id, link.matched.confidence);
            }
            // Never count the same member twice, or let a written MBID bless
            // its own stale or relaxed association.
            if link.matched.confidence == Confidence::Manual
                || native_id.as_ref() == Some(&link.matched.album_id)
            {
                return;
            }
        }
        if let Some(id) = native_id {
            self.ids.entry(id.clone()).or_insert(false);
            self.confirm(&id, Confidence::Strict);
        }
    }

    fn confirm(&mut self, id: &str, confidence: Confidence) {
        let (count, level) = self.verified.entry(id.into()).or_insert((0, confidence));
        *count += 1;
        *level = match (*level, confidence) {
            (Confidence::Relaxed, _) | (_, Confidence::Relaxed) => Confidence::Relaxed,
            (Confidence::Manual, Confidence::Manual) => Confidence::Manual,
            _ => Confidence::Strict,
        };
    }

    fn unanimous(&self, members: usize) -> Option<(&str, Confidence)> {
        let (id, &(count, confidence)) = self.verified.first_key_value()?;
        (self.ids.len() == 1 && count == members).then_some((id, confidence))
    }
}
