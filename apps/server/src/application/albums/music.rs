mod checkpoints;
pub(super) mod content;
mod dependencies;
pub(super) mod disposition;
pub(super) mod failures;
mod groups;
mod inputs;
mod occupants;
mod peers;
mod pipeline;
mod plan;
mod progress;
mod scope;
mod selection;
mod strict;
mod waiting;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::{Application, Deferred, Placement};
use crate::{
    application::{
        album_naming::{AlbumLookupWait, MusicNaming, NamingMember},
        diagnostics::error_message,
        queue,
    },
    domain::{
        diagnostics::{FileErrorStage, LookupOutcome, SourceLookup},
        jobs::{ItemStatus, Job, JobItem, JobPhase},
        organization::{
            ArchiveReleaseTrackError, MusicArchiveOptions, MusicBranch, ReleaseIdentity,
        },
    },
    infrastructure::{discovery, filesystem::FileIdentity},
};
use groups::{Assignment, Edition};

pub(in crate::application) struct MusicRun {
    known: scope::Known,
    state: Arc<Mutex<State>>,
    evidence: BTreeMap<String, Evidence>,
    selections: Mutex<selection::Selections>,
    selection_planned: AtomicBool,
    sidecar_dependencies: Mutex<SidecarDependencies>,
    track_sidecars: bool,
}

// These two observations restrict a destination peer to the edition that
// originally admitted it. Current contributors must still prove the match.
#[derive(Clone, Serialize, Deserialize)]
struct Evidence {
    release: ReleaseIdentity,
    source: ReleaseIdentity,
}

impl Evidence {
    async fn restrict_membership(
        &self,
        app: &Application,
        job: &Job,
        input: &mut Input,
    ) -> Result<()> {
        if !self.applies(input)
            || (!self.release.key().starts_with("mb:")
                && !app
                    .music_peer_eligible(job, &input.album, &self.source)
                    .await?)
        {
            // Keep the input for a visible skip, but exclude its tags from
            // naming, source matching and disc layout before workers start.
            input.release = None;
        } else if !self.release.key().starts_with("mb:") {
            input.peer_source = Some(self.source.clone());
        }
        Ok(())
    }

    fn applies(&self, input: &Input) -> bool {
        input.release.as_ref().is_some_and(|release| {
            release.usable()
                && (!self.release.key().starts_with("mb:") || self.release.key() == release.key())
                && ReleaseIdentity::compatible_set([&self.release, &self.source, release])
        })
    }
}

struct State {
    inputs: BTreeMap<String, Arc<Input>>,
    unsettled: BTreeMap<String, Vec<ReleaseIdentity>>,
    pending: BTreeSet<String>,
    assignments: HashMap<String, Assignment>,
    graph: dependencies::Dependencies,
}

#[derive(Default)]
struct SidecarDependencies {
    by_path: HashMap<String, usize>,
    groups: HashMap<usize, SidecarGroup>,
    next: usize,
}

struct SidecarGroup {
    paths: Vec<String>,
    remaining: usize,
}

#[derive(Clone, Serialize, Deserialize)]
struct Input {
    member: NamingMember,
    branch: Option<MusicBranch>,
    release: Option<ReleaseIdentity>,
    peer_source: Option<ReleaseIdentity>,
    album: String,
    registered: bool,
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn wait() -> anyhow::Error {
    Deferred::new("waiting_for_task", Duration::from_millis(100)).into()
}

fn publish_track(
    app: &Application,
    job: &Job,
    original: &str,
    member: &NamingMember,
    placement: Placement,
) -> impl Future<Output = Result<()>> {
    Box::pin(app.place_track(job, original.to_owned(), member.clone(), placement))
}

// The checkpoint holds the actual move proof. This additional read set lives
// only until publication. A restart replans any wholly unpublished proposal.
pub(super) struct Validation {
    state: Arc<Mutex<State>>,
    original: String,
    edition: Option<Arc<Edition>>,
    cohort: Vec<selection::Stamp>,
}

// A new sibling can disprove a weak member even when every previously
// captured inode and tag is intact. Withdraw its contribution as a whole,
// including any cached online naming result for that edition.
async fn recheck_peers(
    app: &Application,
    job: &Job,
    state: &Mutex<State>,
    edition: &Arc<Edition>,
    relocated: &BTreeSet<String>,
) -> Result<bool> {
    let active = {
        let state = state.lock().unwrap();
        edition
            .members
            .iter()
            .filter_map(|(name, input)| {
                let source = input.peer_source.as_ref()?;
                (state.pending.contains(name) && !relocated.contains(name))
                    .then_some((name, input, source))
            })
            .collect::<Vec<_>>()
    };
    let mut checked = BTreeSet::new();
    for (name, input, source) in active {
        if checked.insert((&input.album, source.key()))
            && !app.music_peer_eligible(job, &input.album, source).await?
        {
            state.lock().unwrap().withdraw(job, name, input);
            return Ok(false);
        }
    }
    Ok(true)
}

impl Validation {
    pub(super) async fn current(&self, app: &Application, job: &Job) -> Result<bool> {
        if !selection::check_stamps(app, job, &self.original, &self.cohort)
            .await?
            .is_empty()
        {
            return Ok(false);
        }
        let Some(edition) = &self.edition else {
            return Ok(true);
        };
        let mut members = {
            let state = self.state.lock().unwrap();
            if !matches!(state.assignments.get(&self.original), Some(Assignment::Album(active)) if Arc::ptr_eq(active, edition))
            {
                return Ok(false);
            }
            edition
                .members
                .iter()
                .filter(|(original, _)| state.pending.contains(original))
                .cloned()
                .collect::<Vec<_>>()
        };
        let relocated = disposition::moved_inputs(app, job, &self.original, &members).await?;
        if !recheck_peers(app, job, &self.state, edition, &relocated).await? {
            return Ok(false);
        }
        members.retain(|(path, _)| !relocated.contains(path));
        Ok(dependencies::changed_input(app, members).await?.is_none())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Report {
    secondary_numbered: bool,
    sources: Vec<SourceLookup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    merge_lookup_failures: Vec<SourceLookup>,
    missing: Vec<String>,
    kept_filename: bool,
    #[serde(default)]
    selection: Option<crate::domain::diagnostics::ArchiveSelectionReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) content: Option<content::Plan>,
}

impl Report {
    pub(super) async fn respect_locks(
        &mut self,
        app: &Application,
        job: &Job,
        original: &str,
    ) -> Result<()> {
        let Some(plan) = &mut self.content else {
            return Ok(());
        };
        // register_file_read binds the original job key even if the winner
        // has since moved and its old path has been reused.
        let input = app
            .store
            .job_inventory_input(&job.id, original)
            .await?
            .context("archive winner has no inventory ID")?;
        let locked = app
            .store
            .locked_fields(app.inventory_root_key()?, &input.file.id)
            .await?;
        plan.respect_locks(&locked);
        if let Some(selection) = &mut self.selection {
            selection.contributions.clone_from(plan.contributions());
        }
        Ok(())
    }

    pub(super) fn annotate(self, item: &mut JobItem) {
        if let Some(mut selection) = self.selection {
            if matches!(item.status, ItemStatus::Skipped | ItemStatus::Failed) {
                selection.contributions.clear();
            }
            item.details
                .get_or_insert_with(Box::default)
                .archive_selection = Some(selection);
        }
        if self.secondary_numbered {
            item.details.get_or_insert_with(Box::default).collision_kept = true;
        }
        if !self.sources.is_empty() || !self.merge_lookup_failures.is_empty() {
            let sources = &mut item.details.get_or_insert_with(Box::default).sources;
            let mut naming = self.sources;
            if sources.is_empty() {
                *sources = std::mem::take(&mut naming);
            }
            for incoming in naming.into_iter().chain(self.merge_lookup_failures) {
                if let Some(source) = sources
                    .iter_mut()
                    .find(|source| source.catalog == incoming.catalog)
                {
                    if source.outcome == LookupOutcome::NotQueried {
                        *source = incoming;
                    } else if *source != incoming {
                        for field in incoming.fields {
                            if !source.fields.contains(&field) {
                                source.fields.push(field);
                            }
                        }
                        for error in incoming.errors {
                            if !source.errors.contains(&error) {
                                source.errors.push(error);
                            }
                        }
                    }
                } else {
                    sources.push(incoming);
                }
            }
        }
        if !self.missing.is_empty() {
            if self.kept_filename
                && matches!(item.status, ItemStatus::Updated | ItemStatus::Unchanged)
            {
                item.reason = Some("filename_preserved".to_owned());
            }
            item.missing = self.missing;
        }
    }
}

impl State {
    fn withdraw(&mut self, job: &Job, name: &str, input: &Arc<Input>) {
        if input.release.is_some()
            && self.pending.contains(name)
            && self
                .inputs
                .get(name)
                .is_some_and(|active| Arc::ptr_eq(active, input))
        {
            let mut rejected = input.as_ref().clone();
            rejected.release = None;
            rejected.peer_source = None;
            self.update(job, name, Some(Arc::new(rejected)));
        }
    }

    fn update(&mut self, job: &Job, original: &str, input: Option<Arc<Input>>) {
        let previous = self.inputs.remove(original);
        self.graph.finish(original, previous.as_deref());
        if let Some(input) = input {
            self.unsettled.remove(original);
            self.graph.insert(original, &input);
            self.inputs.insert(original.to_owned(), input);
        } else {
            self.graph.reserve_unread(original);
            self.unsettled.insert(original.to_owned(), Vec::new());
        }
        self.assignments = groups::group(
            &self.inputs,
            &job.directory,
            job.archive_music.as_ref().expect("archive job"),
        );
    }
}

impl MusicRun {
    async fn peer_allowed(
        &self,
        app: &Application,
        job: &Job,
        original: &str,
        input: &Input,
        assignment: Option<&Assignment>,
    ) -> Result<bool> {
        let Some(proof) = self.evidence.get(original) else {
            return Ok(true);
        };
        if !proof.applies(input) {
            return Ok(false);
        }
        let Some(Assignment::Album(edition)) = assignment else {
            return Ok(false);
        };
        // A weak input compatible with two conflicting MBIDs is assigned to
        // neither group. The destination alone cannot authorize either one.
        let source = |name: &str| !self.evidence.contains_key(name);
        {
            let state = self.state.lock().unwrap();
            if state.unknown_member(input, false) {
                return Err(wait());
            }
            if edition
                .members
                .iter()
                .any(|(name, candidate)| source(name) && !peers::complementary(candidate, input))
            {
                return Ok(false);
            }
            if edition
                .members
                .iter()
                .any(|(name, _)| source(name) && state.pending.contains(name))
            {
                return Ok(true);
            }
        }
        // The only originating member may have completed before cancellation.
        // Check the committed output itself instead of guessing from its name.
        let moves = app.store.job_file_moves(&job.id).await?;
        for (name, _, output, expected) in moves {
            if !source(&name) {
                continue;
            }
            let root = app.root.clone();
            let read =
                spawn_blocking(move || super::read_album_media(&root, &output, &expected, None))
                    .await?;
            let (media, _) = match read {
                Ok(value) => value,
                Err(error)
                    if error.is::<discovery::ScanReadBusy>()
                        || error.is::<discovery::ReadChanged>() =>
                {
                    return Err(Deferred::busy_path(&name));
                }
                Err(_) => continue,
            };
            if let Some(cache) = media.cache
                && let Some(release) =
                    crate::domain::organization::release_identities(&cache.albums).first()
                && release.usable()
                && input.release.as_ref().is_some_and(|current| {
                    ReleaseIdentity::compatible_set([
                        &proof.release,
                        &proof.source,
                        current,
                        release,
                    ])
                })
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn new(
        inputs: BTreeMap<String, Arc<Input>>,
        paths: &[String],
        job: &Job,
        options: &MusicArchiveOptions,
        evidence: BTreeMap<String, Evidence>,
        unsettled: BTreeMap<String, Vec<ReleaseIdentity>>,
    ) -> Self {
        let mut graph = dependencies::Dependencies::default();
        for path in paths {
            if !inputs.contains_key(path) {
                graph.reserve_unread(path);
            }
        }
        for (original, input) in &inputs {
            graph.insert(original, input);
        }
        let assignments = groups::group(&inputs, &job.directory, options);
        let state = State {
            pending: paths.iter().cloned().collect(),
            unsettled,
            assignments,
            inputs,
            graph,
        };
        Self {
            state: Arc::new(Mutex::new(state)),
            known: scope::Known::default(),
            evidence,
            selections: Mutex::new(selection::Selections::default()),
            selection_planned: AtomicBool::new(false),
            sidecar_dependencies: Mutex::default(),
            track_sidecars: options
                .tracks
                .as_ref()
                .is_some_and(|rule| rule.primary_output().sidecars.is_some()),
        }
    }

    fn register_publication_partition(&self, paths: &[String]) {
        let has_sidecars = {
            let state = self.state.lock().unwrap();
            paths.iter().any(|path| {
                state.inputs.get(path).is_some_and(|input| {
                    input.branch == Some(MusicBranch::Album)
                        || self.track_sidecars && input.branch == Some(MusicBranch::Track)
                })
            })
        };
        if !has_sidecars {
            return;
        }
        let mut dependencies = self.sidecar_dependencies.lock().unwrap();
        let group = dependencies.next;
        dependencies.next += 1;
        dependencies
            .by_path
            .extend(paths.iter().cloned().map(|path| (path, group)));
        dependencies.groups.insert(
            group,
            SidecarGroup {
                paths: paths.to_vec(),
                remaining: paths.len(),
            },
        );
    }

    pub(in crate::application) fn has_sidecar_dependency(&self, original: &str) -> bool {
        self.sidecar_dependencies
            .lock()
            .unwrap()
            .by_path
            .contains_key(original)
    }

    pub(in crate::application) fn confirm_publication_path(
        &self,
        original: &str,
    ) -> Option<Vec<String>> {
        let mut dependencies = self.sidecar_dependencies.lock().unwrap();
        let group = dependencies.by_path.remove(original)?;
        let pending = dependencies
            .groups
            .get_mut(&group)
            .expect("registered publication partition");
        pending.remaining -= 1;
        if pending.remaining == 0 {
            return dependencies.groups.remove(&group).map(|group| group.paths);
        }
        None
    }

    pub(in crate::application) fn finish(&self, original: &str) {
        let mut state = self.state.lock().unwrap();
        if state.pending.remove(original) {
            state.unsettled.remove(original);
            let input = state.inputs.get(original).cloned();
            state.graph.finish(original, input.as_deref());
        }
    }

    async fn input(
        &self,
        app: &Application,
        job: &Job,
        original: &str,
        path: String,
        identity: FileIdentity,
    ) -> Result<Option<Arc<Input>>> {
        if !app.source_path_owned(job, &path).await? {
            let item = super::excluded_archive_path(original, &path);
            app.put_input_item(&job.id, original, item).await?;
            return Ok(None);
        }
        let saved = self.state.lock().unwrap().inputs.get(original).cloned();
        if let Some(saved) = saved
            && saved.member.path == path
            && saved.member.identity == identity
        {
            let root = app.root.clone();
            let check = saved.clone();
            let observed = spawn_blocking(move || {
                discovery::observe_file(&root, &check.member.path, &check.member.identity)
            })
            .await?;
            if observed.as_ref().ok() == Some(&saved.member.observed) {
                return Ok(Some(saved));
            }
        }
        // Re-reading a changed route can widen its possible destinations.
        // Wait for the other sealed groups to finish planning before a
        // changed input starts a new route.
        if !self.selection_planned.load(Ordering::Acquire) {
            return Err(wait());
        }
        let options = job
            .archive_music
            .as_ref()
            .context("Missing archive options")?;
        let mut input = app
            .read_music_input(job, options, original, path, identity, true)
            .await?;
        if let Some(proof) = self.evidence.get(original)
            && let Some(input) = &mut input
        {
            proof.restrict_membership(app, job, input).await?;
        }
        let input = input.map(Arc::new);
        let mut state = self.state.lock().unwrap();
        state.pending.insert(original.to_owned());
        state.update(job, original, input.clone());
        Ok(input)
    }

    // Re-establish the group from current evidence after a slow online lookup
    // or an editor's exchange. Never let the old edition authorize a move.
    async fn check_members(
        &self,
        app: &Application,
        job: &Job,
        edition: &Arc<Edition>,
    ) -> Result<()> {
        let members = {
            let state = self.state.lock().unwrap();
            edition
                .members
                .iter()
                .filter(|(name, _)| state.pending.contains(name))
                .cloned()
                .collect()
        };
        if let Some(stale) = dependencies::changed_input(app, members).await? {
            if !app.store.has_input_item(&job.id, &stale).await? {
                let mut state = self.state.lock().unwrap();
                if state.pending.contains(&stale)
                    && matches!(state.assignments.get(&stale),Some(Assignment::Album(assigned)) if Arc::ptr_eq(assigned,edition))
                {
                    state.update(job, &stale, None);
                }
            } else {
                self.finish(&stale);
            }
            return Err(wait());
        }
        Ok(())
    }

    pub(in crate::application) async fn process(
        &self,
        app: &Application,
        job: &Job,
        original: String,
        path: String,
        identity: FileIdentity,
    ) -> Result<()> {
        let planning = app
            .telemetry
            .active_stage(&job.id, JobPhase::PlanningArchive);
        let Some(input) = self.input(app, job, &original, path, identity).await? else {
            return Ok(());
        };
        queue::check_cancelled()?;
        let member = &input.member;
        if let Some(issue) = self.selection_issue(&original) {
            return app
                .put_observed_item(
                    &job.id,
                    &original,
                    member.file_id.as_deref(),
                    issue.item(member.path.clone()),
                )
                .await;
        }
        if input.branch.is_some() {
            let root = app.root.clone();
            let path = member.path.clone();
            let ignored = job.output_ignore();
            let evidence = queue::interruptible(queue::spawn_publication(move || {
                strict::verify_lyrics(&root, &path, &ignored)
            }))
            .await??;
            if let Err(error) = evidence {
                if error.is::<discovery::ReadChanged>()
                    || error.is::<crate::infrastructure::filesystem::activity::MoveBusy>()
                {
                    return Err(Deferred::busy_path(&member.path));
                }
                let issue = failures::Issue::read(&member.path, error)?;
                return app
                    .put_observed_item(
                        &job.id,
                        &original,
                        member.file_id.as_deref(),
                        issue.item(member.path.clone()),
                    )
                    .await;
            }
        }
        let invalid = self.selection_current(app, job, &original).await?;
        if !self.selection_matches_winner(&original, &input) || !invalid.is_empty() {
            let mut item = if !invalid.is_empty() && !invalid.contains(&member.path) {
                failures::Issue::blocked(invalid).item(member.path.clone())
            } else {
                JobItem::failed(member.path.clone(), "archive_selection_changed").with_file_error(
                    FileErrorStage::Verify,
                    "A candidate changed after comparison".into(),
                )
            };
            let report = Report {
                selection: self.selection_report(&original),
                ..Default::default()
            };
            report.annotate(&mut item);
            return app
                .put_observed_item(&job.id, &original, input.member.file_id.as_deref(), item)
                .await;
        }
        let (cycle, assignment) = {
            let mut state = self.state.lock().unwrap();
            (
                state.new_route(&original),
                state.assignments.get(&original).cloned(),
            )
        };
        // Members share the same folder registration and naming proof. Let
        // just one observe and advance it while unrelated releases continue.
        let _writer = match &assignment {
            Some(Assignment::Album(edition)) => Some(match edition.writer.try_lock() {
                Ok(guard) => guard,
                Err(_) => {
                    let mut admission = crate::application::telemetry::HttpAdmission::start().await;
                    queue::interruptible(admission.wait(edition.writer.lock())).await?
                }
            }),
            _ => None,
        };
        let mut report = Report {
            selection: self.selection_report(&original),
            content: self.selection_content(&original),
            merge_lookup_failures: self.selection_lookup_failures(&original),
            ..Default::default()
        };
        if let Some(Assignment::Album(edition)) = &assignment {
            let current = matches!(
                self.state.lock().unwrap().assignments.get(&original),
                Some(Assignment::Album(active)) if Arc::ptr_eq(active, edition)
            );
            let relocated =
                disposition::moved_inputs(app, job, &original, &edition.members).await?;
            if !current || !recheck_peers(app, job, &self.state, edition, &relocated).await? {
                return Err(wait());
            }
        }
        let plan = if !self
            .peer_allowed(app, job, &original, &input, assignment.as_ref())
            .await?
        {
            // A peer without an authorized source still occupies its edition.
            // Dropping it here would turn an ambiguous source into a unique
            // match for whichever conflicting edition happens to run last.
            Err(plan::Error::Template(ArchiveReleaseTrackError::Skipped(
                "archive_peer_changed",
            )))
        } else if cycle {
            Err(plan::Error::Template(ArchiveReleaseTrackError::Skipped(
                "album_dependency_cycle",
            )))
        } else {
            self.plan(app, job, &original, &input, assignment.clone(), &mut report)
                .await
        };
        if matches!(
            plan,
            Ok(_)
                | Err(plan::Error::Template(_)
                    | plan::Error::Ambiguous
                    | plan::Error::LookupExhausted(_))
        ) {
            app.telemetry
                .archive_stage_completed(&job.id, JobPhase::PlanningArchive, &original);
        }
        let path = &member.path;
        let mut item = match plan {
            Ok((ref primary, ref others, _))
                if job.archive_music.as_ref().is_some_and(|options| {
                    std::iter::once(primary)
                        .chain(others)
                        .any(|output| options.is_disposition_path(&output.path))
                }) =>
            {
                JobItem::failed(path.clone(), "archive_disposition_directory").with_file_error(
                    FileErrorStage::Plan,
                    "The planned output overlaps the folder for other copies".into(),
                )
            }
            Ok((primary, others, edition)) => {
                drop(planning);
                let checking = app.telemetry.active_stage(&job.id, JobPhase::CheckingConflicts);
                let permitted = match occupants::permits(app, job, &self.known, &original, &input, &primary).await {
                    Ok(permitted) => permitted,
                    Err(error) => {
                        let issue = failures::Issue::read(path, error)?;
                        return app.put_observed_item(&job.id, &original, member.file_id.as_deref(), issue.item(path.clone())).await;
                    }
                };
                if !permitted {
                    app.telemetry.archive_stage_completed(&job.id, JobPhase::CheckingConflicts, &original);
                    let failed = JobItem::failed(path.clone(), "archive_unknown_target")
                        .with_file_error(FileErrorStage::Plan, format!(
                            "An unverified file occupies the output for {:?}. Run a scan-based archive to check it.",
                            primary.path
                        ));
                    return app.put_observed_item(&job.id, &original, member.file_id.as_deref(), failed).await;
                }
                let disposition = self.prepare_disposition(app, job, &original, &input).await?;
                app.telemetry.archive_stage_completed(&job.id, JobPhase::CheckingConflicts, &original);
                let placement = Placement {
                    primary,
                    others,
                    music: report,
                    validation: Some(Validation {
                        state: self.state.clone(),
                        original: original.clone(),
                        edition,
                        cohort: self.selection_stamps(&original),
                    }),
                    disposition,
                };
                drop(checking);
                let _executing = app.telemetry.active_stage(&job.id, JobPhase::Executing);
                let result = publish_track(app, job, &original, member, placement).await;
                if result.is_ok() {
                    self.finish(&original);
                }
                return result;
            }
            Err(plan::Error::Template(issue)) => {
                let (reason, missing) = match issue {
                    ArchiveReleaseTrackError::Skipped(reason) => (reason, vec![]),
                    ArchiveReleaseTrackError::Missing(fields) => ("missing_tags", fields),
                };
                JobItem {
                    path: original.clone(),
                    actual_path: path.clone(),
                    media: Some(member.media.clone()),
                    status: ItemStatus::Skipped,
                    reason: Some(reason.into()),
                    missing,
                    updated_fields: vec![],
                    links: vec![],
                    details: None,
                }
            }
            Err(plan::Error::Ambiguous) => JobItem::failed(path.clone(), "album_assignment_ambiguous")
                .with_file_error(FileErrorStage::Plan, format!(
                    "Cannot assign {path:?} to a single album. Separate the source sets or enable merging of the same release."
                )),
            Err(plan::Error::LookupExhausted(issue)) => issue.item(path.clone()),
            Err(plan::Error::Runtime(error)) => {
                queue::check_cancelled()?;
                if let Some(wait) = error.downcast_ref::<AlbumLookupWait>() {
                    return Err(Deferred::new("waiting_for_task", wait.delay()).into());
                }
                if error.is::<Deferred>() {
                    return Err(error);
                }
                let detail = error_message(&error.context(format!("Plan archive output for {path:?}")));
                JobItem::failed(path.clone(), "directory_unavailable").with_file_error(FileErrorStage::Plan, detail)
            }
        };
        report.annotate(&mut item);
        app.put_observed_item(&job.id, &original, member.file_id.as_deref(), item)
            .await
    }
}
