use std::collections::BTreeSet;

use anyhow::{Context, Result, anyhow};

use super::{
    Application, FileIdentity, Job, Media, Member, MemberVersion, SourceLookup, date::AlbumMembers,
    queue,
};
use crate::{
    domain::{
        diagnostics::LookupOutcome,
        matching::same_artist,
        organization::{
            AlbumRule, ArchiveAlbum, ArchiveReleaseTrack, DiscMode, ReleaseIdentity, archive_album,
            music_releases,
        },
        source_cache::compatible_dates,
        tagging::{MatchMode, TagField, TagValues},
    },
    infrastructure::discovery,
};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::application) struct NamingMember {
    pub path: String,
    pub identity: FileIdentity,
    pub observed: discovery::FileObservation,
    pub media: Media,
    pub file_id: Option<String>,
    pub slot: usize,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::application) struct MusicNaming {
    pub release: ReleaseIdentity,
    pub date: Option<String>,
    pub artist: Option<String>,
    pub multi_disc: bool,
    pub sources: Vec<SourceLookup>,
    pub metadata: TagValues,
}

impl MusicNaming {
    pub(in crate::application) fn name_fields_exhausted(&self, rule: &AlbumRule) -> Vec<TagField> {
        let fields = [
            (TagField::Date, "{date}", self.date.is_none()),
            (
                TagField::AlbumArtist,
                "{album_artist}",
                self.artist.is_none(),
            ),
        ];
        let fallback = fields
            .iter()
            .any(|(_, token, missing)| *missing && rule.directory_template.contains(token))
            .then(|| {
                rule.fallback_directory
                    .as_deref()
                    .filter(|_| rule.custom_directory)
            })
            .flatten();
        fields
            .into_iter()
            .filter_map(|(field, token, missing)| {
                (missing
                    && (rule.directory_template.contains(token)
                        || fallback.is_some_and(|template| template.contains(token)))
                    && self.sources.iter().any(|source| {
                        source.reason.as_deref() == Some("retry_exhausted")
                            && source
                                .errors
                                .iter()
                                .any(|error| error.field.is_none_or(|pending| pending == field))
                    }))
                .then_some(field)
            })
            .collect()
    }
}

impl NamingMember {
    pub(in crate::application) fn track(&self) -> Result<ArchiveReleaseTrack> {
        let cache = self
            .media
            .cache
            .as_ref()
            .context("Missing verified album tags")?;
        music_releases(&cache.albums)
            .map_err(|error| anyhow!("Invalid album tags for {:?}: {error:?}", self.path))?
            .into_iter()
            .find(|track| track.slot() == self.slot)
            .with_context(|| format!("Missing release slot {} for {:?}", self.slot, self.path))
    }

    fn member(&self, track: &ArchiveReleaseTrack) -> Member {
        let mut media = self.media.clone();
        if self.slot != 0 {
            let cache = media.cache.take().expect("verified album tags");
            media.album = cache.albums.albums.get(self.slot).cloned();
            media.album_artist = track.release().naming_artist().map(str::to_owned);
            media.date = track.release().date().map(str::to_owned);
            media.disc = track.disc();
            media.track = track.track();
        }
        Member {
            path: self.path.clone(),
            identity: self.identity.clone(),
            media,
            version: Some(MemberVersion {
                physical_identity: self.observed.identity.clone(),
                version: self.observed.version.clone(),
                changed: self.observed.changed,
            }),
        }
    }
}

fn lookup_template(rule: &AlbumRule, album: &ArchiveAlbum<'_>) -> String {
    let mut template = rule.directory_template.clone();
    let missing = template.contains("{date}") && album.date.is_none()
        || template.contains("{album_artist}") && album.artist.is_none();
    if missing
        && rule.custom_directory
        && let Some(fallback) = &rule.fallback_directory
    {
        template.push('/');
        template.push_str(fallback);
    }
    template
}

impl Application {
    async fn prior_music_naming(
        &self,
        group: &[NamingMember],
        release: &ReleaseIdentity,
    ) -> Result<Option<ReleaseIdentity>> {
        if !release.usable() {
            return Ok(None);
        }
        let mut seen = BTreeSet::new();
        let mut agreed: Option<ReleaseIdentity> = None;
        for member in group {
            let Some((parent, _)) = member.path.rsplit_once('/') else {
                continue;
            };
            if !seen.insert(parent) {
                continue;
            }
            queue::check_cancelled()?;
            let Some(previous) = self.music_prior(&member.path, release).await? else {
                continue;
            };
            if let Some(known) = &agreed {
                if !compatible_dates(known.date(), previous.date())
                    || known
                        .naming_artist()
                        .zip(previous.naming_artist())
                        .is_some_and(|(left, right)| !same_artist(left, right, MatchMode::Strict))
                {
                    return Ok(None);
                }
                agreed = Some(
                    known
                        .with_date(previous.date())
                        .with_artist(known.naming_artist().or(previous.naming_artist())),
                );
            } else {
                agreed = Some(previous);
            }
        }
        Ok(agreed)
    }

    pub(in crate::application) async fn music_naming(
        &self,
        job: &Job,
        group: &[NamingMember],
        rule: &AlbumRule,
    ) -> Result<MusicNaming> {
        queue::check_cancelled()?;
        let first = group.first().context("Empty release group")?;
        let tracks = group
            .iter()
            .map(NamingMember::track)
            .collect::<Result<Vec<_>>>()?;
        let album = archive_album(&tracks)
            .map_err(|error| anyhow!("Inconsistent release group: {error:?}"))?;
        let template = lookup_template(rule, &album);
        let prior = self.prior_music_naming(group, &album.release).await?;
        let members: Vec<_> = group
            .iter()
            .zip(&tracks)
            .map(|(member, track)| member.member(track))
            .collect();
        let file_ids = group
            .iter()
            .map(|member| (member.path.clone(), member.file_id.clone()))
            .collect();
        let version = if rule.lookup_enabled() && !rule.catalogs.is_empty() {
            let inputs = group
                .iter()
                .map(|member| {
                    (
                        &member.path,
                        member.slot,
                        &member.identity,
                        &member.observed,
                        &member.file_id,
                    )
                })
                .collect::<Vec<_>>();
            blake3::hash(&serde_json::to_vec(&(inputs, &prior, rule))?)
                .to_hex()
                .to_string()
        } else {
            String::new()
        };
        let mut result = Box::pin(self.lookup_album_info(
            job,
            &first.path,
            &album,
            AlbumMembers {
                members: &members,
                tracks: &tracks,
                file_ids: &file_ids,
                prior: prior.as_ref(),
                version: &version,
            },
            rule,
            &template,
        ))
        .await?;
        queue::check_cancelled()?;
        if result
            .sources
            .iter()
            .any(|source| source.outcome != LookupOutcome::NotQueried)
            && let Some(path) = Member::changed_source(self, &members).await?
        {
            return Err(queue::Deferred::busy_path(&path));
        }

        let date = result.values.date.as_deref();
        let artist = result.values.album_artist.as_deref();
        let strict = !result.relaxed();
        let release = album
            .release
            .with_date(date.filter(|_| strict))
            .with_date(prior.as_ref().and_then(ReleaseIdentity::date))
            .with_artist(
                artist
                    .filter(|_| strict)
                    .or_else(|| prior.as_ref().and_then(ReleaseIdentity::naming_artist)),
            );
        let local_discs = tracks.iter().any(ArchiveReleaseTrack::multi_disc);
        if !local_discs
            && rule.disc_mode == DiscMode::Auto
            && let Some(index) = result.disc_source
        {
            let source = &mut result.sources[index];
            source.outcome = LookupOutcome::Found;
            source.fields.push(TagField::Disc);
        }
        Ok(MusicNaming {
            date: release.date().or(date).map(str::to_owned),
            artist: release.naming_artist().or(artist).map(str::to_owned),
            release,
            multi_disc: result.disc_source.is_some() || local_discs,
            sources: result.sources,
            metadata: result.values,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::{
            inventory::{InventoryObservation, ObservationChange, Publish},
            jobs::JobKind,
            media::MediaCache,
            organization::{AlbumTags, MusicArchiveOptions},
            refinement::Catalog,
            source_cache::{Confidence, MatchedSource, SourceLink},
        },
        infrastructure::{filesystem, providers::Providers, storage::Store},
    };

    async fn fixture(
        tags: AlbumTags,
    ) -> Result<(tempfile::TempDir, Application, Job, NamingMember)> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "song.wav";
        std::fs::write(root.join(path), b"audio")?;
        let identity = filesystem::identity(&root, path)?;
        let observed = discovery::observe_file(&root, path, &identity)?;
        let member = NamingMember {
            path: path.into(),
            identity,
            media: Media {
                title: Some("Song".into()),
                album: tags.albums.first().cloned(),
                album_artist: tags.album_artists.first().cloned(),
                date: tags
                    .release_dates
                    .as_ref()
                    .and_then(|dates| dates.first())
                    .cloned(),
                disc: tags.discs.first().copied().flatten(),
                track: tags.tracks.first().copied().flatten(),
                cache: Some(Box::new(MediaCache::new(
                    tags,
                    observed.changed,
                    vec![],
                    "wav",
                    None,
                ))),
                ..Default::default()
            },
            observed,
            file_id: None,
            slot: 0,
        };
        let local = "http://127.0.0.1:9";
        let app = Application::start(
            root,
            Store::connect("sqlite::memory:").await?,
            Providers::with_endpoints(local, local, local)?,
        );
        let job = queued(JobKind::ArchiveMusic, String::new())?;
        Ok((temp, app, job, member))
    }

    #[tokio::test]
    async fn title_only_proposes_a_name_without_promoting_a_recording_date() -> Result<()> {
        let (_temp, app, job, mut member) = fixture(AlbumTags {
            albums: vec!["Greatest Hits".into()],
            release_dates: Some(vec![]),
            discs: vec![Some(1)],
            disc_totals: vec![Some(1)],
            ..Default::default()
        })
        .await?;
        member.media.date = Some("1997".into());
        let rule = AlbumRule {
            destination: Some("Library".into()),
            directory_template: "{album} ({date})".into(),
            lookup_release_date: false,
            ..Default::default()
        };
        let result = app
            .music_naming(&job, std::slice::from_ref(&member), &rule)
            .await?;
        assert!(!result.release.usable());
        assert_eq!(result.date, None);
        assert_eq!(result.artist, None);
        assert!(!result.multi_disc);
        assert_eq!(result.sources[0].outcome, LookupOutcome::NotQueried);
        assert_eq!(
            rule.directory(&result.release).unwrap(),
            "Library/Greatest Hits"
        );
        let fallback = AlbumRule {
            directory_template: "{album}".into(),
            custom_directory: true,
            fallback_directory: Some("{date}/{album}".into()),
            lookup_release_date: true,
            catalogs: vec![Catalog::Discogs],
            ..rule
        };
        let result = app.music_naming(&job, &[member], &fallback).await?;
        assert_eq!(result.sources[0].outcome, LookupOutcome::NotQueried);
        Ok(())
    }

    #[tokio::test]
    async fn each_slot_uses_its_own_release_position_and_declared_disc_total() -> Result<()> {
        let (_temp, app, job, mut member) = fixture(AlbumTags {
            albums: vec!["First".into(), "Second".into()],
            album_artists: vec!["Band".into(), "Ensemble".into()],
            release_dates: Some(vec!["2001".into(), "2010-05".into()]),
            discs: vec![Some(1), None],
            disc_totals: vec![None, Some(2)],
            tracks: vec![Some(7), Some(1)],
            ..Default::default()
        })
        .await?;
        let rule = AlbumRule {
            destination: Some("Library".into()),
            directory_template: "{album_artist}/{album} ({date})".into(),
            lookup_release_date: true,
            catalogs: vec![Catalog::Discogs],
            ..Default::default()
        };
        let first = app
            .music_naming(&job, std::slice::from_ref(&member), &rule)
            .await?;
        assert_eq!(first.artist.as_deref(), Some("Band"));
        assert!(!first.multi_disc);
        member.slot = 1;
        let second = app
            .music_naming(&job, std::slice::from_ref(&member), &rule)
            .await?;
        assert!(second.multi_disc);
        assert_eq!(second.sources[0].outcome, LookupOutcome::NotQueried);
        assert_eq!(second.artist.as_deref(), Some("Ensemble"));
        assert_eq!(second.date.as_deref(), Some("2010-05"));
        let track = member.track()?;
        let projected = member.member(&track);
        assert_eq!(projected.media.album.as_deref(), Some("Second"));
        assert_eq!(projected.media.track, Some(1));
        assert_eq!(projected.media.disc, None);
        let directory = rule.directory(&second.release).unwrap();
        let output = rule
            .target(
                &member.path,
                &member.media,
                &track,
                &second.release,
                &directory,
                second.multi_disc,
            )
            .unwrap();
        assert_eq!(
            output.path,
            "Library/Ensemble/Second (2010-05)/Unknown Disc/song.wav"
        );
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_catalog_preserves_local_evidence_and_rechecks_the_group() -> Result<()> {
        let (temp, app, mut job, mut member) = fixture(AlbumTags {
            albums: vec!["Record".into()],
            album_artists: vec!["Band".into()],
            tracks: vec![Some(1)],
            ..Default::default()
        })
        .await?;
        let root = app.inventory_root_key()?;
        let observation = InventoryObservation {
            path: member.path.clone(),
            expected: None,
            change: ObservationChange::Read {
                identity: member.observed.identity.clone(),
                version: member.observed.version.clone(),
                media: member.media.clone(),
            },
        };
        let Publish::Applied { file_id, .. } = app.store.observe_file(root, &observation).await?
        else {
            anyhow::bail!("test album registration failed")
        };
        member.file_id = file_id;
        let version = app.store.inventory_path(root, &member.path).await?.unwrap();
        let link = SourceLink::new(
            MatchedSource {
                catalog: Catalog::Discogs,
                album_id: "42".into(),
                track_id: None,
                confidence: Confidence::Strict,
            },
            &member.media,
        );
        assert!(app.store.save_source_link(root, &version, &link).await?);
        let rule = AlbumRule {
            destination: Some("Library".into()),
            directory_template: "{album} ({date})".into(),
            lookup_release_date: true,
            catalogs: vec![Catalog::Discogs],
            ..Default::default()
        };
        job.archive_music = Some(MusicArchiveOptions {
            albums: Some(rule.clone()),
            ..Default::default()
        });
        app.store.create_scoped(&job, root).await?;
        let result = app
            .music_naming(&job, std::slice::from_ref(&member), &rule)
            .await?;
        assert_eq!(result.artist.as_deref(), Some("Band"));
        assert_eq!(result.sources[0].outcome, LookupOutcome::Failed);
        assert_eq!(result.sources[0].errors[0].field, Some(TagField::Date));
        assert_eq!(result.sources[0].usage.network_requests, 0);
        assert_eq!(result.sources[0].usage.associations, 1);
        std::fs::write(temp.path().join(&member.path), b"changed audio")?;
        let error = app.music_naming(&job, &[member], &rule).await.unwrap_err();
        assert!(error.is::<queue::Deferred>());
        Ok(())
    }
}
