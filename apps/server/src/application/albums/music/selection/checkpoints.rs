use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    Application, Decision, Issue, Job, MusicRun, Selections, Stamp, grouping::Group, inspection,
    queue,
};
use crate::{
    application::{albums::music::checkpoints::input_version, sidecars::ContributionPeer},
    domain::organization::MusicBranch,
    infrastructure::storage::ArchiveCheckpoint,
};

const STAGE: &str = "selection";
const GROUP_PREFIX: &str = "group/";
const PATH_PREFIX: &str = "path/";
const PAGE: i64 = 128;

// Membership includes rejected candidates and paths with no report. If the
// group has started publication those paths still belong to its decision.
#[derive(Serialize, Deserialize)]
pub(super) struct FrozenGroup {
    members: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    retained_inputs: BTreeMap<String, Stamp>,
    pub(super) decisions: BTreeMap<String, Decision>,
}

fn group_key(paths: &[String]) -> Result<String> {
    let membership = serde_json::to_vec(paths)?;
    Ok(format!(
        "{GROUP_PREFIX}{}",
        blake3::hash(&membership).to_hex()
    ))
}

pub(in crate::application::albums::music) async fn published_selections(
    app: &Application,
    job: &Job,
) -> Result<Selections> {
    let mut selections = Selections::default();
    let mut anchors = app.store.archive_selection_anchors(&job.id).await?;
    // Resolve through the latest path binding. After a wholly unpublished
    // group splits, an old group row remains reusable for its own version.
    // A publication belonging to the replacement must not anchor that row.
    let mut groups = BTreeMap::<String, (String, String)>::new();
    let mut after = PATH_PREFIX.to_owned();
    loop {
        queue::check_cancelled()?;
        let page = app
            .store
            .archive_checkpoint_page(&job.id, STAGE, Some(&after), PAGE)
            .await?;
        let Some(last) = page.last() else { break };
        after.clone_from(&last.key);
        for row in page {
            let Some(path) = row.key.strip_prefix(PATH_PREFIX) else {
                continue;
            };
            if let Some(group) = serde_json::from_str::<Option<String>>(&row.payload)? {
                if anchors.remove(path) {
                    let (version, _) = groups
                        .entry(group)
                        .or_insert_with(|| (row.version.clone(), path.to_owned()));
                    ensure!(
                        *version == row.version,
                        "inconsistent archive selection bindings"
                    );
                }
                selections
                    .binding_versions
                    .insert(path.to_owned(), row.version);
            }
        }
    }
    if groups.len() < PAGE as usize {
        for (key, (version, root)) in groups {
            queue::check_cancelled()?;
            let row = app
                .store
                .archive_checkpoint(&job.id, STAGE, &key)
                .await?
                .context("missing anchored archive selection group")?;
            install_published(&mut selections, row, &version, &root)?;
        }
    } else {
        let mut after = GROUP_PREFIX.to_owned();
        while !groups.is_empty() {
            queue::check_cancelled()?;
            let page = app
                .store
                .archive_checkpoint_page(&job.id, STAGE, Some(&after), PAGE)
                .await?;
            let Some(last) = page.last() else { break };
            after.clone_from(&last.key);
            for row in page {
                if let Some((version, root)) = groups.remove(&row.key) {
                    install_published(&mut selections, row, &version, &root)?;
                }
            }
            if !after.starts_with(GROUP_PREFIX) {
                break;
            }
        }
        ensure!(
            groups.is_empty(),
            "missing anchored archive selection group"
        );
    }
    Ok(selections)
}

fn install_published(
    selections: &mut Selections,
    row: ArchiveCheckpoint,
    version: &str,
    root: &str,
) -> Result<()> {
    ensure!(
        row.version == version,
        "archive selection group version differs from its binding"
    );
    let group: FrozenGroup = serde_json::from_str(&row.payload)?;
    ensure!(
        group.members.iter().any(|path| path == root),
        "archive selection group omits an anchored path"
    );
    let key: Arc<str> = row.key.into();
    let root: Arc<str> = root.into();
    for path in group.members {
        ensure!(
            selections
                .anchored
                .insert(path, (key.clone(), root.clone()))
                .is_none(),
            "anchored archive selection groups overlap"
        );
    }
    selections.anchored_stamps.extend(group.retained_inputs);
    selections.install(group.decisions);
    Ok(())
}

impl Selections {
    pub(in crate::application::albums::music) fn protects_path(&self, path: &str) -> bool {
        self.anchored.contains_key(path)
    }
}

pub(super) async fn load_for_path(
    app: &Application,
    job: &Job,
    path: &str,
) -> Result<Option<FrozenGroup>> {
    let Some(binding) = app
        .store
        .archive_checkpoint(&job.id, STAGE, &format!("{PATH_PREFIX}{path}"))
        .await?
    else {
        return Ok(None);
    };
    let Some(key) = serde_json::from_str::<Option<String>>(&binding.payload)? else {
        return Ok(None);
    };
    let row = app
        .store
        .archive_checkpoint(&job.id, STAGE, &key)
        .await?
        .context("missing archive selection for path binding")?;
    ensure!(
        row.version == binding.version,
        "archive selection path binding changed"
    );
    let group: FrozenGroup = serde_json::from_str(&row.payload)?;
    ensure!(
        group.members.iter().any(|member| member == path),
        "archive selection group omits its bound path"
    );
    Ok(Some(group))
}

struct Versions {
    files: BTreeMap<String, Option<String>>,
    issues: BTreeMap<String, Decision>,
    digest: String,
}

impl Versions {
    fn capture(
        root: &Path,
        ignored: &dyn Fn(&str) -> bool,
        paths: &[String],
        group: &Group,
    ) -> Result<Self> {
        let mut files = BTreeMap::new();
        let mut issues = BTreeMap::new();
        for (path, input) in &group.inputs {
            queue::check_cancelled()?;
            let version = match input_version(root, input, ignored) {
                Ok(version) => Some(version),
                Err(error) => {
                    issues.insert(
                        path.clone(),
                        Decision::Withheld(Issue::read(&input.member.path, error)?),
                    );
                    None
                }
            };
            files.insert(path.clone(), version);
        }
        // An edition's first available member labels its slots at runtime.
        // An unrelated member completing must leave the slot's version intact.
        let mut slots = group.buckets.values().collect::<Vec<_>>();
        slots.sort_unstable();
        let mut editions = group
            .editions
            .values()
            .map(|edition| {
                edition
                    .members
                    .iter()
                    .map(|(path, _)| path.as_str())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        editions.sort_unstable();
        let physical_paths = group
            .inputs
            .iter()
            .map(|(path, input)| {
                (
                    path,
                    input.branch,
                    &input.member.path,
                    &input.member.observed,
                    &input.album,
                )
            })
            .collect::<Vec<_>>();
        let evidence =
            serde_json::to_vec(&(paths, slots, editions, physical_paths, &files, &issues))?;
        Ok(Self {
            files,
            issues,
            digest: blake3::hash(&evidence).to_hex().to_string(),
        })
    }
}

impl MusicRun {
    pub(in crate::application::albums::music) async fn prepare_selection_group(
        &self,
        app: &Application,
        job: &Job,
        paths: &[String],
    ) -> Result<()> {
        let Some(first) = paths.first() else {
            return Ok(());
        };
        queue::check_cancelled()?;
        ensure!(
            paths.windows(2).all(|pair| pair[0] < pair[1]),
            "invalid archive selection group order"
        );
        let options = job.archive_music.as_ref().expect("archive job");
        let routing = {
            let mut selections = self.selections.lock().unwrap();
            let anchored = paths
                .iter()
                .filter_map(|path| selections.anchored.get(path).cloned())
                .collect::<BTreeSet<_>>();
            if !anchored.is_empty() {
                let affects_new_paths = paths.iter().any(|path| !selections.protects_path(path));
                if anchored.len() > 1 || affects_new_paths {
                    // A current route can join several old groups after an
                    // external edit. Their existing intents cannot be changed.
                    let blockers = anchored
                        .iter()
                        .map(|(_, root)| root.to_string())
                        .collect::<Vec<_>>();
                    for path in paths
                        .iter()
                        .filter(|path| !selections.anchored.contains_key(*path))
                        .cloned()
                        .collect::<Vec<_>>()
                    {
                        selections
                            .withheld
                            .insert(path, Issue::blocked(blockers.clone()));
                    }
                    tracing::warn!(job = %job.id, first, %affects_new_paths, ?blockers, "current archive selection overlaps independently frozen decisions");
                }
                drop(selections);
                self.release_loser_paths(paths);
                tracing::trace!(job = %job.id, group = first, members = paths.len(), anchored = true, "reused archive selection");
                return Ok(());
            }
            selections
                .routing
                .clone()
                .context("archive selection groups were not closed before preparation")?
        };
        let group = Arc::new(routing.group(paths, options));
        if !group.needs_selection() {
            self.clear_path_binding(app, job, first).await?;
            return Ok(());
        }
        let versions = {
            let group = group.clone();
            let paths = paths.to_vec();
            let root = app.root.clone();
            let ignored = job.output_ignore();
            queue::interruptible(queue::spawn_publication(move || {
                Versions::capture(&root, &ignored, &paths, &group)
            }))
            .await???
        };
        let key = group_key(paths)?;
        let saved = app.store.archive_checkpoint(&job.id, STAGE, &key).await?;
        let reused = saved
            .as_ref()
            .is_some_and(|row| row.version == versions.digest);
        let checkpoint = if let Some(row) = saved.filter(|_| reused) {
            let saved: FrozenGroup = serde_json::from_str(&row.payload)?;
            ensure!(
                saved.members == paths,
                "archive selection checkpoint has different members"
            );
            saved
        } else {
            let mut decisions = Box::pin(inspection::inspect_selections(
                &group,
                paths,
                app,
                job,
                options,
                &versions.files,
                versions.issues,
            ))
            .await?;
            decisions.retain(|path, _| paths.binary_search(path).is_ok());
            let mut decided = BTreeSet::new();
            for (path, decision) in &decisions {
                decided.insert(path.as_str());
                if let Decision::Selection(cohort) = decision {
                    decided.extend(
                        cohort
                            .report
                            .candidates
                            .iter()
                            .map(|peer| peer.path.as_str()),
                    );
                }
            }
            let retained_inputs = paths
                .iter()
                .filter(|path| !decided.contains(path.as_str()))
                .filter_map(|path| Some((path.clone(), Stamp::new(group.inputs.get(path)?))))
                .collect();
            FrozenGroup {
                members: paths.to_vec(),
                retained_inputs,
                decisions,
            }
        };
        let peers = checkpoint
            .decisions
            .iter()
            .flat_map(|(winner, decision)| {
                let paths = match decision {
                    Decision::Selection(cohort) => cohort.report.candidates.as_slice(),
                    Decision::Withheld(_) => &[],
                };
                paths.iter().filter_map(|peer| {
                    let input = group.inputs.get(&peer.path)?;
                    (input.branch == Some(MusicBranch::Album)).then_some(ContributionPeer {
                        directory: &input.album,
                        winner,
                        member: &input.member,
                    })
                })
            })
            .collect::<Vec<_>>();
        app.capture_album_contributions(job, &peers, &versions.digest)
            .await?;
        queue::check_cancelled()?;
        let changed_bindings = {
            let selections = self.selections.lock().unwrap();
            paths
                .iter()
                .filter(|&path| selections.binding_versions.get(path) != Some(&versions.digest))
                .cloned()
                .collect::<Vec<_>>()
        };
        save(
            app,
            job,
            &key,
            &versions.digest,
            &checkpoint,
            &changed_bindings,
            reused,
        )
        .await?;
        {
            let mut selections = self.selections.lock().unwrap();
            selections.binding_versions.extend(
                changed_bindings
                    .into_iter()
                    .map(|path| (path, versions.digest.clone())),
            );
            selections.install(checkpoint.decisions);
        }
        self.release_loser_paths(paths);
        if reused {
            tracing::trace!(job = %job.id, group = %key, members = paths.len(), "reused archive selection");
        } else {
            tracing::trace!(job = %job.id, group = %key, members = paths.len(), "computed archive selection");
        }
        Ok(())
    }

    async fn clear_path_binding(&self, app: &Application, job: &Job, path: &str) -> Result<()> {
        let key = format!("{PATH_PREFIX}{path}");
        if self
            .selections
            .lock()
            .unwrap()
            .binding_versions
            .contains_key(path)
        {
            let row = ArchiveCheckpoint {
                key,
                version: "independent".into(),
                payload: "null".into(),
            };
            app.store
                .save_archive_checkpoint_page(&job.id, STAGE, &[row])
                .await?;
            self.selections
                .lock()
                .unwrap()
                .binding_versions
                .remove(path);
        }
        Ok(())
    }

    fn release_loser_paths(&self, paths: &[String]) {
        let losers = {
            let selections = self.selections.lock().unwrap();
            paths
                .iter()
                .filter(|path| selections.losers.contains_key(*path))
                .collect::<Vec<_>>()
        };
        let mut state = self.state.lock().unwrap();
        for path in losers {
            if let Some(input) = state.inputs.get(path).cloned() {
                state.graph.finish(path, Some(&input));
            }
        }
    }
}

async fn save(
    app: &Application,
    job: &Job,
    key: &str,
    version: &str,
    group: &FrozenGroup,
    changed_bindings: &[String],
    reused: bool,
) -> Result<()> {
    let mut rows = Vec::with_capacity(changed_bindings.len() + 1);
    if !reused {
        rows.push(ArchiveCheckpoint {
            key: key.to_owned(),
            version: version.to_owned(),
            payload: serde_json::to_string(group)?,
        });
    }
    let payload = serde_json::to_string(key)?;
    rows.extend(changed_bindings.iter().map(|path| ArchiveCheckpoint {
        key: format!("{PATH_PREFIX}{path}"),
        version: version.to_owned(),
        payload: payload.clone(),
    }));
    app.store
        .save_archive_checkpoint_page(&job.id, STAGE, &rows)
        .await
}

impl Application {
    pub(in crate::application) async fn has_archive_selection_version(
        &self,
        job: &Job,
        path: &str,
        version: &str,
    ) -> Result<bool> {
        Ok(self
            .store
            .archive_checkpoint(&job.id, STAGE, &format!("{PATH_PREFIX}{path}"))
            .await?
            .is_some_and(|row| row.version == version))
    }
}
