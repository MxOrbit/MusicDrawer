mod checkpoints;
mod grouping;
mod inspection;

pub(super) use checkpoints::published_selections;

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{Application, Input, Job, JobItem, MusicRun, content, failures::Issue, strict, wait};
use crate::{
    application::queue,
    domain::{
        diagnostics::{ArchiveSelectionReport, SourceLookup},
        duplicates::matching::{ArchiveIdentity, Candidate},
        jobs::ItemStatus,
        organization::{ArchiveOutput, MusicBranch, music_releases},
        quality::AudioQualityReason,
    },
    infrastructure::{discovery, filesystem::FileIdentity},
};

#[derive(Default)]
pub(super) struct Selections {
    winners: BTreeMap<String, Arc<Cohort>>,
    losers: HashMap<String, String>,
    withheld: BTreeMap<String, Issue>,
    anchored: HashMap<String, (Arc<str>, Arc<str>)>,
    anchored_stamps: BTreeMap<String, Stamp>,
    binding_versions: HashMap<String, String>,
    routing: Option<Arc<grouping::Routing>>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Selection(Box<Cohort>),
    Withheld(Issue),
}

#[derive(Serialize, Deserialize)]
struct Cohort {
    report: ArchiveSelectionReport,
    stamps: BTreeMap<String, Stamp>,
    content: Option<content::Plan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lookup_failures: Vec<SourceLookup>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Stamp {
    path: String,
    file_id: Option<String>,
    identity: String,
    version: String,
    changed: (i64, i64),
    file: FileIdentity,
    contents: Option<String>,
}

impl Stamp {
    fn new(input: &Input) -> Self {
        let observation = &input.member.observed;
        Self {
            path: input.member.path.clone(),
            file_id: input.member.file_id.clone(),
            identity: observation.identity.clone(),
            version: observation.version.clone(),
            changed: observation.changed,
            file: input.member.identity.clone(),
            contents: None,
        }
    }

    fn matches(&self, input: &Input) -> bool {
        let observation = &input.member.observed;
        self.identity == observation.identity
            && self.version == observation.version
            && self.changed == observation.changed
    }

    fn current(&self, root: &std::path::Path, ignored: &dyn Fn(&str) -> bool) -> Result<bool> {
        let observation = discovery::observe_file(root, &self.path, &self.file)?;
        if self.identity != observation.identity
            || self.version != observation.version
            || self.changed != observation.changed
        {
            return Ok(false);
        }
        self.contents.as_ref().map_or(Ok(true), |contents| {
            Ok(strict::stamp_in_scope(root, &self.path, None, ignored)? == *contents)
        })
    }
}

fn identity(input: &Input) -> ArchiveIdentity<'_> {
    let (Some(release), Some(cache)) = (&input.release, &input.member.media.cache) else {
        return if input.branch == Some(MusicBranch::Track)
            && input
                .member
                .media
                .album
                .as_deref()
                .is_none_or(|name| name.trim().is_empty())
        {
            ArchiveIdentity::Single
        } else {
            ArchiveIdentity::Unverified
        };
    };
    let Ok(tracks) = music_releases(&cache.albums) else {
        return ArchiveIdentity::Unverified;
    };
    let Some(track) = tracks
        .iter()
        .find(|track| track.slot() == input.member.slot)
    else {
        return ArchiveIdentity::Unverified;
    };
    if !release.usable() {
        return ArchiveIdentity::Unverified;
    }
    ArchiveIdentity::VerifiedRelease {
        release,
        disc: track.disc().or_else(|| (!track.multi_disc()).then_some(1)),
        track: track.track(),
    }
}

fn keeps_all_releases(winner: &Input, loser: &Input) -> bool {
    let releases = |input: &Input| {
        let tags = &input.member.media.cache.as_ref()?.albums;
        let tracks = music_releases(tags).ok()?;
        Some(tracks)
    };
    // Unalbum tracks are compared by title, artist, duration and audio. For
    // album-tagged inputs every alternate slot needs its own retained member.
    if matches!(identity(loser), ArchiveIdentity::Single) {
        return true;
    }
    let (Some(kept), Some(other)) = (releases(winner), releases(loser)) else {
        return false;
    };
    other.iter().all(|track| {
        kept.iter().any(|candidate| {
            track.release().same_release(candidate.release())
                && track.disc() == candidate.disc()
                && track.track() == candidate.track()
        })
    })
}

pub(super) fn ranks_above_without_lyrics(audio: &Candidate, other: &Candidate) -> bool {
    let (audio, other) = (audio.quality(), other.quality());
    let (order, reason) = audio.compare(&other);
    // Both reads must establish decodable audio. Neither the missing lyric
    // nor an arbitrary tie-break can resolve a withheld decision.
    audio.decodable
        && other.decodable
        && order.is_gt()
        && !matches!(
            reason,
            AudioQualityReason::ValidLyrics | AudioQualityReason::StableOrder
        )
}

impl Selections {
    fn install(&mut self, rows: BTreeMap<String, Decision>) {
        for (path, decision) in rows {
            match decision {
                Decision::Selection(group) => {
                    self.losers.extend(
                        group
                            .report
                            .candidates
                            .iter()
                            .map(|peer| (peer.path.clone(), path.clone())),
                    );
                    self.winners.insert(path, Arc::from(group));
                }
                Decision::Withheld(issue) => {
                    self.withheld.insert(path, issue);
                }
            }
        }
    }
}

pub(super) async fn check_stamps(
    app: &Application,
    job: &Job,
    winner: &str,
    stamps: &[Stamp],
) -> Result<Vec<String>> {
    if stamps.is_empty() {
        return Ok(vec![]);
    }
    let root = app.root.clone();
    let stamps = stamps.to_vec();
    let ignored = job.output_ignore();
    let changed = queue::interruptible(queue::spawn_publication(move || {
        stamps
            .into_iter()
            .filter(|stamp| !stamp.current(&root, &ignored).unwrap_or(false))
            .collect::<Vec<_>>()
    }))
    .await??;
    let mut invalid = Vec::new();
    for stamp in changed {
        if !app
            .archive_loser_disposed(job, winner, &stamp.path, &stamp.file)
            .await?
        {
            invalid.push(stamp.path);
        }
    }
    Ok(invalid)
}

impl MusicRun {
    pub(super) fn selection_report(&self, path: &str) -> Option<ArchiveSelectionReport> {
        Some(
            self.selections
                .lock()
                .unwrap()
                .winners
                .get(path)?
                .report
                .clone(),
        )
    }

    pub(super) fn selection_content(&self, path: &str) -> Option<content::Plan> {
        self.selections
            .lock()
            .unwrap()
            .winners
            .get(path)?
            .content
            .clone()
    }

    pub(super) fn selection_lookup_failures(&self, path: &str) -> Vec<SourceLookup> {
        self.selections
            .lock()
            .unwrap()
            .winners
            .get(path)
            .map(|cohort| cohort.lookup_failures.clone())
            .unwrap_or_default()
    }

    pub(super) fn selection_issue(&self, path: &str) -> Option<Issue> {
        self.selections.lock().unwrap().withheld.get(path).cloned()
    }

    pub(super) fn selection_stamps(&self, path: &str) -> Vec<Stamp> {
        self.selections
            .lock()
            .unwrap()
            .winners
            .get(path)
            .map(|group| group.stamps.values().cloned().collect())
            .unwrap_or_default()
    }

    pub(super) fn selection_matches_winner(&self, path: &str, input: &Input) -> bool {
        let selections = self.selections.lock().unwrap();
        if let Some(group) = selections.winners.get(path) {
            return group.stamps[path].matches(input);
        }
        if let Some(stamp) = selections.anchored_stamps.get(path) {
            return stamp.matches(input);
        }
        selections
            .routing
            .as_ref()
            .is_none_or(|routing| routing.matches(path, input))
    }

    pub(super) async fn selection_current(
        &self,
        app: &Application,
        job: &Job,
        winner: &str,
    ) -> Result<Vec<String>> {
        check_stamps(app, job, winner, &self.selection_stamps(winner)).await
    }

    pub(in crate::application) async fn record_other_copy(
        &self,
        app: &Application,
        job: &Job,
        original: &str,
    ) -> Result<bool> {
        use super::disposition::Outcome;

        let group = {
            let selections = self.selections.lock().unwrap();
            let Some(name) = selections.losers.get(original) else {
                return Ok(false);
            };
            selections.winners[name].clone()
        };
        let name = &group.report.winner;
        if !app.store.has_input_item(&job.id, name).await? {
            return Err(wait());
        }
        let saved = &group.stamps[original];
        if app.store.has_input_item(&job.id, original).await? {
            super::disposition::acknowledge(app, job, name, &saved.path).await?;
            return Ok(true);
        }
        let outcome = super::disposition::outcome(app, job, name, &saved.path).await?;
        if outcome == Outcome::Pending {
            return Err(wait());
        }
        put_other_copy(app, job, original, &group, outcome).await?;
        super::disposition::acknowledge(app, job, name, &saved.path).await?;
        Ok(true)
    }

    pub(super) async fn prepare_disposition(
        &self,
        app: &Application,
        job: &Job,
        original: &str,
        input: &Input,
    ) -> Result<Option<super::disposition::Plan>> {
        use super::disposition::{Plan, VerifiedUnit};
        use crate::domain::organization::LoserDisposition;

        let group = self
            .selections
            .lock()
            .unwrap()
            .winners
            .get(original)
            .cloned();
        let Some(group) = group else {
            return Ok(None);
        };
        if group.report.candidates.is_empty() {
            return Ok(None);
        }
        let options = job.archive_music.as_ref().expect("archive job");
        let Some(branch) = input.branch else {
            return Ok(None);
        };
        let selection = options
            .unit_selection(branch)
            .expect("active archive rule")
            .clone();
        let output = match branch {
            MusicBranch::Album => options.albums.as_ref().expect("active album rule").output,
            MusicBranch::Track => options.tracks.as_ref().expect("active track rule").output,
        };
        if output != ArchiveOutput::Move || selection.disposition == LoserDisposition::Keep {
            return Ok(None);
        }
        let members = {
            let state = self.state.lock().unwrap();
            group
                .report
                .candidates
                .iter()
                .filter_map(|peer| {
                    let member = state.inputs.get(&peer.path)?;
                    if selection.disposition == LoserDisposition::Delete
                        && (!keeps_all_releases(input, member)
                            || group
                                .content
                                .as_ref()
                                .is_some_and(|plan| plan.protects(&member.member.path)))
                    {
                        return None;
                    }
                    group.stamps[&peer.path]
                        .matches(member)
                        .then_some(member.clone())
                })
                .collect::<Vec<_>>()
        };
        if !group.stamps[original].matches(input) {
            return Ok(None);
        }
        let root = app.root.clone();
        let winner = input.member.clone();
        tokio::task::spawn_blocking(move || {
            let Some(winner) =
                VerifiedUnit::capture(&root, &winner.path, &winner.identity, &winner.observed)?
            else {
                return Ok(None);
            };
            let mut losers = Vec::new();
            for candidate in members {
                let member = &candidate.member;
                if let Some(loser) =
                    VerifiedUnit::capture(&root, &member.path, &member.identity, &member.observed)?
                {
                    losers.push(loser);
                }
            }
            Ok(Plan::new(output, &selection, winner, losers))
        })
        .await?
    }
}

async fn put_other_copy(
    app: &Application,
    job: &Job,
    original: &str,
    group: &Cohort,
    outcome: super::disposition::Outcome,
) -> Result<()> {
    use super::disposition::Outcome;

    let saved = &group.stamps[original];
    let (path, status, mut reason, mut file_id) = match &outcome {
        Outcome::Pending => return Err(wait()),
        Outcome::Kept => (
            saved.path.clone(),
            ItemStatus::Skipped,
            "archive_other_copy",
            saved.file_id.as_deref(),
        ),
        Outcome::Protected(_) => (
            saved.path.clone(),
            ItemStatus::Skipped,
            "automation_ignored",
            saved.file_id.as_deref(),
        ),
        Outcome::Moved(path) => (
            path.clone(),
            ItemStatus::Updated,
            "archive_copy_moved",
            saved.file_id.as_deref(),
        ),
        Outcome::Deleted => (
            saved.path.clone(),
            ItemStatus::Updated,
            "archive_copy_deleted",
            None,
        ),
    };
    let mut failed_evidence = None;
    if status == ItemStatus::Skipped {
        let root = app.root.clone();
        let stamp = saved.clone();
        let ignored = job.output_ignore();
        let current = queue::interruptible(queue::spawn_publication(move || {
            stamp.current(&root, &ignored)
        }))
        .await??;
        match current {
            Ok(true) => {}
            Err(error) if error.is::<crate::infrastructure::filesystem::lyrics::Conflict>() => {
                failed_evidence = Some(Issue::read(&saved.path, error)?);
            }
            _ => {
                reason = "archive_selection_changed";
                file_id = None;
            }
        }
    }
    let winner_succeeded = app
        .store
        .archive_disposition_winner(&job.id, &group.report.winner)
        .await?
        .is_some_and(|(_, status, pending)| {
            !pending && matches!(status.as_str(), "updated" | "unchanged")
        });
    let mut item = if let Some(issue) = failed_evidence {
        issue.item(path)
    } else if reason == "archive_other_copy" && !winner_succeeded {
        Issue::blocked(vec![group.report.winner.clone()]).item(path)
    } else {
        let mut item = JobItem::failed(path, reason);
        item.status = status;
        item
    };
    if let Outcome::Protected(issue) = outcome {
        item = item.with_file_error(issue.stage, issue.message);
    }
    let mut report = group.report.clone();
    if !winner_succeeded {
        report.contributions.clear();
    } else if !report.contributions.is_empty()
        && let Some(id) = group.stamps[&report.winner].file_id.as_ref()
    {
        // The frozen selection predates publication-time field locks. Use
        // the winner's committed result even if the locks have changed again.
        let key = app.inventory_root_key()?;
        let rows = app
            .store
            .job_records(key, &job.id, std::slice::from_ref(id))
            .await?;
        if let Some(row) = rows.iter().find(|row| row.result.path == report.winner)
            && let Some(actual) = app
                .store
                .job_file_details(key, &job.id, &row.id)
                .await?
                .and_then(|details| details.archive_selection)
        {
            report.contributions = actual.contributions;
        }
    }
    let details = item.details.get_or_insert_with(Box::default);
    details.archive_selection = Some(report);
    details.sources.clone_from(&group.lookup_failures);
    app.put_observed_item(&job.id, original, file_id, item)
        .await
}

pub(super) async fn repair_other_copy(
    app: &Application,
    job: &Job,
    winner: &str,
    source: &str,
    outcome: super::disposition::Outcome,
) -> Result<()> {
    let mut checkpoint = checkpoints::load_for_path(app, job, winner)
        .await?
        .context("missing frozen archive selection for disposition repair")?;
    let Some(Decision::Selection(group)) = checkpoint.decisions.remove(winner) else {
        anyhow::bail!("disposition repair requires a frozen archive winner");
    };
    let peer = group
        .report
        .candidates
        .iter()
        .find(|peer| {
            group
                .stamps
                .get(&peer.path)
                .is_some_and(|saved| saved.path == source)
        })
        .context("missing frozen loser for disposition repair")?;
    put_other_copy(app, job, &peer.path, &group, outcome).await
}
