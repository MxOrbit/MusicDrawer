use super::*;
use crate::{
    application::albums::has_automation_exclusions,
    domain::{
        diagnostics::{FileError, FileErrorStage},
        organization::{ReleaseIdentity, archive_release_track},
    },
    infrastructure::{discovery, filesystem::attachments::DiscLayout},
};

type ChangeTimes = BTreeMap<String, (i64, i64)>;

pub(super) fn sheet_scope(job: &Job) -> Result<Option<String>> {
    let Some(options) = &job.archive_music else {
        return Ok(None);
    };
    if options
        .albums
        .as_ref()
        .is_some_and(|rule| rule.output != ArchiveOutput::Move)
        || options
            .tracks
            .as_ref()
            .is_some_and(|rule| rule.output != ArchiveOutput::Move)
    {
        return Ok(Some(serde_json::to_string(options)?));
    }
    let scope = (
        options.albums.is_some(),
        options
            .albums
            .as_ref()
            .and_then(|rule| rule.destination.as_deref()),
        options.tracks.is_some(),
        options
            .tracks
            .as_ref()
            .and_then(|rule| rule.destination.as_deref()),
        options
            .tracks
            .as_ref()
            .is_some_and(|rule| rule.include_album_tracks),
    );
    Ok(Some(serde_json::to_string(&scope)?))
}

#[derive(Serialize, Deserialize)]
pub(super) struct Inputs {
    pub(super) selected: Option<BTreeSet<String>>,
    pub(super) captured: ChangeTimes,
    #[serde(flatten)]
    layout: DiscLayout,
    pub(super) album: bool,
    #[serde(default)]
    pub(super) folder: Option<Box<FolderPlan>>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Evidence {
    changed: ChangeTimes,
    #[serde(default)]
    target_members: BTreeMap<String, (FileIdentity, (i64, i64))>,
    #[serde(flatten)]
    layout: DiscLayout,
    album: bool,
    #[serde(default)]
    folder: Option<Box<FolderPlan>>,
    issue: Option<String>,
}

#[derive(Default, Deserialize)]
struct Registration {
    #[serde(default)]
    discs: Vec<String>,
    #[serde(default)]
    disc_templates: Vec<String>,
    #[serde(default)]
    release: Option<ReleaseIdentity>,
}

pub(super) fn folder_release(folder: &FolderPlan) -> Result<ReleaseIdentity> {
    let row: Registration = serde_json::from_str(
        folder
            .output
            .evidence
            .as_deref()
            .context("Missing album evidence")?,
    )?;
    row.release.context("Missing verified release")
}

impl Application {
    pub(in crate::application) async fn protected_cue_dependency(
        &self,
        job: &Job,
        source: &str,
        destination: Option<(&str, Option<&str>)>,
    ) -> Result<Option<FileError>> {
        if !has_automation_exclusions(job) {
            return Ok(None);
        }
        let directory = self.sidecar_directory(job, source).await?;
        let layout = self.capture_source_layout(job, &directory).await?;
        let boundary = std::iter::once(job.directory.as_str())
            .chain(
                job.archive_music
                    .iter()
                    .flat_map(|options| options.target_directories()),
            )
            .filter(|path| contains_path(path, source))
            .max_by_key(|path| path.len())
            .unwrap_or(&directory)
            .to_owned();
        let source = source.to_owned();
        let destination =
            destination.map(|(track, album)| (track.to_owned(), album.map(str::to_owned)));
        let root = self.root.clone();
        let ignored = job.automation_ignore();
        let output_ignored = job.output_ignore();
        spawn_blocking(move || {
            let discs = layout.discover(&root, &directory)?;
            let mut companions = BTreeSet::new();
            for inventory in attachments::album_inventories(&root, &directory, &discs)? {
                companions.extend(
                    inventory
                        .companions()
                        .iter()
                        .filter(|(path, _)| {
                            Path::new(path)
                                .extension()
                                .is_some_and(|extension| extension.eq_ignore_ascii_case("cue"))
                        })
                        .map(|(path, _)| path.clone()),
                );
            }
            let mut sheets = companions.clone();
            for ancestor in Path::new(&source)
                .ancestors()
                .skip(1)
                .filter_map(Path::to_str)
                .take_while(|path| contains_path(&boundary, path))
            {
                sheets.extend(cue::discover_directory(&root, ancestor)?);
            }
            let source_key = normalized_path(&source);
            let identity = filesystem::identity(&root, &source).ok();
            for path in sheets {
                let planned = destination.as_ref().filter(|_| companions.contains(&path));
                if !ignored(&path) && planned.is_none() {
                    continue;
                }
                check_cancelled()?;
                let sheet = cue::capture(&root, &path)?;
                let references = sheet.audio_dependencies();
                if !references.iter().any(|reference| {
                    reference == &source
                        || (normalized_path(reference) == source_key
                            && identity.as_ref().is_some_and(|expected| {
                                filesystem::identity(&root, reference)
                                    .is_ok_and(|actual| &actual == expected)
                            }))
                }) {
                    continue;
                }
                if ignored(&path) {
                    return Ok(Some(FileError {
                        stage: FileErrorStage::Plan,
                        message: format!("Kept {source:?} in place because CUE sheet {path:?} references it and is excluded from this folder automation"),
                    }));
                }
                if let Some((track, album)) = planned
                    && let Some(excluded) = protected_cue_output(
                        &root, &path, &source, track, album.as_deref(), &output_ignored,
                    )?
                {
                    return Ok(Some(FileError {
                        stage: FileErrorStage::Plan,
                        message: format!("Kept {source:?} in place because CUE sheet {path:?} references it and its destination {excluded:?} is excluded from this folder automation"),
                    }));
                }
            }
            Ok(None)
        })
        .await?
    }

    async fn source_layout(
        &self,
        job: &Job,
        directory: &str,
        mut layout: DiscLayout,
    ) -> Result<DiscLayout> {
        if let Some(rule) = job
            .archive_music
            .as_ref()
            .and_then(|options| options.albums.as_ref())
        {
            layout
                .disc_templates
                .extend(crate::application::album_planning::disc_templates(rule));
        }
        if let Some(row) = self
            .store
            .album_by_path(
                self.inventory_root_key()?,
                &crate::application::album_planning::normalized(directory),
            )
            .await?
            && let Some(evidence) = row.evidence
        {
            let prior: Registration = serde_json::from_str(&evidence)?;
            layout.discs.extend(prior.discs);
            layout.disc_templates.extend(prior.disc_templates);
        }
        layout.disc_templates.sort();
        layout.disc_templates.dedup();
        Ok(layout)
    }

    pub(super) async fn guard_album_target(
        &self,
        job: &Job,
        work: &Work,
    ) -> Result<Option<attachments::TargetGuard>> {
        if job.kind != JobKind::ArchiveMusic || work.source == work.target {
            return Ok(None);
        }
        if work.music.is_none() {
            ensure!(
                !work.proofs.is_empty()
                    && work
                        .proofs
                        .iter()
                        .all(|(path, _)| contains_path(&work.target, path)),
                "Missing verified legacy album members at {:?}",
                work.target
            );
        }
        let plan = work
            .music
            .as_ref()
            .and_then(|music| music.folder.as_deref());
        let mut discs = work.target_discs(plan)?;
        let mut templates = plan.map_or_else(Vec::new, |folder| folder.disc_templates().to_vec());
        if let Some(rule) = job
            .archive_music
            .as_ref()
            .and_then(|options| options.albums.as_ref())
        {
            templates.extend(crate::application::album_planning::disc_templates(rule));
        }
        let mut expected = plan
            .and_then(|folder| folder.output.evidence.as_deref())
            .map(serde_json::from_str::<Registration>)
            .transpose()?
            .and_then(|prior| prior.release);
        if let Some(row) = self
            .store
            .album_by_path(
                self.inventory_root_key()?,
                &crate::application::album_planning::normalized(&work.target),
            )
            .await?
            && let Some(evidence) = row.evidence
        {
            let prior = serde_json::from_str::<Registration>(&evidence)?;
            discs.extend(prior.discs);
            templates.extend(prior.disc_templates);
            if expected.is_none() {
                expected = prior.release;
            }
        }
        discs.sort();
        discs.dedup();
        templates.sort();
        templates.dedup();
        let root = self.root.clone();
        let directory = work.target.clone();
        let donor = if let Some(contribution) = &work.contribution {
            let files = contribution
                .verify(self, job, &work.source, &work.target)
                .await?;
            Some((work.source.clone(), contribution.layout.clone(), files))
        } else {
            None
        };
        let source = if donor.is_none() && work.next_path().is_some() {
            let mut layout = work
                .music
                .as_ref()
                .map(|music| music.layout.clone())
                .unwrap_or_default();
            if let Some(plan) = plan {
                layout
                    .disc_templates
                    .extend_from_slice(plan.disc_templates());
            }
            let layout = self.source_layout(job, &work.source, layout).await?;
            let allowed = work
                .proofs
                .iter()
                .chain(&work.excluded_audio)
                .cloned()
                .collect::<BTreeMap<_, _>>();
            Some((work.source.clone(), layout, allowed))
        } else {
            None
        };
        let tracks_only = job
            .archive_music
            .as_ref()
            .is_some_and(|options| options.albums.is_none());
        let protected = work.output.is_some();
        let link = work.output.as_ref().is_some_and(outputs::Output::linked);
        let require_album = !protected
            || work.contribution.is_some()
            || work.music.as_ref().is_some_and(|music| music.album);
        let donated = work
            .contribution
            .as_ref()
            .map(|evidence| evidence.releases.clone());
        let guard = spawn_blocking(move || {
            let mut guard = if link {
                attachments::TargetGuard::capture_links(&root, directory.clone(), discs, templates)?
            } else {
                attachments::TargetGuard::capture(&root, directory.clone(), discs, templates)?
            };
            if let Some((source, layout, allowed)) = source {
                guard.guard_source(&root, source, layout, &allowed)?;
            }
            if let Some((source, layout, files)) = donor {
                let allowed = files
                    .iter()
                    .map(|(path, (identity, _))| (path.clone(), identity.clone()))
                    .collect();
                guard.guard_source(&root, source, layout, &allowed)?;
                for (path, (identity, changed)) in files {
                    ensure!(
                        attachments::file_change_time(&root, &path, &identity)? == changed,
                        "Album contribution source changed at {path:?}"
                    );
                }
            }
            if !require_album {
                return Ok(guard);
            }
            let mut members = Vec::with_capacity(guard.audio().len() + 1);
            let key = expected.as_ref().map(ReleaseIdentity::key);
            members.extend(expected);
            members.extend(donated.into_iter().flatten());
            for (path, identity) in guard.audio() {
                let (media, _) = discovery::read_cached(&root, path, identity, None)?;
                if tracks_only && media.album.is_none() {
                    continue;
                }
                let cache = media
                    .cache
                    .with_context(|| format!("Missing release evidence at {path:?}"))?;
                let track =
                    archive_release_track(path, &cache.albums, key.as_deref()).map_err(|_| {
                        anyhow::anyhow!("Cannot verify destination release at {path:?}")
                    })?;
                ensure!(
                    track.release().usable(),
                    "Insufficient release evidence at {path:?}"
                );
                members.push(track.release().clone());
            }
            ensure!(
                (link && members.is_empty())
                    || ReleaseIdentity::compatible_set(&members) && !members.is_empty(),
                "Conflicting music at {directory:?}"
            );
            anyhow::Ok(guard)
        })
        .await??;
        if let Some(plan) = plan {
            let validated = if link {
                plan.for_link_validation()
            } else {
                plan.clone()
            };
            ensure!(
                plan.target == work.target
                    && plan.output.destination == work.anchor
                    && self.merge_target_valid(&validated).await?,
                "The release in destination {:?} changed before publishing attachments",
                work.target
            );
        }
        Ok(Some(guard))
    }

    pub(super) async fn sidecar_directory(&self, job: &Job, path: &str) -> Result<String> {
        if job.archive_music.is_some()
            && let Some(row) = self.music_registration(path).await?
            && contains_path(&job.directory, &row.directory)
            && contains_path(&row.directory, path)
        {
            return Ok(row.directory);
        }
        Ok(directory_for(job, path))
    }

    pub(super) async fn capture_source_layout(
        &self,
        job: &Job,
        directory: &str,
    ) -> Result<DiscLayout> {
        if job.archive_music.is_some() {
            self.source_layout(job, directory, DiscLayout::default())
                .await
        } else {
            Ok(DiscLayout::default())
        }
    }

    pub(super) async fn captured_directory(&self, job: &Job, path: &str) -> Result<String> {
        let fallback = directory_for(job, path);
        if job.archive_music.is_none() || self.store.has_job_sidecars(&job.id, &fallback).await? {
            return Ok(fallback);
        }
        let mut ancestor = fallback.as_str();
        while !ancestor.is_empty() {
            ancestor = parent(ancestor);
            if !contains_path(&job.directory, ancestor) {
                break;
            }
            if let Some((payload, _)) = self.store.job_sidecars(&job.id, ancestor).await? {
                let snapshot: Snapshot = serde_json::from_str(&payload)?;
                if snapshot.audio.iter().any(|(member, _)| member == path) {
                    return Ok(ancestor.to_owned());
                }
            }
        }
        Ok(fallback)
    }
}

fn protected_cue_output(
    root: &Path,
    sheet: &str,
    source: &str,
    target: &str,
    album: Option<&str>,
    ignored: &impl Fn(&str) -> bool,
) -> Result<Option<String>> {
    if parent(source) == parent(target) {
        return Ok(None);
    }
    let target_parent = parent(target);
    // A sheet can follow its tracks to the disc or be placed in the album
    // folder when the album moves together. Stationary sheets stay put.
    let folders = [
        Some(target_parent),
        album.filter(|folder| *folder != target_parent),
    ];
    for folder in folders.into_iter().flatten() {
        if folder == parent(sheet) {
            continue;
        }
        let name = Path::new(sheet).file_name().context("Missing CUE name")?;
        let proposed = Path::new(folder).join(name).to_string_lossy().into_owned();
        if ignored(&proposed) {
            return Ok(Some(proposed));
        }
        let actual = cue::preview_target(root, sheet, folder)?;
        if ignored(&actual) {
            return Ok(Some(actual));
        }
    }
    Ok(None)
}

fn change_times(root: &Path, files: &[(String, FileIdentity)]) -> Result<ChangeTimes> {
    files
        .iter()
        .map(|(path, expected)| {
            Ok((
                path.clone(),
                attachments::file_change_time(root, path, expected)?,
            ))
        })
        .collect()
}

pub(super) fn same_album(root: &Path, files: &[(String, FileIdentity)]) -> Result<bool> {
    let mut releases = Vec::with_capacity(files.len());
    for (path, expected) in files {
        let (media, _) = discovery::read_cached(root, path, expected, None).map_err(|error| {
            if error.is::<discovery::ScanReadBusy>() {
                MoveBusy::at(path)
            } else {
                error
            }
        })?;
        let cache = media.cache.context("Album metadata unavailable")?;
        let Ok(track) = archive_release_track(path, &cache.albums, None) else {
            return Ok(false);
        };
        releases.push(track.release().clone());
    }
    Ok(!releases.is_empty()
        && releases.iter().all(ReleaseIdentity::usable)
        && ReleaseIdentity::compatible_set(&releases))
}

impl Snapshot {
    pub(super) fn capture_music(
        &mut self,
        job: &Job,
        root: &Path,
        directory: &str,
        layout: DiscLayout,
        folder: Option<FolderPlan>,
    ) -> Result<()> {
        if self.audio.is_empty() {
            return Ok(());
        }
        let ignored = job.automation_ignore();
        let allowed: Vec<_> = self
            .audio
            .iter()
            .filter(|(path, _)| !ignored(path))
            .cloned()
            .collect();
        let selected = (allowed.len() != self.audio.len())
            .then(|| allowed.iter().map(|(path, _)| path.clone()).collect());
        let captured = change_times(root, &allowed)?;
        let album = self
            .pinned_target
            .as_ref()
            .is_some_and(|target| target != directory)
            && !matches!(same_album(root, &allowed), Ok(false));
        if !album {
            self.cleanup = None;
            self.pinned_target = None;
        }
        self.music = Some(Inputs {
            selected,
            captured,
            layout,
            album,
            folder: folder.map(Box::new),
        });
        Ok(())
    }

    pub(super) fn requested(&self, path: &str) -> bool {
        self.music
            .as_ref()
            .and_then(|music| music.selected.as_ref())
            .is_none_or(|selected| selected.contains(path))
    }

    pub(super) fn is_subset(&self) -> bool {
        self.audio.iter().any(|(path, _)| !self.requested(path))
    }

    pub(super) fn music_destination(
        &self,
        source: &str,
        moves: &BTreeMap<String, Movement>,
    ) -> String {
        if let Some(target) = &self.pinned_target
            && self.audio.iter().all(|(path, identity)| {
                !self.requested(path)
                    || moves.get(path).is_some_and(|receipt| {
                        receipt.identity == *identity && parent(&receipt.target) == target
                    })
            })
        {
            return target.clone();
        }
        source.to_owned()
    }
}

impl Evidence {
    pub(super) fn for_contribution(folder: FolderPlan) -> Self {
        Self {
            changed: BTreeMap::new(),
            target_members: BTreeMap::new(),
            layout: DiscLayout::default(),
            album: false,
            folder: Some(Box::new(folder)),
            issue: None,
        }
    }

    pub(super) fn verify(
        &self,
        root: &Path,
        proofs: &[(String, FileIdentity)],
        processing: bool,
    ) -> Result<()> {
        if let Some(message) = &self.issue {
            anyhow::bail!("{message}");
        }
        for (path, expected) in proofs {
            let actual = attachments::file_change_time(root, path, expected)?;
            ensure!(
                self.changed.get(path) == Some(&actual),
                "Music changed at {path:?}"
            );
        }
        if self.album && processing {
            ensure!(
                same_album(root, proofs)?,
                "Album membership is no longer unambiguous"
            );
        }
        Ok(())
    }
}

impl Work {
    fn target_discs(&self, plan: Option<&FolderPlan>) -> Result<Vec<String>> {
        let mut discs = plan
            .and_then(|folder| folder.output.evidence.as_deref())
            .map(serde_json::from_str::<Registration>)
            .transpose()?
            .unwrap_or_default()
            .discs;
        for target in self.paths.values() {
            if let Ok(relative) = Path::new(parent(target)).strip_prefix(&self.target)
                && let Some(relative) = relative.to_str().filter(|name| !name.is_empty())
            {
                discs.push(relative.to_owned());
            }
        }
        discs.sort();
        discs.dedup();
        Ok(discs)
    }

    pub(super) fn check_target_members(&self, root: &Path) -> Result<()> {
        if let Some(music) = &self.music {
            for (path, (identity, expected)) in &music.target_members {
                ensure!(
                    attachments::file_change_time(root, path, identity)? == *expected,
                    "Destination album member changed at {path:?}"
                );
            }
        }
        Ok(())
    }

    pub(super) fn independent(&self, job: &Job) -> bool {
        self.contribution.is_none()
            && (self.output.is_some()
                || self.sheet_scope.is_some()
                || self.source != self.target && job.kind == JobKind::ArchiveMusic)
    }

    pub(super) fn plan_music(&mut self, root: &Path, inputs: Inputs, subset: bool) {
        let album = inputs.album && self.source != self.target;
        let mut evidence = Evidence {
            changed: BTreeMap::new(),
            target_members: BTreeMap::new(),
            layout: inputs.layout.clone(),
            album,
            folder: inputs.folder.clone(),
            issue: None,
        };
        if let Err(error) = self.check_music_inputs(root, &inputs, &mut evidence) {
            evidence.issue = Some(error_message(&error));
        }
        if subset {
            self.files.retain(|file| {
                let stationary_disc = self.paths.keys().any(|path| {
                    parent(path) != self.source && contains_path(parent(path), &file.path)
                }) && disc_route(&file.path, &self.source, &self.paths)
                    .is_none();
                if stationary_disc && attachments::ordinary(&file.path) {
                    self.notices.push(retained(
                        &file.path,
                        "No selected tracks from this disc moved",
                    ));
                    return false;
                }
                true
            });
        }
        for file in &mut self.files {
            if attachments::ordinary(&file.path) {
                if let Some((disc, target)) = disc_route(&file.path, &self.source, &self.paths)
                    && contains_path(&self.target, target)
                    && (inputs
                        .layout
                        .discs
                        .iter()
                        .any(|name| Path::new(&self.source).join(name) == Path::new(disc))
                        || Path::new(disc).strip_prefix(&self.source).ok()
                            != Path::new(target).strip_prefix(&self.target).ok())
                {
                    file.source_disc = Some(disc.to_owned());
                    file.destination = Some(target.to_owned());
                    file.work.redirect_disc();
                }
                if subset {
                    file.preserve_source();
                }
            } else {
                let references = file.work.cue_references();
                let target = cue_destination(
                    &file.path,
                    references.as_deref(),
                    &self.paths,
                    &self.source,
                    &self.target,
                );
                file.destination = Some(target.to_owned());
            }
        }
        self.music = Some(evidence);
    }

    fn check_music_inputs(
        &self,
        root: &Path,
        inputs: &Inputs,
        evidence: &mut Evidence,
    ) -> Result<()> {
        evidence.changed = change_times(root, &self.proofs)?;
        if evidence.album {
            let discs = self.target_discs(evidence.folder.as_deref())?;
            for inventory in attachments::album_inventories(root, &self.target, &discs)? {
                for (path, identity) in inventory.audio() {
                    if !evidence.changed.contains_key(path) {
                        let changed = attachments::file_change_time(root, path, identity)?;
                        evidence
                            .target_members
                            .insert(path.clone(), (identity.clone(), changed));
                    }
                }
            }
        }
        for (source, target) in &self.paths {
            if source == target {
                ensure!(
                    inputs.captured.contains_key(source)
                        && inputs.captured.get(source) == evidence.changed.get(target),
                    "Stationary member changed: {source:?}"
                );
            }
        }
        Ok(())
    }
}

pub(super) fn disc_route<'a>(
    file: &str,
    source: &str,
    paths: &'a BTreeMap<String, String>,
) -> Option<(&'a str, &'a str)> {
    let mut route = None;
    for (original, target) in paths {
        let directory = parent(original);
        if directory == source || original == target || !contains_path(directory, file) {
            continue;
        }
        let found = (directory, parent(target));
        if route.is_some_and(|previous| previous != found) {
            return None;
        }
        route = Some(found);
    }
    route
}

fn cue_destination<'a>(
    sheet: &'a str,
    references: Option<&[String]>,
    paths: &'a BTreeMap<String, String>,
    source: &'a str,
    target: &'a str,
) -> &'a str {
    let current = parent(sheet);
    let Some(references) = references else {
        if source != target {
            return target;
        }
        if let Some(first) = paths.values().next()
            && paths
                .iter()
                .all(|(from, to)| parent(from) != parent(to) && parent(to) == parent(first))
        {
            return parent(first);
        }
        return current;
    };
    let mut destination = None;
    for path in references {
        let Some(final_path) = paths.get(path) else {
            return current;
        };
        if parent(path) == parent(final_path) {
            return current;
        }
        let folder = parent(final_path);
        if destination
            .replace(folder)
            .is_some_and(|previous| previous != folder)
        {
            return if source == target { current } else { target };
        }
    }
    if current == source && source != target {
        target
    } else {
        destination.unwrap_or(current)
    }
}
