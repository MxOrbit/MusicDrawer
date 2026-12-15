use std::{collections::BTreeSet, io::Read, path::Path};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::{FileIdentity, PublishedPrimary, check_cancelled, discovery, duplicate_delete, retry};
use crate::{
    application::albums::music::strict,
    domain::admission::normalized_path,
    infrastructure::filesystem::{
        self,
        activity::{self, GuardResult, MoveBusy},
        cue,
    },
};

pub(super) fn blocks(root: &Path, loser: &str, standard: &str) -> bool {
    let parent = |path: &str| {
        let (parent, _) = path.rsplit_once('/').unwrap_or(("", path));
        filesystem::open_directory(root, parent)
            .ok()
            .map(|directory| directory.ancestors)
    };
    parent(loser).is_some_and(|loser| parent(standard) == Some(loser))
}

pub(super) fn relocated(root: &Path, unit: &VerifiedUnit, path: &str) -> bool {
    !filesystem::identity(root, &unit.path).is_ok_and(|source| source.same_file(&unit.identity))
        && discovery::observe_file(root, path, &unit.identity)
            .is_ok_and(|observed| observed.identity == unit.physical)
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::application::albums::music) struct VerifiedUnit {
    pub(super) path: String,
    pub(super) identity: FileIdentity,
    pub(super) physical: String,
    pub(super) version: String,
    pub(super) changed: (i64, i64),
    pub(super) evidence: duplicate_delete::Evidence,
    pub(super) shared_lyrics: BTreeSet<String>,
    companions: String,
}

impl VerifiedUnit {
    pub(in crate::application::albums::music) fn capture(
        root: &Path,
        path: &str,
        identity: &FileIdentity,
        observation: &discovery::FileObservation,
    ) -> Result<Option<Self>> {
        let proof = (|| {
            let guard = match activity::try_guard(root, path, Some(identity))? {
                GuardResult::Ready(guard) => guard,
                GuardResult::Changed => return Ok(None),
                GuardResult::Busy => return Err(MoveBusy::at(path)),
            };
            let companions = strict::stamp(root, path, None)?;
            let bytes = digest(guard.file())?;
            let Some(evidence) = duplicate_delete::capture(root, path, identity, &bytes)? else {
                return Ok(None);
            };
            let shared_lyrics = evidence.shared_for_archive(root)?;
            ensure!(
                guard.recheck()?
                    && discovery::observe_file(root, path, identity)? == *observation
                    && strict::stamp(root, path, None)? == companions,
                discovery::ReadChanged
            );
            Ok(Some(Self {
                path: path.to_owned(),
                identity: identity.clone(),
                physical: observation.identity.clone(),
                version: observation.version.clone(),
                changed: observation.changed,
                evidence,
                shared_lyrics,
                companions,
            }))
        })();
        available(proof).map(Option::flatten)
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &str> {
        self.evidence.paths()
    }

    pub(super) fn current(&self, root: &Path) -> Result<bool> {
        let proof = (|| {
            let observation = discovery::observe_file(root, &self.path, &self.identity)?;
            Ok(observation.identity == self.physical
                && observation.version == self.version
                && observation.changed == self.changed
                && strict::stamp(root, &self.path, None)? == self.companions)
        })();
        Ok(available(proof)?.unwrap_or(false))
    }

    /// A CUE belongs to the album. A single loser disposition cannot rewrite
    /// its references or invalidate a sheet for the remaining tracks.
    pub(super) fn unreferenced(&self, root: &Path, directory: &str) -> Result<bool> {
        let expected = normalized_path(&self.path);
        let mut parent = Path::new(&self.path).parent();
        let boundary = normalized_path(directory);
        let result = (|| {
            while let Some(path) = parent {
                check_cancelled()?;
                let Some(name) = path.to_str() else {
                    return Ok(false);
                };
                for cue in cue::discover_directory(root, name)? {
                    if cue::capture(root, &cue)?
                        .references()?
                        .iter()
                        .any(|path| normalized_path(path) == expected)
                    {
                        return Ok(false);
                    }
                }
                if normalized_path(name) == boundary {
                    break;
                }
                parent = path.parent();
            }
            Ok(true)
        })();
        Ok(available(result)?.unwrap_or(false))
    }
}

pub(super) fn output_current(
    root: &Path,
    winner: &VerifiedUnit,
    publication: Option<&(String, PublishedPrimary)>,
) -> Result<bool> {
    let Some((path, receipt)) = publication else {
        return Ok(false);
    };
    let proof = (|| {
        let observed = discovery::observe_file(root, path, &winner.identity)?;
        Ok(receipt.identity == winner.physical
            && receipt.matches(&observed)
            && receipt.companions == strict::stamp(root, path, None)?)
    })();
    Ok(available(proof)?.unwrap_or(false))
}

pub(super) fn keeper(
    root: &Path,
    winner: &VerifiedUnit,
    publication: Option<&(String, PublishedPrimary)>,
) -> Result<Option<duplicate_delete::Evidence>> {
    let Some((path, _)) = publication else {
        return Ok(None);
    };
    if !output_current(root, winner, publication)? {
        return Ok(None);
    }
    let proof = (|| {
        let observed = discovery::observe_file(root, path, &winner.identity)?;
        let Some(output) = VerifiedUnit::capture(root, path, &winner.identity, &observed)? else {
            return Ok(None);
        };
        // Audio and required accompanying lyrics must still be present. A
        // fresh observation after a lost SQL receipt cannot establish this.
        let identical = winner
            .evidence
            .music_unit()
            .compare(&output.evidence.music_unit())
            == crate::domain::music_unit::UnitComparison::Identical;
        Ok((identical && output_current(root, winner, publication)?).then_some(output.evidence))
    })();
    Ok(available(proof)?.flatten())
}

pub(super) fn record_assembly(
    root: &Path,
    path: &str,
    identity: &FileIdentity,
    receipt: &PublishedPrimary,
) -> Result<Option<VerifiedUnit>> {
    let observed = discovery::observe_file(root, path, identity)?;
    if !receipt.matches(&observed) {
        return Ok(None);
    }
    Ok(VerifiedUnit::capture(root, path, identity, &observed)?
        .filter(|verified| verified.companions == receipt.companions))
}

fn digest(mut file: &std::fs::File) -> Result<String> {
    let size = file.metadata()?.len();
    let mut hash = blake3::Hasher::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        check_cancelled()?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        ensure!(hash.count() <= size, discovery::ReadChanged);
    }
    ensure!(hash.count() == size, discovery::ReadChanged);
    Ok(hash.finalize().to_hex().to_string())
}

fn available<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            check_cancelled()?;
            if error.is::<MoveBusy>() || error.is::<discovery::ScanReadBusy>() {
                return Err(retry(error));
            }
            tracing::debug!(%error, "archive disposition evidence could not be verified");
            Ok(None)
        }
    }
}
