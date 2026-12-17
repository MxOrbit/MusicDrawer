use std::collections::BTreeSet;

use anyhow::{Result, ensure};
use tokio::task::spawn_blocking;

use super::{Application, root_key};
use crate::{
    domain::{inventory::InventoryInput, sources::contains_path},
    infrastructure::{
        discovery::{ScanPath, ScanRoot},
        monitor,
        storage::{InventorySelectionChanged, SelectionMemory, common_directory},
    },
};

#[derive(Debug)]
pub(crate) struct MusicRootChanged;

impl std::fmt::Display for MusicRootChanged {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("the music root no longer matches the directory opened at startup")
    }
}

impl std::error::Error for MusicRootChanged {}

fn require_root(path: &std::path::Path, expected: &str) -> Result<()> {
    ensure!(
        root_key(path).is_ok_and(|actual| actual == expected),
        MusicRootChanged
    );
    Ok(())
}

impl Application {
    pub(crate) async fn verified_inventory_root(&self) -> Result<&str> {
        let expected = self.inventory_root_key()?;
        let path = self.root.clone();
        let expected_key = expected.to_owned();
        spawn_blocking(move || require_root(&path, &expected_key)).await??;
        Ok(expected)
    }

    /// Probe the inventory snapshot outside any SQL transaction. Admission compares the
    /// same snapshot under its inventory write lock before publishing the preferences.
    pub(super) async fn live_preference_paths(
        &self,
        root: &str,
        inputs: Vec<InventoryInput>,
    ) -> Result<(Vec<InventoryInput>, Vec<String>)> {
        let path = self.root.clone();
        let expected_root = root.to_owned();
        spawn_blocking(move || {
            require_root(&path, &expected_root)?;
            let scan = ScanRoot::open(&path)?;
            let live = inputs
                .iter()
                .filter(|input| {
                    let Ok(ScanPath::Audio(stamp)) = scan.probe(&input.path) else {
                        return false;
                    };
                    stamp.physical_identity() == input.file.identity
                        && (!input.file.identity.ends_with(":-")
                            || monitor::fingerprint(&path, &input.path).is_ok_and(
                                |(version, identity)| {
                                    version == input.file.version
                                        && &identity == stamp.file_identity()
                                },
                            ))
                })
                .map(|input| input.path.clone())
                .collect();
            require_root(&path, &expected_root)?;
            Ok((inputs, live))
        })
        .await?
    }

    pub(super) async fn manual_selection_memory(
        &self,
        root: &str,
        directory: &str,
        ids: &[String],
    ) -> Result<Option<SelectionMemory>> {
        let inputs = self.store.active_selection(root, ids).await?;
        ensure!(
            !ids.is_empty()
                && inputs.len() == ids.len()
                && inputs
                    .iter()
                    .all(|input| contains_path(directory, &input.path)),
            InventorySelectionChanged
        );
        let (inputs, live) = self.live_preference_paths(root, inputs).await?;
        if live.is_empty() {
            return Ok(None);
        }
        let directory = self.configuration_parent(&live).await?;
        Ok(Some(SelectionMemory { inputs, directory }))
    }

    pub(super) async fn configuration_parent(&self, live: &[String]) -> Result<String> {
        // Case-only renames can leave siblings indexed under different spellings
        // until both directories have been scanned. Resolve those spellings first.
        let parents: BTreeSet<_> = live
            .iter()
            .map(|path| path.rsplit_once('/').map_or("", |(parent, _)| parent))
            .collect();
        let mut parents: Vec<_> = parents.into_iter().map(str::to_owned).collect();
        self.normalize_directory_paths(&mut parents).await?;
        Ok(common_directory(parents.iter().map(String::as_str)))
    }

    pub(crate) async fn selected_configuration_directory(
        &self,
        root: &str,
        directory: &str,
        ids: &[String],
    ) -> Result<String> {
        self.manual_selection_memory(root, directory, ids)
            .await?
            .map(|memory| memory.directory)
            .ok_or_else(|| InventorySelectionChanged.into())
    }
}
