use std::sync::Arc;

use anyhow::Context;

use super::{
    Application, Assignment, Edition, Input, Job, MusicNaming, MusicRun, Report, directory, wait,
};
use crate::{
    application::albums::{AlbumDestination, outputs::OutputPath},
    domain::{
        jobs::{ItemStatus, JobPhase},
        organization::{
            AlbumRule, ArchiveOutput, ArchiveReleaseTrackError, MusicBranch, MusicTarget,
            OutputPolicy, music_releases,
        },
    },
};

pub(super) enum Error {
    Template(ArchiveReleaseTrackError),
    Ambiguous,
    Runtime(anyhow::Error),
}

impl From<ArchiveReleaseTrackError> for Error {
    fn from(issue: ArchiveReleaseTrackError) -> Self {
        Self::Template(issue)
    }
}

impl From<anyhow::Error> for Error {
    fn from(issue: anyhow::Error) -> Self {
        Self::Runtime(issue)
    }
}

type Plan = (
    AlbumDestination,
    Vec<AlbumDestination>,
    Option<Arc<Edition>>,
);

impl Report {
    fn filename(&mut self, target: &MusicTarget) {
        self.missing.clone_from(&target.missing);
        self.kept_filename = target.kept_filename;
    }
}

impl MusicRun {
    async fn name(
        &self,
        app: &Application,
        job: &Job,
        edition: &Arc<Edition>,
        rule: &AlbumRule,
    ) -> anyhow::Result<MusicNaming> {
        if let Some(naming) = edition.naming.get() {
            return Ok(naming.clone());
        }
        self.check_members(app, job, edition).await?;
        let group = {
            let state = self.state.lock().unwrap();
            edition
                .members
                .iter()
                .filter(|(original, _)| state.pending.contains(original))
                .map(|(_, input)| input.member.clone())
                .collect::<Vec<_>>()
        };
        let start = std::time::Instant::now();
        let info = Box::pin(app.music_naming(job, &group, rule)).await;
        let elapsed = start.elapsed();
        for (_, input) in &edition.members {
            app.activity
                .exclude_lookup(&job.id, &input.member.path, elapsed);
        }
        let mut naming = info?;
        if !naming.multi_disc
            && rule.disc_mode == crate::domain::organization::DiscMode::Auto
            && let Some(destination) = &rule.destination
        {
            naming.multi_disc = app
                .music_multi_disc(
                    destination,
                    &naming.release,
                    edition.container.as_deref(),
                    rule,
                )
                .await?;
        }
        let _ = edition.naming.set(naming.clone());
        Ok(naming)
    }

    pub(super) async fn plan(
        &self,
        app: &Application,
        job: &Job,
        original: &str,
        input: &Input,
        assignment: Option<Assignment>,
        report: &mut Report,
    ) -> Result<Plan, Error> {
        let options = job
            .archive_music
            .as_ref()
            .context("Missing music archive configuration")?;
        let member = &input.member;
        let path = &member.path;
        let tags = &member
            .media
            .cache
            .as_ref()
            .context("Missing native album tags")?
            .albums;
        match input.branch {
            None => {
                let reason = if options.albums.is_some() {
                    "non_album_track_excluded"
                } else {
                    "album_track_excluded"
                };
                return Err(ArchiveReleaseTrackError::Skipped(reason).into());
            }
            Some(MusicBranch::Track) => {
                let rule = options.tracks.as_ref().context("No track rule")?;
                let target = rule.target(path, &member.media, tags)?;
                report.filename(&target);
                self.wait_for(app, job, original, &target.path, false)
                    .await?;
                let anchor = rule
                    .destination
                    .as_deref()
                    .unwrap_or_else(|| directory(path));
                return Ok((
                    AlbumDestination::plain(anchor.to_owned(), target.path, rule.primary_output()),
                    vec![],
                    None,
                ));
            }
            Some(MusicBranch::Album) => {}
        }
        let rule = options.albums.as_ref().context("No album rule")?;
        let tracks = music_releases(tags)?;
        let track = tracks
            .iter()
            .find(|track| track.slot() == member.slot)
            .context("Missing primary release")?;
        let Some(anchor) = &rule.destination else {
            let target = rule.target(
                path,
                &member.media,
                track,
                track.release(),
                directory(path),
                false,
            )?;
            report.filename(&target);
            self.wait_for(app, job, original, &target.path, false)
                .await?;
            return Ok((
                AlbumDestination::plain(
                    directory(path).to_owned(),
                    target.path,
                    rule.primary_output(),
                ),
                vec![],
                None,
            ));
        };
        let edition = match assignment {
            Some(Assignment::Album(edition)) => edition,
            Some(Assignment::Ambiguous) if !rule.merge_albums => return Err(Error::Ambiguous),
            _ => return Err(ArchiveReleaseTrackError::Skipped("album_metadata_ambiguous").into()),
        };
        if self
            .state
            .lock()
            .unwrap()
            .unknown_member(input, !rule.merge_albums)
        {
            return Err(wait().into());
        }
        let naming = Box::pin(self.name(app, job, &edition, rule)).await?;
        report.sources = naming.sources;
        let rendered = naming
            .release
            .with_date(naming.date.as_deref())
            .with_artist(naming.artist.as_deref());
        let proposed = rule.directory(&rendered)?;
        let multi_disc = naming.multi_disc;
        let target = rule.target(path, &member.media, track, &rendered, &proposed, multi_disc)?;
        report.filename(&target);
        self.wait_for(app, job, original, &proposed, true).await?;
        let relative = target
            .path
            .strip_prefix(&proposed)
            .context("Track outside proposed album")?
            .trim_start_matches('/');
        let container = edition.container.as_deref();
        let checking = app
            .telemetry
            .archive_phase(&job.id, JobPhase::CheckingConflicts);
        let primary = app
            .music_destination(
                anchor,
                &proposed,
                relative,
                &naming.release,
                &input.album,
                container,
                &[],
                rule,
                rule.primary_output(),
                multi_disc,
            )
            .await?;
        drop(checking);
        self.wait_for(app, job, original, &primary.path, false)
            .await?;
        let mut reserved: Vec<_> = primary.folder_plan().cloned().into_iter().collect();
        let mut others: Vec<AlbumDestination> = Vec::new();
        // Registered independent copies keep their true release slot. They
        // must not fan out the original's alternate releases a second time.
        let already_grouped = if primary.policy.mode == ArchiveOutput::Copy
            && member.slot == 0
            && let Some(record) = app
                .store
                .archive_output(app.inventory_root_key()?, path)
                .await?
            && (record.proposed == primary.path || record.target == primary.path)
            && self
                .state
                .lock()
                .unwrap()
                .inputs
                .contains_key(&record.source)
        {
            app.existing_copy(&record).await?
        } else {
            false
        };
        if member.slot == 0
            && !already_grouped
            && let Some(policy) = rule.secondary_output()
        {
            for alternate in tracks.iter().skip(1) {
                let mut secondary = member.clone();
                secondary.slot = alternate.slot();
                let info = Box::pin(app.music_naming(job, &[secondary], rule)).await?;
                report.sources.extend(info.sources);
                let rendered = info
                    .release
                    .with_date(info.date.as_deref())
                    .with_artist(info.artist.as_deref());
                let proposed = rule.directory(&rendered)?;
                let target = rule.target(
                    path,
                    &member.media,
                    alternate,
                    &rendered,
                    &proposed,
                    info.multi_disc,
                )?;
                let relative = target
                    .path
                    .strip_prefix(&proposed)
                    .context("Track outside alternate album")?
                    .trim_start_matches('/');
                let _checking = app
                    .telemetry
                    .archive_phase(&job.id, JobPhase::CheckingConflicts);
                let output = app
                    .music_destination(
                        anchor,
                        &proposed,
                        relative,
                        &info.release,
                        &input.album,
                        container,
                        &reserved,
                        rule,
                        policy,
                        info.multi_disc,
                    )
                    .await?;
                if output.path == primary.path
                    || others.iter().any(|other| other.path == output.path)
                {
                    continue;
                }
                if primary.policy.mode == ArchiveOutput::Move
                    && policy.mode == ArchiveOutput::Link
                    && output
                        .has_matching_copy(app, app.inventory_root_key()?, path, &member.identity)
                        .await?
                {
                    continue;
                }
                if primary.policy.mode != ArchiveOutput::Move {
                    self.wait_for(app, job, original, &output.path, false)
                        .await?;
                }
                reserved.extend(output.folder_plan().cloned());
                others.push(output);
            }
            if let Some(extra) = &rule.additional_directory {
                let filename = primary
                    .path
                    .rsplit('/')
                    .next()
                    .context("Missing track name")?;
                let link = if extra.is_empty() {
                    filename.to_owned()
                } else {
                    format!("{extra}/{filename}")
                };
                if link != primary.path
                    && !others.iter().any(|other| other.path == link)
                    && !app.same_album_folder(&primary.path, &link).await?
                {
                    if primary.policy.mode != ArchiveOutput::Move {
                        self.wait_for(app, job, original, &link, false).await?;
                    }
                    others.push(AlbumDestination::plain(
                        extra.clone(),
                        link,
                        OutputPolicy {
                            sidecars: None,
                            ..policy
                        },
                    ));
                }
            }
        }
        if primary.policy.mode == ArchiveOutput::Move && !others.is_empty() {
            let _checking = app
                .telemetry
                .archive_phase(&job.id, JobPhase::CheckingConflicts);
            let mut allocated = Vec::with_capacity(others.len());
            for mut target in others {
                // A move reserves audio and all lyric names as a unit for
                // every release, including the optional extra alias.
                let chosen = match app.output_path(job, member, &target).await? {
                    OutputPath::Verified(path) => path,
                    OutputPath::InPlace => continue,
                    OutputPath::Rejected(item) if item.status == ItemStatus::Skipped => continue,
                    OutputPath::Rejected(item) => {
                        return Err(anyhow::anyhow!(
                            "Unable to plan {:?}: {:?}",
                            target.path,
                            item.reason
                        )
                        .into());
                    }
                    OutputPath::Planned(path, numbered) => {
                        if numbered {
                            self.wait_for(app, job, original, &target.path, false)
                                .await?;
                            report.secondary_numbered = true;
                        }
                        path
                    }
                };
                target.proposed_output = Some(std::mem::replace(&mut target.path, chosen));
                allocated.push(target);
            }
            others = allocated;
        }
        self.check_members(app, job, &edition).await?;
        // An already placed target contributes no work of its own. Let the
        // incoming tracks settle before counting it: peer_allowed will verify
        // their committed moves on retry. A real path dependency takes priority.
        if primary.path == *path
            && others.is_empty()
            && report.selection.is_none()
            && self.evidence.contains_key(original)
        {
            let state = self.state.lock().unwrap();
            if !state.graph.blocks_move(original)
                && edition.members.iter().any(|(name, _)| {
                    !self.evidence.contains_key(name) && state.pending.contains(name)
                })
            {
                return Err(wait().into());
            }
        }
        Ok((primary, others, Some(edition)))
    }
}
