use std::collections::BTreeMap;

use anyhow::Result;
use tokio::task::spawn_blocking;

use super::{Application, Member, queue, root_key};
use crate::{
    application::tagging::lookup_failure,
    domain::{
        diagnostics::{LookupOutcome, SourceLookup},
        jobs::Job,
        organization::{
            ArchiveAlbum, ArchiveAlbumsOptions, ArchiveReleaseTrack, release_identities,
        },
        refinement::Catalog,
        source_cache::{Confidence, MatchedSource, SourceLink},
        tagging::TagField,
    },
    infrastructure::discovery,
};

#[derive(Default)]
pub(super) struct DateLookup {
    pub date: Option<String>,
    pub sources: Vec<SourceLookup>,
}

pub(super) struct AlbumMembers<'a> {
    pub members: &'a [Member],
    pub tracks: &'a [ArchiveReleaseTrack],
    pub file_ids: &'a BTreeMap<String, Option<String>>,
}

impl Application {
    pub(super) async fn lookup_album_date(
        &self,
        job: &Job,
        folder: &str,
        album: &ArchiveAlbum<'_>,
        selections: AlbumMembers<'_>,
        options: &ArchiveAlbumsOptions,
    ) -> Result<DateLookup> {
        let AlbumMembers {
            members,
            tracks,
            file_ids,
        } = selections;
        let media = members
            .iter()
            .map(|member| member.media.clone())
            .collect::<Vec<_>>();
        let files = file_ids.values().flatten().cloned().collect::<Vec<_>>();
        let primary = members
            .iter()
            .zip(tracks)
            .map(|(member, track)| primary_slot(member, track))
            .collect::<Vec<_>>();
        let root = root_key(&self.root)?;
        let telemetry = self.telemetry.track(&job.id, folder);
        let mut result = DateLookup::default();
        for &catalog in &options.catalogs {
            queue::check_cancelled()?;
            let links = self
                .store
                .source_links_for_files(&root, &files, catalog)
                .await?;
            let mut hints = BTreeMap::new();
            let mut verified = BTreeMap::<String, usize>::new();
            for ((member, track), &primary) in members.iter().zip(tracks).zip(&primary) {
                let native_id = (catalog == Catalog::Musicbrainz)
                    .then(|| track.release_id().map(|id| id.to_string()))
                    .flatten();
                let known = file_ids
                    .get(&member.path)
                    .and_then(Option::as_ref)
                    .and_then(|id| links.get(id))
                    .map_or(&[][..], Vec::as_slice);
                add_member_hints(&mut hints, &mut verified, member, native_id, primary, known);
            }
            let verified_id = verified
                .iter()
                .find(|(_, count)| **count == members.len())
                .map(|(id, _)| id.as_str());
            let query = self.providers.lookup_scope(
                options.prefer_cache,
                self.providers.album_release_date(
                    catalog,
                    album.title,
                    album.artist,
                    &media,
                    verified_id,
                    &hints,
                ),
            );
            let (response, usage) = queue::interruptible(telemetry.scope(Box::pin(query))).await?;
            let mut source = SourceLookup {
                catalog,
                outcome: LookupOutcome::NoData,
                fields: Vec::new(),
                errors: Vec::new(),
                reason: None,
                usage,
            };
            match response {
                Ok(Some(matched)) => {
                    queue::check_cancelled()?;
                    let link = MatchedSource {
                        catalog,
                        album_id: matched.album_id,
                        track_id: None,
                        confidence: Confidence::Strict,
                    };
                    let unconfirmed = members
                        .iter()
                        .zip(&primary)
                        .filter_map(|(member, &primary)| {
                            let id = file_ids.get(&member.path)?.as_deref()?;
                            let version = member.version.as_ref()?;
                            (primary
                                && !links.get(id).is_some_and(|known| {
                                    known.iter().any(|prior| {
                                        prior.slot == 0
                                            && prior.matched.album_id == link.album_id
                                            && current_strict(prior, member)
                                    })
                                }))
                            .then_some((member, id, version))
                        })
                        .collect::<Vec<_>>();
                    if !unconfirmed.is_empty() {
                        Box::pin(self.remember_album_members(members, unconfirmed, &link)).await?;
                    }
                    if let Some(date) = matched.date {
                        result.date = Some(date);
                        source.outcome = LookupOutcome::Found;
                        source.fields.push(TagField::Date);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    let (detail, reason) =
                        lookup_failure(job, folder, catalog, Some(TagField::Date), &error);
                    source.outcome = LookupOutcome::Failed;
                    source.reason = Some(reason.into());
                    source.errors.push(detail);
                }
            }
            result.sources.push(source);
            if result.date.is_some() {
                break;
            }
        }
        Ok(result)
    }

    async fn remember_album_members(
        &self,
        members: &[Member],
        unconfirmed: Vec<(&Member, &str, &super::MemberVersion)>,
        link: &MatchedSource,
    ) -> Result<()> {
        let proof = members
            .iter()
            .map(|member| {
                (
                    member.path.clone(),
                    member.identity.clone(),
                    member.version.clone(),
                )
            })
            .collect::<Vec<_>>();
        let root = self.root.clone();
        // The provider may have waited for a cooldown. Recheck the same
        // rooted observations before recording the resulting relationship.
        let current = spawn_blocking(move || {
            proof.into_iter().all(|(path, identity, version)| {
                version.is_some_and(|version| {
                    discovery::observe_file(&root, &path, &identity).is_ok_and(|seen| {
                        seen.identity == version.physical_identity
                            && seen.version == version.version
                            && seen.changed == version.changed
                    })
                })
            })
        })
        .await?;
        if current {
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

fn primary_slot(member: &Member, track: &ArchiveReleaseTrack) -> bool {
    let Some(cache) = member.media.cache.as_ref() else {
        return false;
    };
    let identities = release_identities(&cache.albums);
    identities.len() == 1
        || track.release_id().is_some_and(|id| {
            identities
                .first()
                .is_some_and(|release| release.matches_key(&format!("mb:{id}")))
        })
}

fn add_member_hints(
    hints: &mut BTreeMap<String, bool>,
    verified: &mut BTreeMap<String, usize>,
    member: &Member,
    native_id: Option<String>,
    primary: bool,
    links: &[SourceLink],
) {
    let native_id = native_id.filter(|_| {
        !primary
            || !links
                .iter()
                .any(|link| link.slot == 0 && link.matched.confidence == Confidence::Manual)
    });
    let mut native_trusted = native_id.is_some();
    if let Some(id) = &native_id {
        hints.entry(id.clone()).or_insert(false);
    }
    for link in links {
        let id = &link.matched.album_id;
        let native = native_id.as_ref() == Some(id);
        if !native && (!primary || link.slot != 0) {
            continue;
        }
        hints.insert(id.clone(), true);
        let trusted = current_strict(link, member);
        if native {
            // A native ID written by a relaxed or stale association still
            // needs independent provider track-list evidence.
            native_trusted &= trusted;
        } else if trusted {
            *verified.entry(id.clone()).or_default() += 1;
        }
    }
    if native_trusted && let Some(id) = native_id {
        *verified.entry(id).or_default() += 1;
    }
}

fn current_strict(link: &SourceLink, member: &Member) -> bool {
    link.album_current(&member.media)
        && matches!(
            link.matched.confidence,
            Confidence::Manual | Confidence::Strict
        )
}
