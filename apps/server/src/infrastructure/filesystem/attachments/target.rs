use std::{collections::BTreeMap, sync::Arc};

use super::*;
use crate::infrastructure::audio;

#[derive(Clone, Debug)]
pub(crate) struct TargetGuard {
    target: AlbumGuard,
    source: Option<AlbumGuard>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct DiscLayout {
    pub discs: Vec<String>,
    #[serde(default)]
    pub disc_templates: Vec<String>,
}

impl DiscLayout {
    pub(crate) fn discover(&self, root: &Path, directory: &str) -> Result<Vec<String>> {
        let mut covered = self.discs.clone();
        if !self.disc_templates.is_empty() {
            covered.extend(release_archive::disc_directories(
                root,
                directory,
                &self.disc_templates,
            )?);
        }
        covered.sort();
        covered.dedup();
        Ok(covered)
    }
}

#[derive(Clone, Debug)]
struct AlbumGuard {
    directory: String,
    layout: DiscLayout,
    members: Arc<Members>,
}

#[derive(Debug, PartialEq, Eq, Default)]
struct Members {
    audio: BTreeMap<String, FileIdentity>,
    stamps: BTreeMap<String, EntryStamp>,
}

impl TargetGuard {
    pub(crate) fn capture(
        root: &Path,
        directory: String,
        discs: Vec<String>,
        templates: Vec<String>,
    ) -> Result<Self> {
        let guard = Self::capture_links(root, directory, discs, templates)?;
        ensure!(
            !guard.audio().is_empty(),
            "No verified audio at {:?}",
            guard.target.directory
        );
        Ok(guard)
    }

    pub(crate) fn capture_links(
        root: &Path,
        directory: String,
        discs: Vec<String>,
        templates: Vec<String>,
    ) -> Result<Self> {
        let layout = DiscLayout {
            discs,
            disc_templates: templates,
        };
        let members = read_members(root, &directory, &layout)?;
        let target = AlbumGuard {
            directory,
            layout,
            members: Arc::new(members),
        };
        Ok(Self {
            target,
            source: None,
        })
    }

    pub(crate) fn guard_source(
        &mut self,
        root: &Path,
        directory: String,
        layout: DiscLayout,
        allowed: &BTreeMap<String, FileIdentity>,
    ) -> Result<()> {
        let members = read_members(root, &directory, &layout)?;
        for path in members.stamps.keys() {
            ensure!(
                allowed
                    .get(path)
                    .is_some_and(|expected| members.audio.get(path) == Some(expected)),
                "Unconfirmed music remains at source {path:?}"
            );
        }
        self.source = Some(AlbumGuard {
            directory,
            layout,
            members: Arc::new(members),
        });
        Ok(())
    }

    pub(crate) fn audio(&self) -> &BTreeMap<String, FileIdentity> {
        &self.target.members.audio
    }

    pub(crate) fn verify(&self, root: &Path) -> Result<()> {
        self.target.verify(root)?;
        if let Some(source) = &self.source {
            source.verify(root)?;
        }
        Ok(())
    }
}

impl AlbumGuard {
    fn verify(&self, root: &Path) -> Result<()> {
        ensure!(
            *self.members == read_members(root, &self.directory, &self.layout)?,
            "Album members changed during attachment publication at {:?}",
            self.directory
        );
        Ok(())
    }
}

fn read_members(root: &Path, directory: &str, layout: &DiscLayout) -> Result<Members> {
    let mut members = Members::default();
    let covered = layout.discover(root, directory)?;
    for inventory in album_inventories(root, directory, &covered)? {
        members.audio.extend(inventory.audio().iter().cloned());
        let retained = inventory
            .retained()
            .iter()
            .filter(|path| audio::is_music(Path::new(path)));
        for path in retained {
            let (parent, name) = super::super::open_parent(root, path)?;
            let entry = stat(&parent, name)?.context("Retained audio disappeared")?;
            ensure!(
                rustix::fs::FileType::from_raw_mode(entry.st_mode) == rustix::fs::FileType::Symlink,
                "Cannot verify the destination music at {path:?}"
            );
            let stamp = entry_stamp(root, path)?.context("Audio link disappeared")?;
            members.stamps.insert(path.clone(), stamp);
        }
        for (path, _) in inventory.audio() {
            let stamp = entry_stamp(root, path)?
                .with_context(|| format!("Album member disappeared at {path:?}"))?;
            members.stamps.insert(path.clone(), stamp);
        }
    }
    Ok(members)
}
