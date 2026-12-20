mod album;
mod inputs;
mod locked_lyrics;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

pub(super) use album::{AlbumMetadata, Prepared};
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
        tagging::TagField,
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
            let excluded = !lyric.in_scope(&ignored);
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    omitted: Vec<TagField>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sidecars_locked: bool,
    sidecars: Vec<Sidecar>,
    contributions: BTreeMap<String, String>,
    protected: BTreeSet<String>,
    inputs: Vec<FrozenInput>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Sidecar {
    suffix: String,
    selected: lyric_files::Input,
    replaced: Option<lyric_files::Input>,
}

impl Plan {
    fn new(source: FileIdentity, output: ArchiveOutput) -> Self {
        Self {
            source,
            output,
            patch: native::Patch::default(),
            omitted: Vec::new(),
            sidecars_locked: false,
            sidecars: Vec::new(),
            contributions: BTreeMap::new(),
            protected: BTreeSet::new(),
            inputs: Vec::new(),
        }
    }

    pub(super) fn prepare(
        output: ArchiveOutput,
        winner: &NamingMember,
        selection: Option<(&ArchiveSelection, &[&Observed])>,
        album: Option<&AlbumMetadata>,
    ) -> Result<Option<Self>> {
        if output == ArchiveOutput::Link {
            return Ok(None);
        }
        let mut plan = Self::new(winner.identity.clone(), output);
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
            plan.inputs = proofs;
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

    pub(in crate::application::albums) fn protects(&self, source: &str) -> bool {
        self.protected.contains(source)
    }

    // Selection and album unification share this final patch. A lock applies
    // to the selected file, not to metadata it can supply to other tracks.
    pub(in crate::application::albums) fn respect_locks(&mut self, locked: &[TagField]) {
        if locked.is_empty() {
            return;
        }
        let tags = &mut self.patch.tags;
        for field in EditField::ALL {
            let tag = TagField::from(field);
            if !locked.contains(&tag) {
                continue;
            }
            let descriptive = match field {
                EditField::Genre => Some(native::DescriptiveField::Genre),
                EditField::Publisher => Some(native::DescriptiveField::Publisher),
                _ => None,
            };
            let mut removed = tags.touches(field);
            if let Some(field) = descriptive
                && !self.patch.descriptive.values(field).is_empty()
            {
                self.patch.descriptive.set(field, &[]);
                removed = true;
            }
            if field == EditField::Lyrics {
                removed |= !self.patch.lyrics.is_empty();
                self.patch.lyrics.clear();
                tags.lyric_edits.clear();
                // A sidecar-only omission must not invalidate an unrelated
                // audio checkpoint or imply embedded lyrics were published.
                self.sidecars_locked = true;
                self.sidecars.clear();
            }
            if removed {
                self.omitted.push(tag);
            }
        }
        let allowed = |field: EditField| !locked.contains(&TagField::from(field));
        tags.set = tags.set.select(allowed);
        tags.clear.retain(|&field| allowed(field));
        if locked.contains(&TagField::Artwork)
            && (self.patch.cover.is_some() || tags.cover.is_some())
        {
            self.patch.cover = None;
            tags.cover = None;
            self.omitted.push(TagField::Artwork);
        }
        self.contributions.retain(|key, donor| {
            let skipped = (self.sidecars_locked && key.starts_with("sidecar/"))
                || self.omitted.iter().any(|field| match field {
                    TagField::Artwork => key == "cover",
                    TagField::Lyrics => key.starts_with("embedded_lyrics/") || key == "lyrics",
                    _ => key == field.as_str(),
                });
            if skipped {
                // A skipped contribution is not evidence that the donor can be deleted.
                self.protected.insert(donor.clone());
            }
            !skipped
        });
    }

    pub(in crate::application::albums) fn verify_inputs(&self, root: &Path) -> Result<()> {
        self.verify_inputs_at(root, &BTreeMap::new())
    }

    fn verify_inputs_at(&self, root: &Path, relocated: &BTreeMap<String, String>) -> Result<()> {
        for input in &self.inputs {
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
        let tags = self.plan_tags(root, path, identity, stamp.changed)?;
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
            omitted: self.omitted.clone(),
            audio: None,
            sidecars,
            discarded_lyric: None,
            inputs: self.inputs.clone(),
            relocated,
        })
    }

    fn plan_tags(
        &self,
        root: &Path,
        path: &str,
        identity: &FileIdentity,
        changed: (i64, i64),
    ) -> Result<Option<tagging::TagIntent>> {
        if self.patch.is_empty() {
            return Ok(None);
        }
        native::plan(root, path, identity, changed, &self.patch).map(Some)
    }
}

fn field_key(field: EditField) -> &'static str {
    TagField::from(field).as_str()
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
        EditField::Composer => change(&mut patch.composer, &current.composer, &source.composer),
        EditField::Lyricist => change(&mut patch.lyricist, &current.lyricist, &source.lyricist),
        EditField::Conductor => change(&mut patch.conductor, &current.conductor, &source.conductor),
        EditField::Isrc => change(&mut patch.isrc, &current.isrc, &source.isrc),
        EditField::Copyright => change(&mut patch.copyright, &current.copyright, &source.copyright),
        // Preserve complete native lists and lyric versions via their own merge paths.
        EditField::Genre | EditField::Publisher | EditField::Lyrics => false,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::application::albums) struct Work {
    path: String,
    ancestors: Vec<DirectoryId>,
    original: FileIdentity,
    original_change: (i64, i64),
    tags: Option<tagging::TagIntent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    omitted: Vec<TagField>,
    audio: Option<AudioReceipt>,
    sidecars: Vec<lyric_files::WriteLyric>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discarded_lyric: Option<lyric_files::LyricStage>,
    inputs: Vec<FrozenInput>,
    relocated: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::application) struct AudioReceipt {
    identity: FileIdentity,
    physical: String,
    changed: (i64, i64),
}

impl Work {
    pub(in crate::application::albums) fn refresh_contributions(
        &self,
        plan: &Plan,
        reported: &mut BTreeMap<String, String>,
    ) {
        if self.respects(plan) {
            reported.clone_from(plan.contributions());
            return;
        }
        // Audio and each sidecar have independent publication checkpoints.
        // A late lock can leave only a prefix of the original lyrics installed.
        if self.tags_respect(plan) {
            reported.clone_from(plan.contributions());
        }
        if plan.sidecars_locked {
            reported.retain(|key, _| !key.starts_with("sidecar/"));
            for write in &self.sidecars {
                let (suffix, donor) = write.contribution();
                reported.insert(format!("sidecar/{suffix}"), donor.to_owned());
            }
        }
    }

    fn respects(&self, plan: &Plan) -> bool {
        self.tags_respect(plan) && (!plan.sidecars_locked || self.sidecars.is_empty())
    }

    fn tags_respect(&self, plan: &Plan) -> bool {
        plan.omitted
            .iter()
            .all(|field| self.omitted.contains(field))
    }

    pub(in crate::application::albums) fn apply(
        &mut self,
        root: &Path,
        plan: &Plan,
        published_only: bool,
        checkpoint: &mut impl FnMut(&Self) -> Result<()>,
    ) -> Result<Receipt> {
        ensure!(
            open_parent(root, &self.path)?.0.ancestors == self.ancestors,
            ReadChanged
        );
        // A resumed assembly can still contain a private audio stage produced
        // from the old patch. Rebuild only after proving it was never installed.
        if !published_only
            && !self.tags_respect(plan)
            && let Some(intent) = &self.tags
            && (intent.output_identity().is_none()
                || crate::infrastructure::filesystem::identity(root, &self.path)? == self.original)
        {
            if let Some(cleanup) = intent.timeout_cleanup(root)? {
                self.tags = Some(cleanup);
                checkpoint(self)?;
                self.tags
                    .as_ref()
                    .expect("cleanup checkpoint")
                    .discard_unpublished(root)?;
            }
            self.tags = plan.plan_tags(root, &self.path, &self.original, self.original_change)?;
            self.omitted.clone_from(&plan.omitted);
            checkpoint(self)?;
        }
        if self.discarded_lyric.is_some() || (!published_only && plan.sidecars_locked) {
            self.reconcile_locked_lyrics(root, checkpoint)?;
        }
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
                let reconcile_only = published_only || !self.tags_respect(plan);
                let step = native::advance(root, intent, reconcile_only, &before_publish)?;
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
                    published_only || plan.sidecars_locked,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{domain::tagging::Artwork, infrastructure::filesystem::identity};

    fn pending_lyric(root: &Path, replace: bool) -> Result<(Plan, Work)> {
        std::fs::write(root.join("song.wav"), b"audio")?;
        std::fs::write(root.join("donor.wav"), b"other audio")?;
        std::fs::write(root.join("donor.zh.lrc"), b"[00:01]donor")?;
        if replace {
            std::fs::write(root.join("song.zh.lrc"), b"original")?;
        }
        let source = identity(root, "song.wav")?;
        let mut plan = Plan::new(source.clone(), ArchiveOutput::Move);
        let selected = lyric_files::observe(root, "donor.wav")?.0.pop().unwrap();
        plan.contributions.insert(
            format!("sidecar/{}", selected.suffix),
            selected.path.clone(),
        );
        plan.sidecars.push(Sidecar {
            suffix: selected.suffix.clone(),
            selected,
            replaced: lyric_files::observe(root, "song.wav")?.0.pop(),
        });
        let work = plan.begin_move(root, "song.wav", &source, BTreeMap::new(), &|_| false)?;
        Ok((plan, work))
    }

    #[test]
    fn lyrics_lock_withdraws_pending_and_staged_writes_across_cleanup_retries() -> Result<()> {
        for replace in [false, true] {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let (mut plan, mut work) = pending_lyric(&root, replace)?;
            let mut planned = work.clone();
            let mut checkpoints = Vec::new();
            let interrupted = work.apply(&root, &plan, false, &mut |state| {
                checkpoints.push(serde_json::to_vec(state)?);
                ensure!(checkpoints.len() < 2, "interrupt after staging");
                Ok(())
            });
            assert!(interrupted.is_err());
            let mut staged: Work = serde_json::from_slice(&checkpoints[1])?;
            plan.respect_locks(&[TagField::Lyrics]);
            assert!(plan.sidecars.is_empty() && plan.contributions.is_empty());
            assert!(plan.protects("donor.zh.lrc"));
            assert!(staged.tags_respect(&plan) && !staged.respects(&plan));
            let plan: Plan = serde_json::from_slice(&serde_json::to_vec(&plan)?)?;
            assert!(!planned.apply(&root, &plan, false, &mut |_| Ok(()))?.changed);
            assert!(planned.respects(&plan));

            let mut cleanup = None;
            let receipt = staged.apply(&root, &plan, false, &mut |state| {
                if state.discarded_lyric.is_some() {
                    cleanup = Some(serde_json::to_vec(state)?);
                }
                Ok(())
            })?;
            assert!(!receipt.changed && staged.respects(&plan));
            let mut retry: Work = serde_json::from_slice(&cleanup.context("missing cleanup")?)?;
            assert!(!retry.apply(&root, &plan, false, &mut |_| Ok(()))?.changed);
            assert_eq!(
                std::fs::read_dir(&root)?.count(),
                if replace { 4 } else { 3 }
            );
            assert_eq!(std::fs::read(root.join("donor.zh.lrc"))?, b"[00:01]donor");
            if replace {
                assert_eq!(std::fs::read(root.join("song.zh.lrc"))?, b"original");
            } else {
                assert!(!root.join("song.zh.lrc").exists());
            }
        }
        Ok(())
    }

    #[test]
    fn lyrics_lock_cleanup_refuses_a_replaced_stage() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let (mut plan, mut work) = pending_lyric(&root, true)?;
        let mut checkpoints = 0;
        let interrupted = work.apply(&root, &plan, false, &mut |_| {
            checkpoints += 1;
            ensure!(checkpoints < 2, "interrupt after staging");
            Ok(())
        });
        assert!(interrupted.is_err());
        let stage = std::fs::read_dir(&root)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "tmp"))
            .context("missing lyric stage")?;
        plan.respect_locks(&[TagField::Lyrics]);
        let result = work.apply(&root, &plan, false, &mut |state| {
            if state.discarded_lyric.is_some() {
                std::fs::write(root.join("other"), b"foreign")?;
                std::fs::rename(root.join("other"), &stage)?;
            }
            Ok(())
        });
        assert!(result.unwrap_err().is::<ReadChanged>());
        assert_eq!(std::fs::read(stage)?, b"foreign");
        assert_eq!(std::fs::read(root.join("song.zh.lrc"))?, b"original");
        Ok(())
    }

    #[test]
    fn lyrics_lock_reconciles_an_exchange_with_a_lost_acknowledgement() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let (mut plan, mut work) = pending_lyric(&root, true)?;
        let original = identity(&root, "song.zh.lrc")?;
        let mut checkpoints = Vec::new();
        let interrupted = work.apply(&root, &plan, false, &mut |state| {
            checkpoints.push(serde_json::to_vec(state)?);
            ensure!(checkpoints.len() < 3, "lost exchange acknowledgement");
            Ok(())
        });
        assert!(interrupted.is_err());
        let installed = identity(&root, "song.zh.lrc")?;
        assert_ne!(installed, original);
        let mut staged: Work = serde_json::from_slice(&checkpoints[1])?;
        plan.respect_locks(&[TagField::Lyrics]);
        let receipt = staged.apply(&root, &plan, false, &mut |_| Ok(()))?;
        assert!(receipt.changed);
        assert!(!staged.respects(&plan));
        let mut reported = BTreeMap::from([
            ("sidecar/.zh.lrc".into(), "donor.zh.lrc".into()),
            ("sidecar/.en.lrc".into(), "donor.en.lrc".into()),
        ]);
        staged.refresh_contributions(&plan, &mut reported);
        assert_eq!(
            reported,
            BTreeMap::from([("sidecar/.zh.lrc".into(), "donor.zh.lrc".into())])
        );
        let mut moves = [("raw.zh.lrc".into(), "song.zh.lrc".into(), original)];
        receipt.refresh_lyric_moves(&mut moves);
        assert_eq!(moves[0].2, installed);
        assert_eq!(identity(&root, "song.zh.lrc")?, installed);
        assert_eq!(std::fs::read_dir(&root)?.count(), 4);
        Ok(())
    }

    #[test]
    fn archive_locks_cover_native_lists_and_extended_text_fields() -> Result<()> {
        use native::DescriptiveField::{Genre, Publisher};
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        std::fs::write(root.join("song.wav"), b"audio")?;
        let mut plan = Plan::new(identity(&root, "song.wav")?, ArchiveOutput::Copy);
        let donor = EditableTags {
            composer: Some("Composer".into()),
            lyricist: Some("Lyricist".into()),
            conductor: Some("Conductor".into()),
            isrc: Some("USABC2600001".into()),
            copyright: Some("Copyright".into()),
            ..Default::default()
        };
        for field in [
            EditField::Composer,
            EditField::Lyricist,
            EditField::Conductor,
            EditField::Isrc,
            EditField::Copyright,
        ] {
            assert!(set_field(
                &mut plan.patch.tags.set,
                &EditableTags::default(),
                &donor,
                field
            ));
            plan.contributions
                .insert(field_key(field).into(), "donor.wav".into());
        }
        let publishers = ["A".to_owned(), "B".to_owned()];
        plan.patch
            .descriptive
            .set(Genre, &["Rock".into(), "Pop".into()]);
        plan.patch.descriptive.set(Publisher, &publishers);
        plan.patch.tags.clear.push(EditField::Date);
        for field in [Genre, Publisher] {
            plan.contributions
                .insert(field.key().into(), "donor.wav".into());
        }
        plan.respect_locks(&[
            TagField::Genre,
            TagField::Composer,
            TagField::Conductor,
            TagField::Isrc,
        ]);
        assert!(plan.patch.descriptive.values(Genre).is_empty());
        assert_eq!(plan.patch.descriptive.values(Publisher), publishers);
        assert_eq!(
            plan.patch.tags.set,
            EditableTags {
                lyricist: donor.lyricist,
                copyright: donor.copyright,
                ..Default::default()
            }
        );
        assert_eq!(plan.patch.tags.clear, [EditField::Date]);
        plan.respect_locks(&[
            TagField::Publisher,
            TagField::Lyricist,
            TagField::Copyright,
            TagField::Date,
        ]);
        assert!(
            plan.omitted.contains(&TagField::Genre) && plan.omitted.contains(&TagField::Publisher)
        );
        assert!(plan.patch.is_empty());
        assert!(plan.contributions.is_empty());
        assert!(plan.protects("donor.wav"));
        Ok(())
    }

    #[test]
    fn resumed_assembly_rebuilds_a_staged_patch_without_locked_fields() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let path = "song.wav";
        std::fs::write(root.join(path), b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x04\0\0\0\0\0\0\0")?;
        let source = identity(&root, path)?;
        let mut plan = Plan::new(source.clone(), ArchiveOutput::Move);
        plan.contributions = BTreeMap::from([
            ("title".into(), "donor.wav".into()),
            ("album".into(), "online/musicbrainz".into()),
            ("cover".into(), "cover.wav".into()),
            ("embedded_lyrics/und/Lyrics".into(), "lyrics.wav".into()),
        ]);
        plan.patch.cover = Some(Artwork::default());
        plan.patch.lyrics.push(serde_json::from_value(serde_json::json!({
            "selected": {"text":"words", "language":b"XXX", "description":"", "synchronized":null},
            "replaced":[], "language":null, "kind":"Lyrics"
        }))?);
        plan.patch.tags.set.title = Some("From donor".into());
        plan.patch.tags.set.album = Some("From catalog".into());
        plan.respect_locks(&[TagField::Artwork, TagField::Lyrics]);
        assert!(plan.patch.cover.is_none() && plan.patch.lyrics.is_empty());
        let mut work = plan.begin_move(&root, path, &source, BTreeMap::new(), &|_| false)?;
        let mut ready = None;
        let interrupted = work.apply(&root, &plan, false, &mut |state| {
            if state
                .tags
                .as_ref()
                .is_some_and(|intent| intent.output_identity().is_some())
            {
                ready = Some(serde_json::to_string(state)?);
                anyhow::bail!("interrupt after staging");
            }
            Ok(())
        });
        assert!(interrupted.is_err());
        let mut resumed: Work = serde_json::from_str(&ready.context("missing ready checkpoint")?)?;
        let stage = resumed.tags.as_ref().unwrap().recovery_stage()?;
        plan.respect_locks(&[TagField::Title]);
        assert!(
            plan.protects("donor.wav") && plan.protects("lyrics.wav") && plan.protects("cover.wav")
        );
        assert_eq!(plan.contributions.keys().collect::<Vec<_>>(), ["album"]);
        resumed.apply(&root, &plan, false, &mut |_| Ok(()))?;
        assert!(!root.join(stage).exists());
        let file = tagging::inspect_edit(&root, path)?;
        assert_eq!(file.tags.title, None);
        assert_eq!(file.tags.album.as_deref(), Some("From catalog"));
        Ok(())
    }
}
