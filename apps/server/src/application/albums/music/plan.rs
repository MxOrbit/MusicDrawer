use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::super::{GroupSource, PublishedPrimary};
use super::{
    Application, Assignment, Edition, Input, Job, MusicNaming, MusicRun, NamingMember, Report,
    directory, failures::Issue, queue, wait,
};
use crate::{
    application::albums::{AlbumDestination, outputs::OutputPath},
    domain::{
        jobs::{ItemStatus, JobItem},
        organization::{
            AlbumRule, ArchiveOutput, ArchiveReleaseTrackError, MusicBranch, MusicTarget,
            OutputPolicy, music_releases,
        },
    },
    infrastructure::{
        discovery,
        filesystem::{self, FileIdentity},
        storage::ArchiveCheckpoint,
    },
};

#[cfg(test)]
#[path = "plan/naming_tests.rs"]
mod naming_tests;

const NAMING: &str = "album_naming";
const NAMING_MEMBERS: &str = "album_naming_members";
const NAMING_PUBLICATIONS: &str = "album_naming_publications";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct NamingInput {
    original: String,
    path: String,
    slot: usize,
    file: FileIdentity,
    observed: discovery::FileObservation,
    version: String,
}

#[derive(Serialize, Deserialize)]
struct NamingCheckpoint {
    naming: MusicNaming,
    members: Vec<NamingInput>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct NamingBinding {
    group: String,
    version: String,
}

#[derive(Serialize, Deserialize)]
struct NamingPublication {
    binding: NamingBinding,
    source_path: String,
    source: GroupSource,
    target: String,
    receipt: PublishedPrimary,
}

fn digest(value: &(impl Serialize + ?Sized)) -> Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(value)?)
        .to_hex()
        .to_string())
}

fn path_key(path: &str) -> String {
    blake3::hash(path.as_bytes()).to_hex().to_string()
}

impl Application {
    pub(in crate::application::albums) async fn record_album_naming_publication(
        &self,
        job: &Job,
        item: &JobItem,
        source_path: &str,
        source: &GroupSource,
        receipt: &PublishedPrimary,
    ) -> Result<()> {
        if !matches!(item.status, ItemStatus::Updated | ItemStatus::Unchanged)
            || item.actual_path.is_empty()
        {
            return Ok(());
        }
        let key = path_key(&item.path);
        let Some(binding) = self
            .store
            .archive_checkpoint(&job.id, NAMING_MEMBERS, &key)
            .await?
        else {
            return Ok(());
        };
        let publication = NamingPublication {
            binding: serde_json::from_str(&binding.payload)?,
            source_path: source_path.to_owned(),
            source: source.clone(),
            target: item.actual_path.clone(),
            receipt: receipt.clone(),
        };
        self.store
            .save_archive_checkpoint_page(
                &job.id,
                NAMING_PUBLICATIONS,
                &[ArchiveCheckpoint {
                    key,
                    version: digest(&publication)?,
                    payload: serde_json::to_string(&publication)?,
                }],
            )
            .await
    }
}

impl NamingInput {
    async fn publication_is_current(
        &self,
        app: &Application,
        job: &Job,
        binding: &NamingBinding,
        exhausted: bool,
    ) -> Result<bool> {
        let Some((target, status, intent)) = app
            .store
            .archive_disposition_winner(&job.id, &self.original)
            .await?
        else {
            return Ok(false);
        };
        let retained = exhausted && status == "failed" && target == self.path;
        if intent || !(retained || matches!(status.as_str(), "updated" | "unchanged")) {
            return Ok(false);
        }
        let key = path_key(&self.original);
        let saved = app
            .store
            .archive_checkpoint(&job.id, NAMING_PUBLICATIONS, &key)
            .await?;
        let root = app.root.clone();
        if let Some(saved) = saved.filter(|_| !retained) {
            let published: NamingPublication = serde_json::from_str(&saved.payload)?;
            if &published.binding != binding
                || published.target != target
                || published.source_path != self.path
                || !published.source.matches(&self.observed)
            {
                return Ok(false);
            }
            let current = spawn_blocking(move || {
                let identity = filesystem::identity(&root, &target)?;
                PublishedPrimary::observe(&root, &target, &identity)
            })
            .await?;
            queue::check_cancelled()?;
            return Ok(current.is_ok_and(|current| {
                let receipt = published.receipt;
                current.identity == receipt.identity
                    && current.version == receipt.version
                    && current.changed == receipt.changed
                    && current.companions == receipt.companions
            }));
        }
        // Non-moving results and explicitly retained failures keep their
        // original evidence only while the input still matches the binding.
        if target != self.path {
            return Ok(false);
        }
        let Some(saved) = app
            .store
            .archive_checkpoint(&job.id, NAMING_MEMBERS, &key)
            .await?
        else {
            return Ok(false);
        };
        if serde_json::from_str::<NamingBinding>(&saved.payload)? != *binding {
            return Ok(false);
        }
        let identity = self.file.clone();
        let current =
            spawn_blocking(move || discovery::observe_file(&root, &target, &identity)).await?;
        queue::check_cancelled()?;
        Ok(current.as_ref().ok() == Some(&self.observed))
    }
}

async fn reopen_naming(
    app: &Application,
    job: &Job,
    members: &[NamingInput],
) -> Result<Option<MusicNaming>> {
    let Some(first) = members.first() else {
        return Ok(None);
    };
    let Some(binding) = app
        .store
        .archive_checkpoint(&job.id, NAMING_MEMBERS, &path_key(&first.original))
        .await?
    else {
        return Ok(None);
    };
    let binding: NamingBinding = serde_json::from_str(&binding.payload)?;
    let Some(saved) = app
        .store
        .archive_checkpoint(&job.id, NAMING, &binding.group)
        .await?
        .filter(|row| row.version == binding.version)
    else {
        return Ok(None);
    };
    let saved: NamingCheckpoint = serde_json::from_str(&saved.payload)?;
    let original: BTreeMap<_, _> = saved
        .members
        .iter()
        .map(|member| (member.original.as_str(), member))
        .collect();
    let active: BTreeMap<_, _> = members
        .iter()
        .map(|member| (member.original.as_str(), member))
        .collect();
    if active
        .iter()
        .any(|(path, member)| original.get(path) != Some(member))
    {
        return Ok(None);
    }
    let exhausted = saved
        .naming
        .sources
        .iter()
        .any(|source| source.reason.as_deref() == Some("retry_exhausted"));
    for member in saved
        .members
        .iter()
        .filter(|member| !active.contains_key(member.original.as_str()))
    {
        if !member
            .publication_is_current(app, job, &binding, exhausted)
            .await?
        {
            return Ok(None);
        }
    }
    tracing::trace!(job=%job.id, group=%binding.group, "reused archive album naming");
    Ok(Some(saved.naming))
}

pub(super) enum Error {
    Template(ArchiveReleaseTrackError),
    Ambiguous,
    LookupExhausted(Issue),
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
    async fn checkpoint_naming(
        app: &Application,
        job: &Job,
        members: &[NamingMember],
        rule: &AlbumRule,
        cohort: Vec<NamingInput>,
    ) -> Result<MusicNaming> {
        let (key, version) = if cohort.is_empty() {
            let member = members.first().context("Missing alternate album member")?;
            (
                format!("alternate/{}", digest(&(&member.path, member.slot))?),
                digest(&(&member.observed, &member.file_id))?,
            )
        } else {
            let paths = cohort
                .iter()
                .map(|member| (&member.original, &member.path, member.slot))
                .collect::<Vec<_>>();
            (format!("edition/{}", digest(&paths)?), digest(&cohort)?)
        };
        let saved = app.store.archive_checkpoint(&job.id, NAMING, &key).await?;
        let checkpoint: NamingCheckpoint =
            if let Some(row) = saved.filter(|row| row.version == version) {
                tracing::trace!(job=%job.id, group=%key, "reused archive album naming");
                serde_json::from_str(&row.payload)?
            } else {
                if let Some(naming) = Box::pin(reopen_naming(app, job, &cohort)).await? {
                    return Ok(naming);
                }
                let naming = Box::pin(app.music_naming(job, members, rule)).await?;
                queue::check_cancelled()?;
                tracing::trace!(job=%job.id, group=%key, "computed archive album naming");
                let checkpoint = NamingCheckpoint {
                    naming,
                    members: cohort,
                };
                app.store
                    .save_archive_checkpoint_page(
                        &job.id,
                        NAMING,
                        &[ArchiveCheckpoint {
                            key: key.clone(),
                            version: version.clone(),
                            payload: serde_json::to_string(&checkpoint)?,
                        }],
                    )
                    .await?;
                checkpoint
            };
        if !checkpoint.members.is_empty() {
            let binding = NamingBinding {
                group: key,
                version,
            };
            let version = digest(&binding)?;
            let payload = serde_json::to_string(&binding)?;
            let rows = checkpoint
                .members
                .iter()
                .map(|member| ArchiveCheckpoint {
                    key: path_key(&member.original),
                    version: version.clone(),
                    payload: payload.clone(),
                })
                .collect::<Vec<_>>();
            app.store
                .save_archive_checkpoint_page(&job.id, NAMING_MEMBERS, &rows)
                .await?;
        }
        Ok(checkpoint.naming)
    }

    // The caller serializes preparation and execution with the edition writer.
    pub(super) async fn name(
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
                .map(|(original, input)| (original, input.member.clone()))
                .collect::<Vec<_>>()
        };
        if group.is_empty() {
            return Err(wait());
        }
        let mut members = Vec::with_capacity(group.len());
        let mut cohort = Vec::with_capacity(group.len());
        for (original, member) in group {
            let version = digest(&(&member.file_id, self.selection_content(original)))?;
            cohort.push(NamingInput {
                original: original.clone(),
                path: member.path.clone(),
                slot: member.slot,
                file: member.identity.clone(),
                observed: member.observed.clone(),
                version,
            });
            members.push(member);
        }
        let start = std::time::Instant::now();
        let info = Box::pin(Self::checkpoint_naming(app, job, &members, rule, cohort)).await;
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

    pub(super) async fn name_alternate(
        app: &Application,
        job: &Job,
        member: &NamingMember,
        slot: usize,
        rule: &AlbumRule,
    ) -> anyhow::Result<MusicNaming> {
        let mut member = member.clone();
        member.slot = slot;
        Box::pin(Self::checkpoint_naming(
            app,
            job,
            &[member],
            rule,
            Vec::new(),
        ))
        .await
    }

    pub(super) fn plan(
        &self,
        app: &Application,
        job: &Job,
        original: &str,
        input: &Input,
        assignment: Option<Assignment>,
        report: &mut Report,
    ) -> impl Future<Output = Result<Plan, Error>> {
        Box::pin(self.build_plan(app, job, original, input, assignment, report))
    }

    async fn build_plan(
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
        let missing = naming.name_fields_exhausted(rule);
        if !missing.is_empty() {
            return Err(Error::LookupExhausted(Issue::lookup_exhausted(
                &missing,
                naming.sources,
            )));
        }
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
                let info = Box::pin(Self::name_alternate(
                    app,
                    job,
                    member,
                    alternate.slot(),
                    rule,
                ))
                .await?;
                let missing = info.name_fields_exhausted(rule);
                if !missing.is_empty() {
                    return Err(Error::LookupExhausted(Issue::lookup_exhausted(
                        &missing,
                        info.sources,
                    )));
                }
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
