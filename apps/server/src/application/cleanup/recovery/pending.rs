use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, de::IgnoredAny};

use super::ProtectedPaths;
use crate::{
    application::{albums::RetargetState, sidecars::ALBUM_CONTRIBUTION_WINNERS_PREFIX},
    infrastructure::{
        filesystem::{duplicate_delete, links, merge_audio},
        storage::ManagedLink,
    },
};

pub(super) fn attachment(
    paths: &mut ProtectedPaths,
    kind: &str,
    source: &str,
    payload: &str,
) -> Result<()> {
    // Winner receipts confirm audio outputs. Unfinished attachment publications
    // have a separate donor checkpoint with the paths cleanup must protect.
    if kind == "job_sidecars" && source.starts_with(ALBUM_CONTRIBUTION_WINNERS_PREFIX) {
        return Ok(());
    }
    if kind == "group_inputs" {
        #[derive(Deserialize)]
        struct Inputs {
            planned: BTreeMap<String, Planned>,
        }
        #[derive(Deserialize)]
        struct Planned {
            target: String,
        }
        let inputs: Inputs = serde_json::from_str(payload)?;
        paths.tree(source);
        for planned in inputs.planned.into_values() {
            paths.file(&planned.target);
        }
        return Ok(());
    }

    #[derive(Deserialize)]
    struct Work {
        source: String,
        target: String,
        files: Vec<Companion>,
        output: Option<Output>,
    }
    #[derive(Deserialize)]
    struct Companion {
        work: Vec<CompanionEntry>,
    }
    #[derive(Deserialize)]
    struct CompanionEntry {
        retarget: Option<CompanionRetarget>,
    }
    #[derive(Deserialize)]
    struct CompanionRetarget {
        source: String,
        target: String,
        checkpoint: Option<RetargetState>,
    }
    #[derive(Deserialize)]
    struct Output {
        pending: Option<OutputPending>,
    }
    #[derive(Deserialize)]
    enum OutputPending {
        Planned(IgnoredAny),
        Copy(IgnoredAny),
        Link {
            target: String,
            intent: Box<links::Intent>,
        },
    }
    let work: Work = serde_json::from_str(payload)?;
    paths.tree(&work.source);
    paths.tree(&work.target);
    for entry in work.files.into_iter().flat_map(|file| file.work) {
        if let Some(retarget) = entry.retarget {
            paths.file(&retarget.source);
            paths.file(&retarget.target);
            if let Some(checkpoint) = retarget.checkpoint {
                let (alias, old_target, stage) = checkpoint.recovery_paths();
                paths.file(alias);
                paths.file(old_target);
                paths.link_stage(&stage);
            }
        }
    }
    if let Some(OutputPending::Link { target, intent }) =
        work.output.and_then(|output| output.pending)
    {
        paths.file(&target);
        paths.link_stage(&intent.staging_path());
    }
    Ok(())
}

pub(super) fn deletion(paths: &mut ProtectedPaths, payload: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct Removal {
        intent: duplicate_delete::Intent,
        aliases: Vec<Alias>,
    }
    #[derive(Deserialize)]
    struct Alias {
        row: ManagedLink,
        checkpoint: Option<links::Removal>,
    }
    let removal: Removal = serde_json::from_str(payload)?;
    protect_deletion(paths, &removal.intent);
    for alias in removal.aliases {
        paths.file(&alias.row.link_path);
        if let Some(checkpoint) = alias.checkpoint {
            paths.link_stage(&checkpoint.staging_path());
        }
    }
    Ok(())
}

pub(super) fn disposition(paths: &mut ProtectedPaths, payload: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct Disposition {
        standard: String,
        publication: Option<(String, IgnoredAny)>,
        states: BTreeMap<String, State>,
    }
    #[derive(Deserialize)]
    enum State {
        Waiting,
        Move {
            intent: merge_audio::Intent,
            aliases: Vec<Alias>,
        },
        Delete {
            intent: duplicate_delete::Intent,
            aliases: Vec<Alias>,
        },
        Finished(IgnoredAny),
    }
    #[derive(Deserialize)]
    struct Alias {
        row: ManagedLink,
        checkpoint: Option<Checkpoint>,
    }
    #[derive(Deserialize)]
    enum Checkpoint {
        Retarget(Box<links::Intent>),
        Remove(links::Removal),
        ConfirmedRemoved,
    }
    let state: Disposition = serde_json::from_str(payload)?;
    paths.file(&state.standard);
    if let Some((path, _)) = state.publication {
        paths.file(&path);
    }
    for (path, state) in state.states {
        paths.file(&path);
        let aliases = match state {
            State::Waiting | State::Finished(_) => continue,
            State::Move { intent, aliases } => {
                for path in intent
                    .affected_paths()
                    .into_iter()
                    .chain(intent.recovery_stages())
                {
                    paths.file(&path);
                }
                aliases
            }
            State::Delete { intent, aliases } => {
                protect_deletion(paths, &intent);
                aliases
            }
        };
        for alias in aliases {
            paths.file(&alias.row.link_path);
            paths.file(&alias.row.target_path);
            match alias.checkpoint {
                Some(Checkpoint::Retarget(intent)) => paths.link_stage(&intent.staging_path()),
                Some(Checkpoint::Remove(intent)) => paths.link_stage(&intent.staging_path()),
                Some(Checkpoint::ConfirmedRemoved) | None => (),
            }
        }
    }
    Ok(())
}

fn protect_deletion(paths: &mut ProtectedPaths, intent: &duplicate_delete::Intent) {
    for path in intent.recovery_paths() {
        paths.file(path);
    }
    if let Some(stage) = intent.staging_path() {
        paths.tree(&stage);
    }
}
