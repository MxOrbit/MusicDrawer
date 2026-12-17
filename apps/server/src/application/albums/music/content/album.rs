use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Result, ensure};

use super::{Plan, field_key, native, queue, set_field};
use crate::application::albums::music::failures::Issue;
use crate::{
    application::{Application, album_naming::NamingMember},
    domain::{
        diagnostics::{LookupOutcome, SourceLookup},
        jobs::Job,
        organization::{
            AlbumRule, ArchiveOutput, MetadataPreference, ReleaseIdentity, UnitStrategy,
            archive_album, normalized_date,
        },
        quality::{AttachmentQuality, date_precision},
        refinement::{EditField, EditableTags},
        tagging::{Artwork, TagField},
    },
    infrastructure::discovery,
};

pub(in crate::application::albums::music) struct AlbumMetadata {
    tags: EditableTags,
    cover: Option<(Artwork, AttachmentQuality, String)>,
    contributions: BTreeMap<&'static str, String>,
    pub(in crate::application::albums::music) lookup_failures: Vec<SourceLookup>,
}

pub(in crate::application::albums::music) enum Prepared {
    Ready(Arc<AlbumMetadata>),
    Unavailable(Option<String>, Issue),
    Inapplicable,
}

impl AlbumMetadata {
    pub(in crate::application::albums::music) async fn prepare(
        app: &Application,
        job: &Job,
        rule: &AlbumRule,
        target: &[&NamingMember],
        source: &[&NamingMember],
    ) -> Result<Prepared> {
        if !rule.unify_album_metadata
            || rule.unit_selection.strategy != UnitStrategy::Merge
            || rule.output == ArchiveOutput::Link
        {
            return Ok(Prepared::Inapplicable);
        }
        let members = if rule.album_metadata_preference == MetadataPreference::Source {
            source.iter().chain(target).copied().collect::<Vec<_>>()
        } else {
            target.iter().chain(source).copied().collect::<Vec<_>>()
        };
        let Some(first) = members.first() else {
            return Ok(Prepared::Inapplicable);
        };
        let tracks = members
            .iter()
            .map(|member| member.track())
            .collect::<Result<Vec<_>>>()?;
        if tracks.iter().any(|track| !track.release().usable())
            || !ReleaseIdentity::compatible_set(tracks.iter().map(|track| track.release()))
        {
            return Ok(Prepared::Inapplicable);
        }
        let album = archive_album(&tracks)
            .map_err(|error| anyhow::anyhow!("incompatible archive album: {error:?}"))?;
        let mut plan = Self {
            tags: EditableTags {
                album: Some(album.title.to_owned()),
                ..Default::default()
            },
            cover: None,
            contributions: BTreeMap::from([("album", first.path.clone())]),
            lookup_failures: Vec::new(),
        };
        for (member, track) in members.iter().zip(&tracks) {
            let release = track.release();
            if plan.tags.album_artist.is_none()
                && let Some(artist) = release.naming_artist()
            {
                plan.tags.album_artist = Some(artist.to_owned());
                plan.contributions
                    .insert("album_artist", member.path.clone());
            }
            if plan.tags.release_id.is_none()
                && let Some(id) = track.release_id()
            {
                plan.tags.release_id = Some(id.to_string());
                plan.contributions.insert("release_id", member.path.clone());
            }
        }
        if let Some((value, index)) =
            best_date(tracks.iter().enumerate().filter_map(|(index, track)| {
                track
                    .release()
                    .date()
                    .and_then(normalized_date)
                    .map(|date| (date, index))
            }))
        {
            plan.tags.date = Some(value);
            plan.contributions
                .insert("date", members[index].path.clone());
        }
        if rule.album_metadata_preference == MetadataPreference::Online && rule.lookup_enabled() {
            let naming_inputs = members
                .iter()
                .map(|member| (*member).clone())
                .collect::<Vec<_>>();
            // Album synchronization runs before file dispatch sets its telemetry context.
            let naming = app
                .telemetry
                .track(&job.id, &first.path)
                .scope(Box::pin(app.music_naming(job, &naming_inputs, rule)))
                .await?;
            let missing = naming.name_fields_exhausted(rule);
            if !missing.is_empty() {
                return Ok(Prepared::Unavailable(
                    None,
                    Issue::lookup_exhausted(&missing, naming.sources),
                ));
            }
            for (field, key, value) in [
                (TagField::Album, "album", naming.metadata.album),
                (
                    TagField::AlbumArtist,
                    "album_artist",
                    naming.metadata.album_artist,
                ),
                (
                    TagField::Date,
                    "date",
                    naming.metadata.date.as_deref().and_then(normalized_date),
                ),
                (
                    TagField::ReleaseId,
                    "release_id",
                    naming.metadata.release_id,
                ),
            ] {
                let Some(value) = value else { continue };
                let Some(origin) = naming
                    .sources
                    .iter()
                    .find(|source| source.fields.contains(&field))
                else {
                    continue;
                };
                match field {
                    TagField::Album => plan.tags.album = Some(value),
                    TagField::AlbumArtist => plan.tags.album_artist = Some(value),
                    TagField::Date => {
                        if plan.tags.date.as_deref().is_some_and(|date| {
                            date_precision(date, &value).is_some_and(|order| order.is_gt())
                        }) {
                            continue;
                        }
                        plan.tags.date = Some(value);
                    }
                    TagField::ReleaseId => plan.tags.release_id = Some(value),
                    _ => unreachable!(),
                }
                let catalog = serde_json::to_value(origin.catalog)?;
                let catalog = catalog.as_str().expect("catalog serializes as a string");
                plan.contributions.insert(key, format!("online/{catalog}"));
            }
            plan.lookup_failures = naming
                .sources
                .into_iter()
                .filter(|source| source.outcome == LookupOutcome::Failed)
                .collect();
        }
        let cover_inputs: Vec<NamingMember> = members
            .into_iter()
            .filter(|member| member.slot == 0 && member.media.has_cover)
            .cloned()
            .collect();
        for member in cover_inputs {
            let _permit = app.queue.active_slot().await?;
            let root = app.root.clone();
            let path = member.path.clone();
            let cover = queue::interruptible(tokio::task::spawn_blocking(move || {
                ensure!(
                    discovery::observe_file(&root, &member.path, &member.identity)?
                        == member.observed,
                    discovery::ReadChanged
                );
                let native = native::read(&root, &member.path, &member.identity)?;
                ensure!(
                    discovery::observe_file(&root, &member.path, &member.identity)?
                        == member.observed,
                    discovery::ReadChanged
                );
                Ok::<_, anyhow::Error>(
                    native
                        .cover
                        .map(|(cover, quality)| (cover, quality, member.path)),
                )
            }))
            .await??;
            let cover = match cover {
                Ok(cover) => cover,
                Err(error) => {
                    return Ok(Prepared::Unavailable(
                        Some(path.clone()),
                        Issue::read(&path, error)?,
                    ));
                }
            };
            if let Some((cover, quality, path)) = cover
                && plan.cover.as_ref().is_none_or(|(_, current, _)| {
                    quality
                        .compare(*current)
                        .is_some_and(|(order, _)| order.is_gt())
                })
            {
                plan.cover = Some((cover, quality, path));
            }
        }
        Ok(Prepared::Ready(Arc::new(plan)))
    }
}

fn best_date(dates: impl IntoIterator<Item = (String, usize)>) -> Option<(String, usize)> {
    let mut dates = dates.into_iter();
    let first = dates.next()?;
    let mut best = first.clone();
    for (date, index) in dates {
        if date_precision(&date, &first.0).is_some() {
            match date_precision(&date, &best.0) {
                Some(order) if order.is_gt() => best = (date, index),
                Some(_) => {}
                None => return Some(first),
            }
        }
    }
    Some(best)
}

impl Plan {
    pub(super) fn with_album(
        &mut self,
        winner: &NamingMember,
        album: &AlbumMetadata,
        current: Option<&EditableTags>,
    ) {
        let media = &winner.media;
        if winner.slot != 0
            || media
                .cache
                .as_ref()
                .is_none_or(|cache| cache.albums.albums.len() != 1)
        {
            return;
        }
        let projected = EditableTags {
            album: media.album.clone(),
            album_artist: media.album_artist.clone(),
            date: media.date.clone(),
            release_id: winner
                .track()
                .ok()
                .and_then(|track| track.release_id())
                .map(|id| id.to_string()),
            ..Default::default()
        };
        let current = current.unwrap_or(&projected);
        for field in [
            EditField::Album,
            EditField::AlbumArtist,
            EditField::Date,
            EditField::ReleaseId,
        ] {
            let key = field_key(field);
            if let Some(origin) = album.contributions.get(key) {
                match field {
                    EditField::Album => self.patch.tags.set.album = None,
                    EditField::AlbumArtist => self.patch.tags.set.album_artist = None,
                    EditField::Date => self.patch.tags.set.date = None,
                    EditField::ReleaseId => self.patch.tags.set.release_id = None,
                    _ => unreachable!(),
                }
                if set_field(&mut self.patch.tags.set, current, &album.tags, field) {
                    self.contributions.insert(key.to_owned(), origin.clone());
                } else {
                    self.contributions.remove(key);
                }
            }
        }
        if let Some((cover, _, origin)) = &album.cover {
            if *origin == winner.path {
                self.patch.cover = None;
                self.contributions.remove("cover");
            } else {
                self.patch.cover = Some(cover.clone());
                self.contributions.insert("cover".into(), origin.clone());
            }
        }
    }
}
