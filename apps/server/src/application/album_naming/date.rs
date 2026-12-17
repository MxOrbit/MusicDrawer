use std::collections::BTreeMap;

use anyhow::Result;

use super::retry::{LookupVerdict, SourceQuery};
use super::{Application, Member, queue, root_key};
use crate::{
    domain::{
        diagnostics::{LookupError, LookupOutcome, SourceLookup},
        jobs::Job,
        matching::{Contributions, same_artist},
        organization::{
            AlbumRule, ArchiveAlbum, ArchiveReleaseTrack, MetadataPreference, ReleaseIdentity,
        },
        refinement::Catalog,
        source_cache::{Confidence, MatchedSource, SourceLink, compatible_dates},
        tagging::{MatchMode, TagField, TagValues},
    },
    infrastructure::providers::AlbumQuery,
};

pub(super) struct LookupMemo {
    pending: Vec<TagField>,
    contributions: Contributions,
    pub values: TagValues,
    pub sources: Vec<SourceLookup>,
    pub disc_source: Option<usize>,
}

impl LookupMemo {
    pub fn relaxed(&self) -> bool {
        self.contributions.locked()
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
    pub prior: Option<&'a ReleaseIdentity>,
    pub version: &'a str,
}

struct AlbumAssociation<'a> {
    member: &'a Member,
    file_id: &'a str,
    version: &'a super::MemberVersion,
    link: SourceLink,
}

impl<'a> AlbumAssociation<'a> {
    fn confirmed(
        member: &'a Member,
        file_id: &'a str,
        slot: usize,
        matched: &MatchedSource,
        saved: &[SourceLink],
    ) -> Option<Self> {
        let version = member.version.as_ref()?;
        let slot = u32::try_from(slot).ok()?;
        let prior = saved
            .iter()
            .find(|prior| prior.matched.album_id == matched.album_id);
        if prior.is_some_and(|prior| {
            prior.slot != slot
                || prior.album_current(&member.media)
                    && (prior.matched.confidence != Confidence::Relaxed
                        || matched.confidence == Confidence::Relaxed)
        }) {
            return None;
        }
        let mut link = SourceLink::confirmed(matched.clone(), &member.media, prior, &member.media);
        if link.slot != 0 && link.slot != slot {
            return None;
        }
        link.slot = slot;
        Some(Self {
            member,
            file_id,
            version,
            link,
        })
    }
}

impl Application {
    pub(super) async fn lookup_album_info<'a>(
        &self,
        job: &Job,
        folder: &str,
        album: &ArchiveAlbum<'_>,
        selections: AlbumMembers<'a>,
        rule: &AlbumRule,
        template: &str,
    ) -> Result<LookupMemo> {
        let AlbumMembers {
            members,
            tracks,
            file_ids,
            prior,
            version,
        } = selections;
        let known_date = prior.and_then(ReleaseIdentity::date);
        let known_artist = prior.and_then(ReleaseIdentity::naming_artist);
        let online = rule.unify_album_metadata
            && rule.album_metadata_preference == MetadataPreference::Online;
        let mut pending = Vec::new();
        if online {
            pending.push(TagField::Album);
        }
        if online || template.contains("{album_artist}") && album.artist.is_none() {
            pending.push(TagField::AlbumArtist);
        }
        if online || template.contains("{date}") && album.date.is_none() {
            pending.push(TagField::Date);
        }
        if online && rule.catalogs.contains(&Catalog::Musicbrainz) {
            pending.push(TagField::ReleaseId);
        }
        let mut result = LookupMemo {
            pending,
            contributions: Contributions::default(),
            values: TagValues::default(),
            sources: Vec::new(),
            disc_source: None,
        };
        if !rule.lookup_enabled() || result.pending.is_empty() {
            let reason = if !rule.lookup_enabled() {
                "album_lookup_disabled"
            } else {
                "album_info_complete"
            };
            result.skip_remaining(&rule.catalogs, reason);
            return Ok(result);
        }
        let media = members
            .iter()
            .zip(tracks)
            .map(|(member, track)| {
                let media = &member.media;
                crate::domain::media::Media {
                    title: media.title.clone(),
                    artist: media.artist.clone(),
                    track: track.track(),
                    disc: track.disc(),
                    ..Default::default()
                }
            })
            .collect::<Vec<_>>();
        let files = file_ids.values().flatten().cloned().collect::<Vec<_>>();
        let root = root_key(&self.root)?;
        for &catalog in &rule.catalogs {
            queue::check_cancelled()?;
            if result.relaxed() || result.pending.is_empty() {
                let reason = if result.pending.is_empty() {
                    "fields_filled_by_previous_sources"
                } else {
                    "relaxed_release_locked"
                };
                result.skip_remaining(&rule.catalogs, reason);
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
            let pending_field = match result.pending.as_slice() {
                [field] => Some(*field),
                _ => None,
            };
            let query = SourceQuery {
                version,
                members,
                path: folder,
                pending_field,
                catalog,
                prefer_cache: rule.prefer_cache,
                album: AlbumQuery {
                    title: album.title,
                    artist: album.artist,
                    date: album.date.or(known_date),
                    tracks: &media,
                    verified,
                    native_release,
                    hints: &hints.ids,
                    mode: if online {
                        MatchMode::Strict
                    } else {
                        rule.match_mode
                    },
                },
            };
            let (response, usage) = Box::pin(self.lookup_album_source(job, query)).await?;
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
                LookupVerdict::Matched(matched) => {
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
                        result.sources.push(source);
                        continue;
                    }
                    let relaxed = matched.confidence == Confidence::Relaxed;
                    if online && relaxed {
                        source.outcome = LookupOutcome::NoMatch;
                        source.reason = Some("strict_match_required".into());
                        result.sources.push(source);
                        continue;
                    }
                    let multi_disc = matched.multi_disc
                        && compatible_dates(album.date, matched.date.as_deref())
                        && album.artist.zip(matched.artist.as_deref()).is_none_or(
                            |(local, remote)| same_artist(local, remote, MatchMode::Strict),
                        );
                    let table = matched.table();
                    let candidate = TagValues {
                        album: Some(matched.title),
                        album_artist: matched
                            .artist
                            .filter(|_| !relaxed || known_artist.is_none()),
                        date: matched.date.filter(|date| {
                            known_date.is_none_or(|prior| !relaxed && date.len() >= prior.len())
                        }),
                        release_id: (online && catalog == Catalog::Musicbrainz)
                            .then(|| uuid::Uuid::parse_str(&matched.album_id).ok())
                            .flatten()
                            .filter(|id| !id.is_nil())
                            .map(|id| id.to_string()),
                        ..Default::default()
                    };
                    match result.contributions.take_fields(
                        matched.confidence,
                        candidate,
                        table,
                        &mut result.values,
                        &mut result.pending,
                    ) {
                        Ok(fields) => {
                            if !fields.is_empty() {
                                source.outcome = LookupOutcome::Found;
                                result.disc_source = multi_disc.then_some(result.sources.len());
                            } else if multi_disc
                                && result.values.date.is_none()
                                && result.values.album_artist.is_none()
                            {
                                result.disc_source.get_or_insert(result.sources.len());
                            }
                            source.fields = fields;
                        }
                        Err(reason) => {
                            source.outcome = LookupOutcome::NoMatch;
                            source.reason = Some(reason.into());
                            result.sources.push(source);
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
                            let slot = tracks[index].slot();
                            let saved = links.get(id).map_or(&[][..], Vec::as_slice);
                            AlbumAssociation::confirmed(member, id, slot, &link, saved)
                        })
                        .collect::<Vec<_>>();
                    if !unconfirmed.is_empty() {
                        Box::pin(self.remember_album_members(members, unconfirmed)).await?;
                    }
                }
                LookupVerdict::Rejected(reason) => {
                    source.outcome = LookupOutcome::NoMatch;
                    source.reason = Some(reason);
                }
                LookupVerdict::Failed { reason, message } => {
                    source.outcome = LookupOutcome::Failed;
                    source.reason = Some(reason);
                    source.errors.push(LookupError {
                        field: pending_field,
                        message,
                    });
                }
            }
            result.sources.push(source);
        }
        Ok(result)
    }

    async fn remember_album_members(
        &self,
        members: &[Member],
        unconfirmed: Vec<AlbumAssociation<'_>>,
    ) -> Result<()> {
        // The provider may have waited for a cooldown. Recheck the same
        // rooted observations before recording the resulting relationship.
        if Member::changed_source(self, members).await?.is_none() {
            let root = self.inventory_root_key()?;
            for association in unconfirmed {
                queue::check_cancelled()?;
                let id = association.file_id;
                let save = async {
                    if let Some(input) = self.store.inventory_input(root, id).await?
                        && input.path == association.member.path
                        && input.file.identity == association.version.physical_identity
                        && input.file.version == association.version.version
                    {
                        self.store
                            .save_source_link(root, &input.file, &association.link)
                            .await?;
                    }
                    anyhow::Ok(())
                };
                if let Err(error) = save.await {
                    tracing::warn!(%error, %id, "could not save confirmed album match");
                }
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
