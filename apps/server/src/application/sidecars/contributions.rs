use super::*;
use crate::{
    application::album_naming::NamingMember,
    domain::{
        music_unit::{language_base, stem, stem_key},
        organization::{AlbumRule, ReleaseIdentity, UnitStrategy},
    },
    infrastructure::{
        discovery::{AudioStamp, ScanRoot},
        filesystem::attachments::DiscLayout,
    },
};

const DONORS: &str = "/album-contribution-donors/";
pub(in crate::application) const WINNERS: &str = "/album-contribution-winners/";

/// An admitted loser from the album branch, with its original observation.
pub(in crate::application) struct ContributionPeer<'a> {
    pub directory: &'a str,
    pub winner: &'a str,
    pub member: &'a NamingMember,
}

#[derive(Clone, Serialize, Deserialize)]
struct Track {
    winner: String,
    identity: FileIdentity,
    physical: String,
    changed: (i64, i64),
}

impl Track {
    fn matches(&self, stamp: &AudioStamp) -> bool {
        stamp.file_identity() == &self.identity
            && stamp.physical_identity() == self.physical
            && stamp.changed() == self.changed
    }
}

#[derive(Serialize, Deserialize)]
struct Donor {
    directory: attachments::Directory,
    layout: DiscLayout,
    tracks: BTreeMap<String, Track>,
    releases: Vec<ReleaseIdentity>,
    files: Vec<Companion>,
}

#[derive(Serialize, Deserialize)]
struct DonorSnapshot {
    selection_version: String,
    donor: Option<Donor>,
}

#[derive(Serialize, Deserialize)]
struct Winner {
    policy: OutputPolicy,
    member: outputs::Member,
    directory: attachments::Directory,
    folder: FolderPlan,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Evidence {
    pub(super) layout: DiscLayout,
    pub(super) releases: Vec<ReleaseIdentity>,
    tracks: BTreeMap<String, Track>,
    winners: Vec<Winner>,
}

fn rule(job: &Job) -> Option<&AlbumRule> {
    job.archive_music.as_ref()?.albums.as_ref().filter(|rule| {
        rule.merge_albums
            && rule.destination.is_some()
            && rule.unit_selection.strategy != UnitStrategy::Independent
    })
}

impl Donor {
    fn capture(
        job: &Job,
        root: &Path,
        directory: &str,
        layout: DiscLayout,
        tracks: BTreeMap<String, Track>,
        releases: Vec<ReleaseIdentity>,
    ) -> Result<Option<Self>> {
        let source = attachments::Directory::capture_at(root, directory)?;
        let discs = layout.discover(root, directory)?;
        let inventories = attachments::album_inventories(root, directory, &discs)?;
        let audio = inventories.iter().flat_map(|inventory| inventory.audio());
        let allowed: BTreeMap<_, _> = tracks
            .iter()
            .map(|(path, track)| (path.clone(), track.identity.clone()))
            .collect();
        let mut guard = attachments::TargetGuard::capture(
            root,
            directory.to_owned(),
            discs.clone(),
            layout.disc_templates.clone(),
        )?;
        if guard.audio() != &allowed {
            return Ok(None);
        }
        guard.guard_source(root, directory.to_owned(), layout.clone(), &allowed)?;
        let scan = ScanRoot::open(root)?;
        for (path, track) in &tracks {
            if !matches!(scan.exact(path)?, ScanPath::Audio(stamp) if track.matches(&stamp)) {
                return Ok(None);
            }
        }
        let stems: BTreeSet<_> = audio
            .map(|(path, _)| (parent(path), stem_key(stem(path))))
            .collect();
        let files: Vec<_> = inventories
            .iter()
            .flat_map(|inventory| inventory.companions())
            .filter(|(path, _)| !job.automation_ignores(path))
            .filter(|(path, _)| {
                let relative = Path::new(path).strip_prefix(directory);
                attachments::ordinary(path)
                    && relative.is_ok_and(|path| {
                        !discs.iter().any(|disc| path.starts_with(disc))
                            && path.components().next().is_some_and(|first| {
                                !album_root_for(&format!(
                                    "{}/track",
                                    first.as_os_str().to_string_lossy()
                                ))
                                .is_empty()
                            })
                    })
                    && !stems.contains(&(parent(path), stem_key(stem(path))))
                    && !language_base(stem(path))
                        .is_some_and(|base| stems.contains(&(parent(path), stem_key(base))))
            })
            .map(|entry| {
                let mut work = CompanionWork::capture(root, std::slice::from_ref(entry));
                work.preserve_sources();
                Companion {
                    path: entry.0.clone(),
                    work,
                    source_disc: None,
                    destination: None,
                    preserves_source: true,
                }
            })
            .collect();
        source.verify(root)?;
        guard.verify(root)?;
        Ok(Some(Self {
            directory: source,
            layout,
            tracks,
            releases,
            files,
        }))
    }

    fn refresh(self, job: &Job, root: &Path) -> Self {
        let current = (|| {
            self.directory.verify(root)?;
            let observed = Self::capture(
                job,
                root,
                self.directory.path(),
                self.layout.clone(),
                self.tracks.clone(),
                self.releases.clone(),
            )?;
            self.directory.verify(root)?;
            Ok::<_, anyhow::Error>(observed)
        })();
        match current {
            Ok(Some(observed)) => observed,
            Ok(None) => self,
            Err(error) => {
                tracing::debug!(job = %job.id, source = self.directory.path(), %error, "album contribution refresh could not confirm its original members");
                self
            }
        }
    }

    fn owners(&self) -> BTreeSet<&str> {
        self.tracks
            .values()
            .map(|track| track.winner.as_str())
            .collect()
    }

    fn into_work(self, job: &Job, rule: &AlbumRule, winners: Vec<Winner>) -> Work {
        let primary = &winners[0];
        Work {
            job: job.id.clone(),
            owners: self.owners().into_iter().map(str::to_owned).collect(),
            source: self.directory.path().to_owned(),
            target: primary.folder.target.clone(),
            anchor: primary.folder.output.destination.clone(),
            policy: rule.attachment_policy,
            update_cue: false,
            paths: winners
                .iter()
                .map(|winner| (winner.member.original.clone(), winner.member.target.clone()))
                .collect(),
            proofs: Vec::new(),
            excluded_audio: Vec::new(),
            files: self.files,
            notices: Vec::new(),
            cleanup: None,
            source_directory: Some(self.directory),
            // Winner receipts also verify their pinned directories on replay.
            target_directory: Some(primary.directory.clone()),
            music: Some(music::Evidence::for_contribution(primary.folder.clone())),
            sheet_scope: None,
            output: (primary.policy.mode != ArchiveOutput::Move)
                .then(|| outputs::Output::for_contribution(primary.policy)),
            contribution: Some(Evidence {
                layout: self.layout,
                releases: self.releases,
                tracks: self.tracks,
                winners,
            }),
        }
    }
}

impl Evidence {
    pub(super) async fn verify(
        &self,
        app: &Application,
        job: &Job,
        source: &str,
        target: &str,
    ) -> Result<BTreeMap<String, (FileIdentity, (i64, i64))>> {
        rule(job).context("Album contribution is outside the archive rule")?;
        let output = self
            .winners
            .first()
            .context("Missing album winner")?
            .policy
            .mode;
        for path in self.tracks.keys() {
            ensure!(
                app.source_path_owned(job, path).await?,
                "Album contribution scope changed"
            );
        }
        let root = app.root.clone();
        let target = target.to_owned();
        let tracks = self.tracks.clone();
        let winners = &self.winners;
        let replacements: BTreeMap<_, _> = if output == ArchiveOutput::Move {
            winners
                .iter()
                .map(|winner| {
                    (
                        winner.member.target.clone(),
                        (
                            winner.member.original.clone(),
                            winner.member.identity.clone(),
                        ),
                    )
                })
                .collect()
        } else {
            BTreeMap::new()
        };
        // The album guard checks this read set again immediately before publication.
        let (allowed, departed) = spawn_blocking(move || {
            let scan = ScanRoot::open(&root)?;
            let mut allowed = BTreeMap::new();
            let mut departed = Vec::new();
            for (path, track) in tracks {
                match scan.exact(&path)? {
                    ScanPath::Audio(stamp) if track.matches(&stamp) => {
                        allowed.insert(path, (track.identity, track.changed));
                        continue;
                    }
                    ScanPath::Audio(stamp)
                        if replacements.get(&path).is_some_and(|(original, identity)| {
                            original == &track.winner && identity == stamp.file_identity()
                        }) =>
                    {
                        allowed.insert(
                            path.clone(),
                            (stamp.file_identity().clone(), stamp.changed()),
                        );
                    }
                    ScanPath::Missing(_) => {}
                    _ => anyhow::bail!("Album contribution source changed at {path:?}"),
                }
                departed.push((path, track));
            }
            scan.recheck()?;
            anyhow::Ok((allowed, departed))
        })
        .await??;
        for (path, track) in departed {
            ensure!(
                output == ArchiveOutput::Move
                    && app
                        .archive_loser_disposed(job, &track.winner, &path, &track.identity)
                        .await?,
                "Unconfirmed departure from album contribution source at {path:?}"
            );
        }
        ensure!(
            source != target,
            "Album attachment is already in its source folder"
        );
        Ok(allowed)
    }

    pub(super) fn verify_winners(&self, root: &Path, target: &str) -> Result<()> {
        for winner in &self.winners {
            ensure!(
                winner.directory.path() == target
                    && winner.folder.target == target
                    && contains_path(target, &winner.member.target),
                "Album contribution destination changed"
            );
            winner.directory.verify(root)?;
            winner.member.verify(root)?;
        }
        Ok(())
    }
}

impl Work {
    pub(super) fn checkpoint_key(&self) -> String {
        if self.contribution.is_some() {
            format!("{DONORS}{}", self.source)
        } else {
            self.source.clone()
        }
    }
}

impl Application {
    pub(in crate::application) fn archives_album_contributions(job: &Job) -> bool {
        rule(job).is_some()
    }

    pub(in crate::application) async fn capture_album_contributions(
        &self,
        job: &Job,
        peers: &[ContributionPeer<'_>],
        selection_version: &str,
    ) -> Result<()> {
        if !Self::archives_album_contributions(job) {
            return Ok(());
        }
        let mut candidates = BTreeMap::<_, Vec<_>>::new();
        for peer in peers {
            candidates.entry(peer.directory).or_default().push(peer);
        }
        for (directory, members) in candidates {
            check_cancelled()?;
            let key = format!("{DONORS}{directory}");
            let previous = self.store.job_sidecars(&job.id, &key).await?;
            if previous
                .as_ref()
                .is_some_and(|(_, checkpoint)| checkpoint.is_some())
            {
                continue;
            }
            let donor = self
                .observe_album_contribution(job, directory, &members)
                .await?;
            if donor.is_none() && previous.is_none() {
                continue;
            }
            if let Some(donor) = &donor {
                for owner in donor.owners() {
                    self.register_contribution_source(job, owner, directory)
                        .await?;
                }
            }
            let snapshot = DonorSnapshot {
                selection_version: selection_version.to_owned(),
                donor,
            };
            self.store
                .replace_job_sidecar_snapshot(&job.id, &key, &serde_json::to_string(&snapshot)?)
                .await?;
        }
        Ok(())
    }

    async fn register_contribution_source(
        &self,
        job: &Job,
        winner: &str,
        directory: &str,
    ) -> Result<()> {
        let key = format!("{WINNERS}{winner}");
        let mut sources: BTreeSet<String> = match self.store.job_sidecars(&job.id, &key).await? {
            Some((_, Some(_))) => return Ok(()),
            Some((snapshot, None)) => serde_json::from_str(&snapshot)?,
            None => BTreeSet::new(),
        };
        if sources.insert(directory.to_owned()) {
            self.store
                .replace_job_sidecar_snapshot(&job.id, &key, &serde_json::to_string(&sources)?)
                .await?;
        }
        Ok(())
    }

    async fn observe_album_contribution(
        &self,
        job: &Job,
        directory: &str,
        members: &[&ContributionPeer<'_>],
    ) -> Result<Option<Donor>> {
        if !self
            .source_archive_directory_allowed(job, directory)
            .await?
        {
            return Ok(None);
        }
        let mut tracks = BTreeMap::new();
        let mut releases = Vec::new();
        for ContributionPeer { winner, member, .. } in members {
            if !contains_path(directory, &member.path)
                || !self.source_path_owned(job, &member.path).await?
            {
                return Ok(None);
            }
            let Ok(track) = member.track() else {
                return Ok(None);
            };
            if !track.release().usable() {
                return Ok(None);
            }
            if !releases.contains(track.release()) {
                releases.push(track.release().clone());
            }
            tracks.insert(
                member.path.clone(),
                Track {
                    winner: (*winner).to_owned(),
                    identity: member.identity.clone(),
                    physical: member.observed.identity.clone(),
                    changed: member.observed.changed,
                },
            );
        }
        if tracks.len() != members.len() || !ReleaseIdentity::compatible_set(&releases) {
            return Ok(None);
        }
        let layout = self.capture_source_layout(job, directory).await?;
        let root = self.root.clone();
        let path = directory.to_owned();
        let frozen = job.clone();
        let _slot = self.queue.active_slot().await?;
        let observed = interruptible(spawn_blocking(move || {
            Donor::capture(&frozen, &root, &path, layout, tracks, releases)
        }))
        .await??;
        match observed {
            Ok(donor) => Ok(donor),
            Err(error) => {
                tracing::debug!(job = %job.id, %directory, %error, "album contribution source could not be confirmed");
                Ok(None)
            }
        }
    }

    pub(super) async fn expects_album_contribution(
        &self,
        job: &Job,
        original: &str,
    ) -> Result<bool> {
        self.store
            .has_job_sidecars(&job.id, &format!("{WINNERS}{original}"))
            .await
    }

    pub(in crate::application) async fn confirm_album_contribution(
        &self,
        job: &Job,
        original: &str,
        source: &str,
        destination: &AlbumDestination,
        expected: &FileIdentity,
    ) -> Result<()> {
        let Some(folder) = destination.folder_plan() else {
            return Ok(());
        };
        if !self.expects_album_contribution(job, original).await? {
            return Ok(());
        }
        let root = self.root.clone();
        let original = original.to_owned();
        let source = source.to_owned();
        let target = destination.path.clone();
        let expected = expected.clone();
        let folder_path = folder.target.clone();
        let (member, directory) = spawn_blocking(move || {
            let directory = attachments::Directory::capture_at(&root, &folder_path)?;
            let member = outputs::Member::capture(&root, original, source, target, expected, None)?;
            anyhow::Ok((member, directory))
        })
        .await??;
        self.save_album_contribution_output(
            job,
            member,
            folder.clone(),
            directory,
            destination.policy,
        )
        .await
    }

    pub(super) async fn save_album_contribution_output(
        &self,
        job: &Job,
        member: outputs::Member,
        folder: FolderPlan,
        directory: attachments::Directory,
        policy: OutputPolicy,
    ) -> Result<()> {
        let anchor = rule(job).and_then(|rule| rule.destination.as_deref());
        ensure!(
            anchor == Some(folder.output.destination.as_str())
                && contains_path(&folder.output.destination, &folder.target)
                && contains_path(&folder.target, &member.target)
                && folder.target == directory.path(),
            "Album contribution output is outside the confirmed folder"
        );
        let key = format!("{WINNERS}{}", member.original);
        let Some((_, checkpoint)) = self.store.job_sidecars(&job.id, &key).await? else {
            return Ok(());
        };
        let mut outputs: Vec<Winner> = checkpoint
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        if outputs
            .iter()
            .any(|output| output.member.target == member.target)
        {
            return Ok(());
        }
        outputs.push(Winner {
            policy,
            member,
            directory,
            folder,
        });
        ensure!(
            self.store
                .save_job_sidecar_checkpoint(
                    &job.id,
                    &key,
                    checkpoint.as_deref(),
                    &serde_json::to_string(&outputs)?,
                )
                .await?,
            "Album contribution output checkpoint changed"
        );
        Ok(())
    }

    async fn contribution_winners(&self, job: &Job, donor: &Donor) -> Result<Vec<Winner>> {
        let owners = donor.owners();
        let mut by_folder = BTreeMap::<String, Vec<_>>::new();
        for owner in &owners {
            let Some((path, status, unfinished)) = self
                .store
                .archive_disposition_winner(&job.id, owner)
                .await?
            else {
                continue;
            };
            if unfinished || !matches!(status.as_str(), "updated" | "unchanged") {
                continue;
            }
            let Some((_, Some(payload))) = self
                .store
                .job_sidecars(&job.id, &format!("{WINNERS}{owner}"))
                .await?
            else {
                continue;
            };
            let outputs: Vec<Winner> = serde_json::from_str(&payload)?;
            let mut seen = BTreeSet::new();
            for output in outputs {
                if output.member.original != *owner
                    || (output.policy.mode == ArchiveOutput::Move && output.member.target != path)
                {
                    continue;
                }
                let release = music::folder_release(&output.folder)?;
                if ReleaseIdentity::compatible_set(donor.releases.iter().chain([&release]))
                    && seen.insert(output.folder.target.clone())
                {
                    by_folder
                        .entry(output.folder.target.clone())
                        .or_default()
                        .push(output);
                }
            }
        }
        let mut destinations = by_folder
            .into_values()
            .filter(|winners| winners.len() == owners.len());
        Ok(match (destinations.next(), destinations.next()) {
            (Some(winners), None) => winners,
            _ => Vec::new(),
        })
    }

    pub(super) async fn finish_album_contributions(&self, job: &Job) -> Result<()> {
        let Some(rule) = rule(job) else { return Ok(()) };
        let mut after = DONORS.trim_end_matches('/').to_owned();
        while let Some((key, snapshot, checkpoint)) =
            self.store.next_job_sidecars(&job.id, Some(&after)).await?
        {
            check_cancelled()?;
            if !key.starts_with(DONORS) {
                break;
            }
            after = key;
            if checkpoint.as_deref() == Some(FINISHED) {
                continue;
            }
            if let Some(payload) = checkpoint {
                let work: Work = serde_json::from_str(&payload)?;
                ensure!(
                    work.job == job.id && work.checkpoint_key() == after,
                    "Album contribution checkpoint changed"
                );
                Box::pin(self.process_track_sidecars(job, work, Some(payload))).await?;
                continue;
            }
            Box::pin(self.finish_new_album_contribution(job, rule, &after, &snapshot, false))
                .await?;
        }
        Ok(())
    }

    pub(super) async fn finish_ready_album_contributions(
        &self,
        job: &Job,
        originals: &[String],
    ) -> Result<()> {
        let Some(rule) = rule(job) else { return Ok(()) };
        let mut directories = BTreeSet::<String>::new();
        for original in originals {
            check_cancelled()?;
            let key = format!("{WINNERS}{original}");
            if let Some((snapshot, Some(_))) = self.store.job_sidecars(&job.id, &key).await? {
                directories.extend(serde_json::from_str::<Vec<String>>(&snapshot)?);
            }
        }
        let active = FuturesUnordered::new();
        for directory in directories {
            active.push(Box::pin(async move {
                check_cancelled()?;
                let key = format!("{DONORS}{directory}");
                if let Some((snapshot, None)) = self.store.job_sidecars(&job.id, &key).await? {
                    Box::pin(self.finish_new_album_contribution(job, rule, &key, &snapshot, true))
                        .await?;
                }
                Ok::<(), anyhow::Error>(())
            }));
        }
        active
            .fold(Ok(()), |result, next| std::future::ready(result.and(next)))
            .await
    }

    async fn finish_new_album_contribution(
        &self,
        job: &Job,
        rule: &AlbumRule,
        key: &str,
        snapshot: &str,
        ready_only: bool,
    ) -> Result<()> {
        let DonorSnapshot {
            selection_version,
            donor,
        } = serde_json::from_str(snapshot)?;
        let Some(donor) = donor else { return Ok(()) };
        let mut current = true;
        for owner in donor.owners() {
            if !self
                .has_archive_selection_version(job, owner, &selection_version)
                .await?
            {
                current = false;
                break;
            }
        }
        // A previous unpublished decision may have been split or have a
        // different winner after the input changed. Ignore its donor.
        if !current {
            return Ok(());
        }
        ensure!(
            key.strip_prefix(DONORS) == Some(donor.directory.path()),
            "Album contribution source changed"
        );
        // A winner may have published before this donor started. When
        // the original album is still present, reobserve independent
        // attachment changes before recording the first work intent.
        let donor = {
            let root = self.root.clone();
            let frozen = job.clone();
            let _slot = self.queue.active_slot().await?;
            interruptible(spawn_blocking(move || donor.refresh(&frozen, &root))).await??
        };
        if donor.files.is_empty() {
            return Ok(());
        }
        let winners = self.contribution_winners(job, &donor).await?;
        let in_place = winners.first().is_some_and(|winner| {
            normalized_path(&winner.folder.target) == normalized_path(donor.directory.path())
        });
        if winners.is_empty() || in_place {
            if ready_only {
                return Ok(());
            }
            let message = if in_place {
                "The attachment is already in the confirmed album folder"
            } else {
                "The related winners have no single confirmed album destination"
            };
            let notices: Vec<_> = donor
                .files
                .iter()
                .map(|file| retained(&file.path, message))
                .collect();
            for owner in donor.owners() {
                if self.store.has_input_item(&job.id, owner).await? {
                    self.store
                        .add_job_attachments(&job.id, owner, &notices, false)
                        .await?;
                }
            }
            self.store
                .save_job_sidecar_checkpoint(&job.id, key, None, FINISHED)
                .await?;
            return Ok(());
        }
        let work = donor.into_work(job, rule, winners);
        let saved = self.save_track_sidecars(job, &work, None).await?;
        Box::pin(self.process_track_sidecars(job, work, Some(saved))).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unstarted_donor_refreshes_attachments_for_the_original_audio() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let directory = "Inbox/Donor";
        let audio = "Inbox/Donor/song.wav";
        let attachment = "Inbox/Donor/booklet.jpg";
        std::fs::create_dir_all(root.join(directory))?;
        std::fs::write(root.join(audio), b"test audio")?;
        let ScanPath::Audio(stamp) = ScanRoot::open(&root)?.exact(audio)? else {
            anyhow::bail!("missing donor audio");
        };
        let tracks = BTreeMap::from([(
            audio.to_owned(),
            Track {
                winner: "Inbox/winner.wav".into(),
                identity: stamp.file_identity().clone(),
                physical: stamp.physical_identity(),
                changed: stamp.changed(),
            },
        )]);
        let job = crate::application::queued(JobKind::ArchiveMusic, "Inbox".into())?;
        let donor = Donor::capture(
            &job,
            &root,
            directory,
            DiscLayout::default(),
            tracks,
            vec![],
        )?
        .context("expected a donor observation before attachments appear")?;
        assert!(donor.files.is_empty());

        std::fs::write(root.join(attachment), b"added")?;
        let donor = donor.refresh(&job, &root);
        assert_eq!(donor.files.len(), 1);
        assert_eq!(donor.files[0].path, attachment);
        let added = serde_json::to_vec(&donor.files[0].work)?;

        std::fs::write(root.join(attachment), b"edited in place")?;
        let donor = donor.refresh(&job, &root);
        let edited = serde_json::to_vec(&donor.files[0].work)?;
        assert_ne!(edited, added);

        std::fs::write(root.join("incoming.jpg"), b"replacement")?;
        std::fs::rename(root.join("incoming.jpg"), root.join(attachment))?;
        let donor = donor.refresh(&job, &root);
        let replacement = serde_json::to_vec(&donor.files[0].work)?;
        assert_ne!(replacement, edited);

        std::fs::write(root.join(audio), b"changed donor audio")?;
        std::fs::write(root.join(attachment), b"unverified attachment")?;
        let donor = donor.refresh(&job, &root);
        assert_eq!(serde_json::to_vec(&donor.files[0].work)?, replacement);
        Ok(())
    }
}
