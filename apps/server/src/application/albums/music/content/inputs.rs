use std::{collections::BTreeMap, path::Path};

use serde::{Deserialize, Serialize};

use super::{FileIdentity, FileObservation, ReadChanged, Result, discovery, ensure, lyric_files};
use crate::{
    application::albums::music::strict::digest,
    infrastructure::filesystem::activity::{self, FileGuard, GuardResult, MoveBusy},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct FrozenInput {
    path: String,
    identity: FileIdentity,
    physical: String,
    version: String,
    changed: (i64, i64),
    digest: [u8; 32],
    sidecars: Vec<lyric_files::SourceProof>,
}

impl FrozenInput {
    pub(super) fn capture(
        root: &Path,
        path: &str,
        identity: &FileIdentity,
        stamp: &FileObservation,
        sidecars: &[lyric_files::Input],
    ) -> Result<Self> {
        let guard = guard(root, path, identity)?;
        let input = Self {
            path: path.into(),
            identity: identity.clone(),
            physical: stamp.identity.clone(),
            version: stamp.version.clone(),
            changed: stamp.changed,
            digest: digest(&guard)?,
            sidecars: sidecars
                .iter()
                .map(lyric_files::Input::source_proof)
                .collect(),
        };
        ensure!(
            guard.recheck()? && discovery::observe_file(root, path, identity)? == *stamp,
            ReadChanged
        );
        Ok(input)
    }

    pub(super) fn verify(&self, root: &Path, relocated: &BTreeMap<String, String>) -> Result<()> {
        let target = relocated.get(&self.path);
        let path = target.map_or(self.path.as_str(), String::as_str);
        let guard = guard(root, path, &self.identity)?;
        let stamp = discovery::observe_file(root, path, &self.identity)?;
        ensure!(
            stamp.identity == self.physical
                && (target.is_some()
                    || (stamp.version == self.version && stamp.changed == self.changed))
                && digest(&guard)? == self.digest,
            ReadChanged
        );
        for sidecar in &self.sidecars {
            sidecar.verify(root, path, target.is_some())?;
        }
        ensure!(guard.recheck()?, ReadChanged);
        Ok(())
    }
}

fn guard(root: &Path, path: &str, expected: &FileIdentity) -> Result<FileGuard> {
    match activity::try_guard(root, path, Some(expected))? {
        GuardResult::Ready(guard) => Ok(guard),
        GuardResult::Changed => Err(ReadChanged.into()),
        GuardResult::Busy => Err(MoveBusy::at(path)),
    }
}
