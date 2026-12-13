use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Checkpoint, Member};
use crate::{
    application::{Application, companions::CompanionWork},
    domain::organization::ArchiveAlbumsOptions,
    infrastructure::{
        discovery::{ScanPath, ScanRoot},
        filesystem::{FileIdentity, attachments, merge_audio, release_archive::Inventory},
        storage::Store,
    },
};

pub(super) const KIND: &str = "archive_albums";

/// The independent journal contains only the evidence needed to continue
/// unfinished moves. Its lifetime is unrelated to the original job history.
#[derive(Serialize, Deserialize)]
pub(super) struct Work {
    pub token: String,
    pub owner: String,
    pub retry_job: Option<String>,
    pub anchor: String,
    pub template: String,
    pub source: attachments::Directory,
    pub destination: Option<attachments::Directory>,
    pub audio: BTreeMap<String, Track>,
    pub companions: CompanionWork,
    pub cleanup: attachments::Cleanup,
    pub cleanup_ready: bool,
    pub finished: bool,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Track {
    pub identity: FileIdentity,
    pub physical: Option<String>,
    pub intent: Option<Box<merge_audio::Intent>>,
    pub output: Option<String>,
    pub incomplete_in: Option<String>,
}

impl Track {
    fn new(member: &Member) -> Self {
        Self {
            identity: member.identity.clone(),
            physical: member
                .version
                .as_ref()
                .map(|version| version.physical_identity.clone()),
            intent: None,
            output: None,
            incomplete_in: None,
        }
    }

    pub fn verify(&self, scan: &ScanRoot, path: &str) -> Result<()> {
        let ScanPath::Audio(stamp) = scan.exact(path)? else {
            anyhow::bail!("Expected an audio file at {path:?}");
        };
        ensure!(
            stamp.file_identity() == &self.identity
                && self
                    .physical
                    .as_ref()
                    .is_none_or(|id| *id == stamp.physical_identity()),
            "A different audio file is present at {path:?}"
        );
        Ok(())
    }
}

impl Work {
    pub fn capture(
        root: &Path,
        inventory: &Inventory,
        checkpoint: &Checkpoint,
        options: &ArchiveAlbumsOptions,
    ) -> Result<Self> {
        let source = attachments::Directory::capture_at(root, inventory.album_root())?;
        let cleanup = attachments::cleanup_plan(root, inventory)?;
        let destination = match attachments::Directory::capture_at(root, &checkpoint.merge.target) {
            Ok(proof) => Some(proof),
            Err(error)
                if error.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        let mut companions = CompanionWork::capture(root, inventory.companions());
        companions.pin_targets(
            root,
            inventory.album_root(),
            &checkpoint.merge.target,
            options.attachment_policy,
        );
        Ok(Self {
            token: Uuid::new_v4().to_string(),
            owner: checkpoint.job.clone(),
            retry_job: None,
            anchor: options.destination.clone(),
            template: options.directory_template.clone(),
            source,
            destination,
            audio: checkpoint
                .members
                .iter()
                .map(|m| (m.path.clone(), Track::new(m)))
                .collect(),
            companions,
            cleanup,
            cleanup_ready: false,
            finished: false,
        })
    }

    pub fn has_effects(&self) -> bool {
        self.audio
            .values()
            .any(|track| track.intent.is_some() || track.output.is_some())
    }

    /// A saved first move may still be waiting for the destination lock.
    /// A private lyric stage is not publication of either public name.
    pub fn wholly_unpublished(&self, root: &Path) -> Result<bool> {
        for track in self.audio.values() {
            if track.output.is_some() || track.incomplete_in.is_some() {
                return Ok(false);
            }
            if let Some(intent) = &track.intent
                && !intent.unpublished(root)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn moved(&self) -> usize {
        self.audio
            .values()
            .filter(|track| track.output.is_some())
            .count()
    }

    pub fn verify_directories(&self, root: &Path) -> Result<()> {
        self.source.verify(root)?;
        if let Some(target) = &self.destination {
            target.verify(root)?;
        }
        Ok(())
    }

    pub fn verify_outputs(&self, root: &Path) -> Result<BTreeMap<String, String>> {
        let scan = ScanRoot::open(root)?;
        self.audio
            .iter()
            .map(|(source, track)| {
                let target = track
                    .output
                    .as_ref()
                    .context("A track has not been merged yet")?;
                track.verify(&scan, target)?;
                Ok((source.clone(), target.clone()))
            })
            .collect()
    }

    /// A later submission may finish the remainder of the same album. It
    /// cannot adopt newly arrived audio or an old name reused by another file.
    pub fn resume(&mut self, root: &Path, checkpoint: &Checkpoint) -> Result<()> {
        self.verify_directories(root)?;
        let scan = ScanRoot::open(root)?;
        ensure!(
            checkpoint.members.len() + self.moved() == self.audio.len(),
            "The remaining album membership changed"
        );
        for member in &checkpoint.members {
            let track = self
                .audio
                .get(&member.path)
                .context("Unrelated track in pending album")?;
            ensure!(
                track.output.is_none(),
                "The source name of a merged track was reused"
            );
            track.verify(&scan, &member.path)?;
        }
        for track in self.audio.values() {
            if let Some(path) = &track.output {
                track.verify(&scan, path)?;
            }
        }
        self.owner.clone_from(&checkpoint.job);
        self.companions.retry();
        Ok(())
    }
}

pub(super) struct Journal {
    pub source: String,
    pub target: String,
    pub work: Work,
    root: String,
    previous: Option<String>,
    store: Store,
}

impl Journal {
    pub fn new(
        app: &Application,
        source: &str,
        target: &str,
        work: Work,
        previous: Option<String>,
    ) -> Result<Self> {
        Ok(Self {
            source: source.to_owned(),
            target: target.to_owned(),
            root: app.inventory_root_key()?.to_owned(),
            store: app.store.clone(),
            previous,
            work,
        })
    }

    pub async fn load(
        app: &Application,
        source: &str,
        checkpoint: &Checkpoint,
    ) -> Result<Option<Self>> {
        let target = &checkpoint.merge.target;
        let Some(payload) = app
            .store
            .album_work(app.inventory_root_key()?, KIND, source, target)
            .await?
        else {
            return Ok(None);
        };
        let work: Work = serde_json::from_str(&payload)?;
        if work.owner != checkpoint.job || work.token != checkpoint.token {
            return Ok(None);
        }
        Ok(Some(Self::new(app, source, target, work, Some(payload))?))
    }

    pub async fn save(&mut self) -> Result<()> {
        let payload = serde_json::to_string(&self.work)?;
        ensure!(
            self.store
                .save_album_work(
                    &self.root,
                    KIND,
                    &self.source,
                    &self.target,
                    self.previous.as_deref(),
                    &payload
                )
                .await?,
            "Album recovery work changed before checkpoint"
        );
        self.previous = Some(payload);
        Ok(())
    }

    pub async fn remove(&self) -> Result<()> {
        let previous = self
            .previous
            .as_deref()
            .context("Unsaved album recovery work")?;
        ensure!(
            self.store
                .finish_album_work(&self.root, KIND, &self.source, &self.target, previous)
                .await?,
            "Album recovery work changed before acknowledgment"
        );
        Ok(())
    }
}
