mod album;
mod inputs;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

pub(super) use album::AlbumMetadata;
use inputs::FrozenInput;

use super::NamingMember;
use crate::{
    application::queue,
    domain::{
        duplicates::matching::{ArchiveIdentity, Candidate},
        jobs::ItemStatus,
        lyrics::{LyricAnalysis, LyricGroup},
        organization::{
            ArchiveOutput,
            archive_selection::{ArchiveCandidate, ArchiveLyric, ArchiveSelection, AssetSource},
        },
        refinement::{EditField, EditableTags},
    },
    infrastructure::{
        audio::tagging::{self, archive as native},
        discovery::{self, FileObservation, ReadChanged},
        filesystem::{
            DirectoryId, FileIdentity, album_copy::CopyProof, lyrics::archive as lyric_files,
            open_parent,
        },
    },
};

enum Lyric {
    Embedded(native::EmbeddedLyric),
    Sidecar(lyric_files::Input),
}

pub(super) struct Observed {
    path: String,
    proof: FrozenInput,
    native: native::Observation,
    lyrics: Vec<Lyric>,
    evidence: Vec<(LyricAnalysis, Option<LyricGroup>)>,
    protected: bool,
}

impl Observed {
    pub(super) fn read(
        root: &Path,
        path: &str,
        identity: &FileIdentity,
        stamp: &FileObservation,
        ignored: impl Fn(&str) -> bool,
    ) -> Result<Self> {
        ensure!(
            discovery::observe_file(root, path, identity)? == *stamp,
            ReadChanged
        );
        let mut native = native::read(root, path, identity)?;
        let (mut sidecars, mut protected) = lyric_files::observe(root, path)?;
        sidecars.retain(|lyric| {
            let excluded = ignored(&lyric.path);
            protected |= excluded;
            !excluded
        });
        let proof = FrozenInput::capture(root, path, identity, stamp, &sidecars)?;
        let mut evidence = Vec::new();
        let mut lyrics = Vec::new();
        for lyric in std::mem::take(&mut native.lyrics) {
            evidence.push(lyric.analyze());
            lyrics.push(Lyric::Embedded(lyric));
        }
        for lyric in sidecars {
            evidence.push(lyric.analyze());
            lyrics.push(Lyric::Sidecar(lyric));
        }
        ensure!(
            discovery::observe_file(root, path, identity)? == *stamp,
            ReadChanged
        );
        Ok(Self {
            path: path.to_owned(),
            proof,
            native,
            lyrics,
            evidence,
            protected,
        })
    }

    pub(super) fn candidate<'a>(
        &'a self,
        audio: &'a Candidate,
        identity: ArchiveIdentity<'a>,
        lyrics: &'a [ArchiveLyric<'a>],
    ) -> ArchiveCandidate<'a> {
        let mut candidate = ArchiveCandidate::new(audio, identity);
        candidate.tags = Some(&self.native.tags);
        candidate.embedded_cover = self.native.cover.as_ref().map(|(_, quality)| *quality);
        candidate.lyrics = lyrics;
        candidate
    }

    pub(super) fn lyrics(&self) -> Vec<ArchiveLyric<'_>> {
        self.evidence
            .iter()
            .map(|(analysis, group)| ArchiveLyric {
                analysis,
                group: group.as_ref(),
            })
            .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::application::albums) struct Plan {
    source: FileIdentity,
    output: ArchiveOutput,
    patch: native::Patch,
    sidecars: Vec<Sidecar>,
    contributions: BTreeMap<String, String>,
    protected: BTreeSet<String>,
    #[serde(default)]
    inputs: Option<Vec<FrozenInput>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Sidecar {
    suffix: String,
    selected: lyric_files::Input,
    replaced: Option<lyric_files::Input>,
}

impl Plan {
    pub(super) fn prepare(
        output: ArchiveOutput,
        winner: &NamingMember,
        selection: Option<(&ArchiveSelection, &[&Observed])>,
        album: Option<&AlbumMetadata>,
    ) -> Result<Option<Self>> {
        if output == ArchiveOutput::Link {
            return Ok(None);
        }
        let mut plan = Self {
            source: winner.identity.clone(),
            output,
            patch: native::Patch::default(),
            sidecars: Vec::new(),
            contributions: BTreeMap::new(),
            protected: BTreeSet::new(),
            inputs: Some(Vec::new()),
        };
        let mut decision_applied = false;
        let mut current = None;
        if let Some((decision, inputs)) = selection
            && let Some(merge) = &decision.merge
        {
            let selected = inputs
                .get(decision.winner)
                .context("archive winner is missing")?;
            ensure!(selected.path == winner.path, "archive winner changed");
            current = Some(&selected.native.tags);
            decision_applied = true;
            let pick = |index: usize| -> Result<&Observed> {
                ensure!(
                    index == decision.winner
                        || decision
                            .peers
                            .iter()
                            .any(|peer| peer.candidate == index && peer.evidence.is_ok()),
                    "unadmitted archive contribution"
                );
                inputs
                    .get(index)
                    .copied()
                    .context("archive contribution is missing")
            };
            let multiple_releases = winner
                .media
                .cache
                .as_ref()
                .is_some_and(|cache| cache.albums.albums.len() > 1);
            let mut resolved = Vec::new();
            for field in &merge.fields {
                if multiple_releases
                    && (field.field.release_common()
                        || matches!(field.field, EditField::Track | EditField::Disc))
                {
                    // Native refinement edits these fields for the whole file.
                    continue;
                }
                let input = pick(field.candidate)?;
                resolved.push(field.field);
                if set_field(
                    &mut plan.patch.tags.set,
                    &selected.native.tags,
                    &input.native.tags,
                    field.field,
                ) {
                    plan.contributions
                        .insert(field_key(field.field).into(), input.path.clone());
                }
            }
            for field in native::DescriptiveField::ALL {
                for &index in &merge.metadata_order {
                    let input = pick(index)?;
                    let values = input.native.descriptive.values(field);
                    if values.is_empty() {
                        continue;
                    }
                    if values != selected.native.descriptive.values(field) {
                        plan.patch.descriptive.set(field, values);
                        plan.contributions
                            .insert(field.key().into(), input.path.clone());
                    }
                    break;
                }
            }
            if let Some(cover) = merge.cover {
                let input = pick(cover.candidate)?;
                let (artwork, _) = input
                    .native
                    .cover
                    .as_ref()
                    .context("archive cover is missing")?;
                if selected
                    .native
                    .cover
                    .as_ref()
                    .is_none_or(|(old, _)| old != artwork)
                {
                    plan.patch.cover = Some(artwork.clone());
                    plan.contributions
                        .insert("cover".into(), input.path.clone());
                }
            }
            let protected_lyrics = merge
                .protected_lyrics
                .iter()
                .map(|(source, _)| *source)
                .collect::<Vec<_>>();
            for candidate in merge
                .unknown_lyrics
                .iter()
                .copied()
                .chain(protected_lyrics.iter().map(|source| source.candidate))
                .chain(
                    merge
                        .protected_sidecars
                        .iter()
                        .map(|source| source.candidate),
                )
            {
                plan.protected.insert(pick(candidate)?.path.clone());
            }
            if let Some(album) = album {
                plan.with_album(winner, album, current);
            }
            let mut proofs = Vec::new();
            for peer in decision.peers.iter().filter(|peer| peer.evidence.is_ok()) {
                let input = pick(peer.candidate)?;
                proofs.push(input.proof.clone());
                if input.protected
                    || input.native.unknown_lyrics
                    || input.native.has_distinct_unhandled_metadata(
                        &selected.native,
                        &resolved,
                        &plan.patch,
                    )
                {
                    plan.protected.insert(input.path.clone());
                }
            }
            plan.inputs = Some(proofs);
            for lyric in &merge.lyrics {
                let donor = pick(lyric.source.candidate)?;
                plan.add_lyric(
                    selected,
                    donor,
                    decision.winner,
                    lyric.source,
                    &protected_lyrics,
                )?;
            }
            // The current observation enumerates verified track-owned lyrics.
            // Other attachments follow the album attachment workflow.
            ensure!(
                merge.sidecars.is_empty(),
                "unavailable track-owned attachment contribution"
            );
        }
        if !decision_applied && let Some(album) = album {
            plan.with_album(winner, album, current);
        }
        Ok(
            (decision_applied || !plan.patch.is_empty() || !plan.sidecars.is_empty())
                .then_some(plan),
        )
    }

    pub(in crate::application::albums) fn contributions(&self) -> &BTreeMap<String, String> {
        &self.contributions
    }

    pub(super) fn protects(&self, source: &str) -> bool {
        self.inputs.is_none() || self.protected.contains(source)
    }

    pub(in crate::application::albums) fn verify_inputs(&self, root: &Path) -> Result<()> {
        self.verify_inputs_at(root, &BTreeMap::new())
    }

    fn verify_inputs_at(&self, root: &Path, relocated: &BTreeMap<String, String>) -> Result<()> {
        for input in self.inputs.iter().flatten() {
            input.verify(root, relocated)?;
        }
        Ok(())
    }

    fn add_lyric(
        &mut self,
        winner: &Observed,
        donor: &Observed,
        winner_index: usize,
        source: AssetSource,
        protected: &[AssetSource],
    ) -> Result<()> {
        let lyric = donor
            .lyrics
            .get(source.item)
            .context("archive lyric is missing")?;
        let group = donor.evidence[source.item]
            .1
            .as_ref()
            .context("archive lyric group is missing")?;
        let replaced = winner
            .lyrics
            .iter()
            .enumerate()
            .filter(|(item, _)| {
                winner.evidence[*item].1.as_ref() == Some(group)
                    && !protected.contains(&AssetSource {
                        candidate: winner_index,
                        item: *item,
                    })
            })
            .map(|(_, lyric)| lyric);
        match lyric {
            Lyric::Embedded(lyric) => {
                if donor.path == winner.path
                    || replaced
                        .clone()
                        .any(|value| matches!(value, Lyric::Embedded(old) if old == lyric))
                {
                    return Ok(());
                }
                self.patch.lyrics.push(native::LyricChange {
                    selected: lyric.clone(),
                    replaced: replaced
                        .filter_map(|value| match value {
                            Lyric::Embedded(lyric) => Some(lyric.clone()),
                            Lyric::Sidecar(_) => None,
                        })
                        .collect(),
                    language: group.language.clone(),
                    kind: group.kind,
                });
                self.contributions.insert(
                    format!(
                        "embedded_lyrics/{}/{:?}",
                        group.language.as_deref().unwrap_or("und"),
                        group.kind
                    ),
                    donor.path.clone(),
                );
            }
            Lyric::Sidecar(lyric) => {
                let old = replaced
                    .filter_map(|value| match value {
                        Lyric::Sidecar(old) if old.suffix.eq_ignore_ascii_case(&lyric.suffix) => {
                            Some(old)
                        }
                        _ => None,
                    })
                    .next();
                self.sidecars.push(Sidecar {
                    suffix: lyric.suffix.clone(),
                    selected: lyric.clone(),
                    replaced: old.cloned(),
                });
                self.contributions
                    .insert(format!("sidecar/{}", lyric.suffix), lyric.path.clone());
            }
        }
        Ok(())
    }

    pub(in crate::application::albums) fn begin_move(
        &self,
        root: &Path,
        path: &str,
        identity: &FileIdentity,
        relocated: BTreeMap<String, String>,
        ignored: &impl Fn(&str) -> bool,
    ) -> Result<Work> {
        self.verify_inputs_at(root, &relocated)?;
        self.begin_output(root, path, identity, None, relocated, ignored)
    }

    pub(in crate::application::albums) fn begin_copy(
        &self,
        root: &Path,
        path: &str,
        identity: &FileIdentity,
        copy: &CopyProof,
        ignored: &impl Fn(&str) -> bool,
    ) -> Result<Work> {
        self.verify_inputs(root)?;
        self.begin_output(root, path, identity, Some(copy), BTreeMap::new(), ignored)
    }

    fn begin_output(
        &self,
        root: &Path,
        path: &str,
        identity: &FileIdentity,
        copied: Option<&CopyProof>,
        relocated: BTreeMap<String, String>,
        ignored: &impl Fn(&str) -> bool,
    ) -> Result<Work> {
        let copy = self.output == ArchiveOutput::Copy;
        ensure!(
            self.output != ArchiveOutput::Link,
            "link audio cannot be assembled"
        );
        ensure!(
            copy == copied.is_some(),
            "missing verified copy publication"
        );
        ensure!(
            self.source.same_file(identity) != copy,
            "archive output is not the selected physical entity"
        );
        let stamp = discovery::observe_file(root, path, identity)?;
        if let Some(proof) = copied {
            ensure!(
                &proof.audio.identity == identity
                    && proof.audio.physical_identity == stamp.identity,
                ReadChanged
            );
        }
        let (directory, audio) = open_parent(root, path)?;
        let parent = Path::new(path)
            .parent()
            .context("Missing archive output directory")?;
        let mut sidecars = Vec::with_capacity(self.sidecars.len());
        let mut targets = BTreeSet::new();
        for sidecar in &self.sidecars {
            let name = format!(
                "{}{}",
                crate::domain::music_unit::stem(audio),
                sidecar.suffix
            );
            if ignored(&parent.join(name).to_string_lossy()) {
                continue;
            }
            ensure!(
                targets.insert(sidecar.suffix.to_lowercase()),
                "selected lyrics share an archive filename"
            );
            sidecars.push(lyric_files::WriteLyric::prepare(
                root,
                path,
                &sidecar.suffix,
                &sidecar.selected,
                sidecar.replaced.as_ref(),
                copied,
            )?);
        }
        let tags = if self.patch.is_empty() {
            None
        } else {
            Some(native::plan(
                root,
                path,
                identity,
                stamp.changed,
                &self.patch,
            )?)
        };
        ensure!(
            discovery::observe_file(root, path, identity)? == stamp,
            ReadChanged
        );
        Ok(Work {
            path: path.to_owned(),
            ancestors: directory.ancestors,
            original: identity.clone(),
            original_change: stamp.changed,
            tags,
            audio: None,
            sidecars,
            inputs: self.inputs.clone().unwrap_or_default(),
            relocated,
        })
    }
}

fn field_key(field: EditField) -> &'static str {
    match field {
        EditField::Title => "title",
        EditField::Artist => "artist",
        EditField::Album => "album",
        EditField::AlbumArtist => "album_artist",
        EditField::Date => "date",
        EditField::ReleaseId => "release_id",
        EditField::RecordingId => "recording_id",
        EditField::Track => "track",
        EditField::Disc => "disc",
        EditField::Lyrics => "lyrics",
    }
}

fn set_field(
    patch: &mut EditableTags,
    current: &EditableTags,
    source: &EditableTags,
    field: EditField,
) -> bool {
    fn change<T: Clone + Eq>(
        dest: &mut Option<T>,
        current: &Option<T>,
        source: &Option<T>,
    ) -> bool {
        if source.is_none() || source == current {
            return false;
        }
        dest.clone_from(source);
        true
    }
    match field {
        EditField::Title => change(&mut patch.title, &current.title, &source.title),
        EditField::Artist => change(&mut patch.artist, &current.artist, &source.artist),
        EditField::Album => change(&mut patch.album, &current.album, &source.album),
        EditField::AlbumArtist => change(
            &mut patch.album_artist,
            &current.album_artist,
            &source.album_artist,
        ),
        EditField::Date => change(&mut patch.date, &current.date, &source.date),
        EditField::ReleaseId => change(
            &mut patch.release_id,
            &current.release_id,
            &source.release_id,
        ),
        EditField::RecordingId => change(
            &mut patch.recording_id,
            &current.recording_id,
            &source.recording_id,
        ),
        EditField::Track => change(&mut patch.track, &current.track, &source.track),
        EditField::Disc => change(&mut patch.disc, &current.disc, &source.disc),
        EditField::Lyrics => false,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::application::albums) struct Work {
    path: String,
    ancestors: Vec<DirectoryId>,
    original: FileIdentity,
    original_change: (i64, i64),
    tags: Option<tagging::TagIntent>,
    audio: Option<AudioReceipt>,
    sidecars: Vec<lyric_files::WriteLyric>,
    #[serde(default)]
    inputs: Vec<FrozenInput>,
    #[serde(default)]
    relocated: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::application) struct AudioReceipt {
    identity: FileIdentity,
    physical: String,
    changed: (i64, i64),
}

impl Work {
    pub(in crate::application::albums) fn apply(
        &mut self,
        root: &Path,
        published_only: bool,
        checkpoint: &mut impl FnMut(&Self) -> Result<()>,
    ) -> Result<Receipt> {
        ensure!(
            open_parent(root, &self.path)?.0.ancestors == self.ancestors,
            ReadChanged
        );
        let before_publish = || {
            queue::check_cancelled()?;
            for input in &self.inputs {
                input.verify(root, &self.relocated)?;
            }
            Ok(())
        };
        if self.audio.is_none() {
            let identity = loop {
                let Some(intent) = self.tags.as_ref() else {
                    ensure!(
                        discovery::observe_file(root, &self.path, &self.original)?.changed
                            == self.original_change,
                        ReadChanged
                    );
                    break self.original.clone();
                };
                if !published_only {
                    queue::check_cancelled()?;
                }
                let step = native::advance(root, intent, published_only, &before_publish)?;
                match step {
                    tagging::Step::Checkpoint(next) => {
                        self.tags = Some(next);
                        checkpoint(self)?;
                    }
                    tagging::Step::Done(item) => {
                        ensure!(
                            item.status == ItemStatus::Updated,
                            "archive tag write failed: {:?}",
                            item.reason
                        );
                        break intent
                            .output_identity()
                            .cloned()
                            .context("archive tag result is unverified")?;
                    }
                }
            };
            let observed = discovery::observe_file(root, &self.path, &identity)?;
            self.audio = Some(AudioReceipt {
                identity,
                physical: observed.identity,
                changed: observed.changed,
            });
            self.tags = None;
            checkpoint(self)?;
        }
        let audio = self
            .audio
            .clone()
            .context("missing archive audio checkpoint")?;
        let mut sidecars = Vec::with_capacity(self.sidecars.len());
        for index in 0..self.sidecars.len() {
            loop {
                if !published_only {
                    queue::check_cancelled()?;
                }
                audio.verify(root, &self.path)?;
                if self.sidecars[index].advance(
                    root,
                    &self.path,
                    &audio.identity,
                    &self.ancestors,
                    published_only,
                    &before_publish,
                )? {
                    break;
                }
                checkpoint(self)?;
            }
            sidecars.push(self.sidecars[index].receipt()?);
        }
        let receipt = Receipt {
            path: self.path.clone(),
            identity: audio.identity.clone(),
            changed: audio.identity != self.original
                || sidecars.iter().any(|receipt| receipt.changed),
            ancestors: self.ancestors.clone(),
            audio,
            sidecars,
        };
        receipt.verify(root)?;
        Ok(receipt)
    }
}

impl AudioReceipt {
    pub(in crate::application) fn matches_stamp(&self, stamp: &discovery::AudioStamp) -> bool {
        &self.identity == stamp.file_identity()
            && self.physical == stamp.physical_identity()
            && self.changed == stamp.changed()
    }

    fn verify(&self, root: &Path, path: &str) -> Result<()> {
        let current = discovery::observe_file(root, path, &self.identity)?;
        ensure!(
            current.identity == self.physical && current.changed == self.changed,
            ReadChanged
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::application::albums) struct Receipt {
    pub identity: FileIdentity,
    pub changed: bool,
    path: String,
    ancestors: Vec<DirectoryId>,
    audio: AudioReceipt,
    sidecars: Vec<lyric_files::Receipt>,
}

impl Receipt {
    pub(in crate::application::albums) fn audio_at(&self, path: &str) -> Result<&AudioReceipt> {
        ensure!(self.path == path, ReadChanged);
        Ok(&self.audio)
    }

    pub(in crate::application::albums) fn refresh_lyric_moves(
        &self,
        moves: &mut [(String, String, FileIdentity)],
    ) {
        for (_, path, identity) in moves {
            if let Some(replacement) = self
                .sidecars
                .iter()
                .find_map(|lyric| lyric.replacement(&self.path, path, identity))
            {
                identity.clone_from(replacement);
            }
        }
    }

    pub(in crate::application::albums) fn verify(&self, root: &Path) -> Result<()> {
        ensure!(
            open_parent(root, &self.path)?.0.ancestors == self.ancestors,
            ReadChanged
        );
        self.audio.verify(root, &self.path)?;
        for lyric in &self.sidecars {
            lyric.verify(root, &self.path)?;
        }
        Ok(())
    }
}
