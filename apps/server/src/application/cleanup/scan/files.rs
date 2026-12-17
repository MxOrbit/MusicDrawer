use std::{
    fs::File,
    io::{self, Read},
};

use anyhow::{Context, Result, ensure};
use rustix::fs::FileType;

use crate::{
    application::cleanup::recovery::{
        LinkObservation, LinkTarget,
        LinkTarget::{Resolved, Unresolved},
        observe_link,
    },
    domain::{
        cleanup::{
            CleanupCategory::*,
            CleanupEntryKind, CleanupFinding,
            CleanupFindingKind::{self, *},
            CleanupPreviewKind::*,
            CleanupStatus::{NeedsConfirmation, ScanIssue},
        },
        lyrics::{LyricIssue, LyricState, analyze_bytes},
        music_unit::{is_lyric, stem},
    },
    infrastructure::{
        audio::{embedded_lyric_evidence, open_regular_file},
        discovery::ReadChanged,
        filesystem::{
            PinnedDirectory,
            activity::{MoveBusy, guard_for_removal},
            cue,
            release_archive::{
                artwork_directory, disc_directory, extension, image_extension,
                scan_resolution_directory,
            },
        },
    },
};

use super::{Node, Observation, Scanner, diagnostic, parent_path};

const TEXT_LIMIT: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum AlbumEvidence {
    #[default]
    None,
    Weak,
    Strong,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Layout {
    Ordinary,
    Disc,
    Artwork,
}

impl Layout {
    pub(super) fn child(self, name: &str) -> Self {
        if artwork_directory(name) || self == Self::Artwork && scan_resolution_directory(name) {
            Self::Artwork
        } else if disc_directory(name) {
            Self::Disc
        } else {
            Self::Ordinary
        }
    }

    pub(super) fn is_album_layout(self) -> bool {
        self != Self::Ordinary
    }
}

pub(super) fn possible_album_member(entry: &Observation, layout: Layout) -> bool {
    match entry.kind {
        CleanupEntryKind::Directory => layout.child(entry.name()).is_album_layout(),
        CleanupEntryKind::File => possible_album_file(entry.name(), layout),
        _ => false,
    }
}

pub(super) fn possible_album_file(name: &str, layout: Layout) -> bool {
    let extension = extension(name);
    matches!(extension.as_str(), "cue" | "log" | "txt")
        || is_named_attachment(name, &extension, layout)
}

pub(super) struct FileOutcome {
    pub(super) node: Node,
    pub(super) evidence: AlbumEvidence,
    pub(super) music: bool,
    pub(super) gap: Option<CleanupFinding>,
    pub(super) busy: bool,
    pub(super) error: Option<anyhow::Error>,
    pub(super) needs_slot: bool,
}

pub(super) struct LinkProbe(pub(super) Result<LinkObservation>);

impl LinkProbe {
    pub(super) fn may_own_lyrics(&self) -> bool {
        match &self.0 {
            Ok(link) => target_can_own_lyrics(link.target),
            Err(_) => true,
        }
    }
}

pub(super) fn target_can_own_lyrics(target: LinkTarget) -> bool {
    matches!(
        target,
        Resolved(FileType::RegularFile) | Unresolved(LinkUnverifiable)
    )
}

impl FileOutcome {
    fn new(observed: &Observation) -> Self {
        Self::from_node(Node::new(observed), observed.is_audio_file())
    }

    fn from_node(mut node: Node, music: bool) -> Self {
        node.recognized = false;
        Self {
            node,
            evidence: AlbumEvidence::None,
            music,
            gap: None,
            busy: false,
            error: None,
            needs_slot: false,
        }
    }

    pub(super) fn queued(observed: &Observation) -> Self {
        let mut outcome = Self::new(observed);
        outcome.needs_slot = true;
        outcome
    }

    pub(super) fn missing(path: &str, kind: CleanupEntryKind) -> Self {
        let mut outcome = Self::from_node(Node::unobserved(path, kind), false);
        outcome.problem(
            IncompleteCoverage,
            Some("Saved cleanup path is missing or has changed type".into()),
            true,
        );
        outcome
    }

    pub(super) fn failed(observed: &Observation, detail: String) -> Self {
        let mut outcome = Self::new(observed);
        outcome.node.invalidate();
        outcome.problem(ReadError, Some(detail), true);
        outcome
    }

    pub(super) fn unverified(observed: &Observation, error: anyhow::Error) -> Self {
        let mut outcome = Self::failed(
            observed,
            crate::application::diagnostics::error_message(&error),
        );
        outcome.error = Some(error);
        outcome
    }

    fn problem(&mut self, kind: CleanupFindingKind, detail: Option<String>, gap: bool) {
        let finding = CleanupFinding {
            kind,
            path: self.node.member.entry.path.clone(),
            detail,
        };
        if gap {
            self.gap = Some(finding.clone());
        }
        self.node.status = ScanIssue;
        self.node.findings.push(finding);
    }
}

impl<Emit, Cancel> Scanner<Emit, Cancel>
where
    Emit: FnMut(crate::domain::cleanup::CleanupRecord) -> Result<()>,
    Cancel: Fn() -> Result<()>,
{
    pub(super) fn file(
        &mut self,
        directory: &PinnedDirectory,
        entry: &Observation,
        layout: Layout,
        orphan_lyric: bool,
        inspect_album: bool,
        artifact: bool,
    ) -> Result<FileOutcome> {
        if entry.kind == CleanupEntryKind::Symlink
            && (self.enabled(InvalidSymlink)
                || inspect_album
                || entry.is_audio_name()
                || artifact && self.enabled(TemporaryArtifact))
        {
            let probe = self.probe_link(directory, entry)?;
            return Ok(self.file_from_link_probe(entry, artifact, probe));
        }
        let mut outcome = FileOutcome::new(entry);
        if entry.kind != CleanupEntryKind::File {
            return Ok(outcome);
        }
        if artifact && self.enabled(TemporaryArtifact) {
            outcome.node.categories.push(TemporaryArtifact);
        }

        let name = entry.name();
        let extension = extension(name);
        let lyric = is_lyric(name);
        let system = is_system_clutter(name);
        let album_attachment = inspect_album && is_named_attachment(name, &extension, layout);
        let embedded = outcome.music && self.enabled(EmptyEmbeddedLyrics);
        let check_lyric =
            lyric && (self.enabled(EmptySidecarLyrics) || orphan_lyric || inspect_album);
        let check_document = inspect_album && matches!(extension.as_str(), "cue" | "log" | "txt");

        if lyric {
            outcome.node.member.entry.preview = Some(Lyrics);
        } else if image_extension(&extension) {
            outcome.node.member.entry.preview = Some(Cover);
        }
        if orphan_lyric {
            outcome.node.categories.push(OrphanLyrics);
        }
        if system && self.enabled(SystemClutter) {
            outcome.node.categories.push(SystemClutter);
        }
        outcome.node.recognized = artifact
            || system
            || lyric
            || album_attachment
            || inspect_album && is_checksum(&extension);
        if album_attachment {
            outcome.evidence = AlbumEvidence::Weak;
        }

        if !embedded
            && !check_lyric
            && !check_document
            && outcome.node.categories.is_empty()
            && !(inspect_album && outcome.node.recognized)
        {
            return Ok(outcome);
        }
        // Ordinary actionable and recognized files also get a cooperative read
        // lock, so a grouped result never treats a busy member as eligible.
        let _slot = if self.context_remaining.is_none()
            && !self.claimed_read
            && let Some(slots) = &self.input.active_files
        {
            match slots.clone().try_acquire_owned() {
                Ok(slot) => Some(slot),
                Err(tokio::sync::TryAcquireError::NoPermits) => {
                    outcome.needs_slot = true;
                    return Ok(outcome);
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let read = self.read_file(directory, entry, |file| {
            if embedded {
                let (empty_tags, unknown) =
                    embedded_lyric_evidence(file, &entry.path).map_err(embedded_read_error)?;
                return Ok(Content::Embedded {
                    empty_tags,
                    unknown,
                });
            }
            if check_lyric || check_document {
                let mut bytes = Vec::new();
                file.take(TEXT_LIMIT + 1).read_to_end(&mut bytes)?;
                if check_lyric {
                    if bytes.len() as u64 > TEXT_LIMIT {
                        return Ok(Content::Lyric(
                            LyricState::Unknown,
                            Some(LyricIssue::Truncated),
                        ));
                    }
                    let analysis = analyze_bytes(&bytes, &extension);
                    return Ok(Content::Lyric(analysis.state, analysis.issue));
                }
                if bytes.len() as u64 <= TEXT_LIMIT {
                    match extension.as_str() {
                        "cue" => {
                            let sheet = cue::inspect_audio(&bytes, parent_path(&entry.path));
                            return Ok(sheet.map_or(Content::None, Content::Cue));
                        }
                        "log" | "txt" => return Ok(Content::RipLog(is_rip_log(&bytes))),
                        _ => {}
                    }
                }
            }
            Ok(Content::None)
        })?;

        match read {
            Ok(Content::Embedded {
                empty_tags,
                unknown,
            }) => {
                if empty_tags > 0 {
                    outcome.node.categories.push(EmptyEmbeddedLyrics);
                    outcome.node.member.entry.preview = Some(EmbeddedLyrics);
                }
                if unknown {
                    if empty_tags == 0 {
                        outcome.node.status = ScanIssue;
                    }
                    // The shared writer has verified the removable frames.
                    // Opaque sibling frames still warrant a visible finding.
                    outcome.node.findings.push(CleanupFinding {
                        kind: LyricUnreadable,
                        path: entry.path.clone(),
                        detail: Some(
                            "Some embedded lyric tags could not be verified for safe cleanup"
                                .into(),
                        ),
                    });
                }
            }
            Ok(Content::Lyric(LyricState::Empty, _)) if self.enabled(EmptySidecarLyrics) => {
                outcome.node.categories.push(EmptySidecarLyrics);
            }
            Ok(Content::Lyric(LyricState::Unknown, issue)) => {
                outcome.node.recognized = false;
                outcome.problem(LyricUnreadable, Some(lyric_issue(issue).into()), false);
            }
            Ok(Content::Cue(sheet)) => {
                outcome.evidence = AlbumEvidence::Strong;
                outcome.node.recognized = true;
                outcome.node.references = sheet.references;
                if let Some(issue) = sheet.issue {
                    outcome.node.status = NeedsConfirmation;
                    outcome.node.findings.push(diagnostic(
                        UnknownAlbumContents,
                        &entry.path,
                        issue,
                    ));
                }
            }
            Ok(Content::RipLog(true)) => {
                outcome.evidence = AlbumEvidence::Strong;
                outcome.node.recognized = true;
            }
            Ok(_) => {}
            Err(error) => {
                if let Err(error) = entry.verify_named(directory) {
                    return Ok(FileOutcome::unverified(entry, error));
                }
                outcome.busy = error.is::<MoveBusy>();
                if outcome.busy {
                    outcome.problem(Busy, None, true);
                } else {
                    outcome.problem(
                        ReadError,
                        Some(crate::application::diagnostics::error_message(&error)),
                        true,
                    );
                }
                outcome.error = Some(error);
            }
        }
        Ok(outcome)
    }

    pub(super) fn probe_link(
        &self,
        directory: &PinnedDirectory,
        entry: &Observation,
    ) -> Result<LinkProbe> {
        (self.check_cancelled)()?;
        let result = (|| {
            let managed = self.input.recovery.managed(&self.input.root, &entry.path);
            let observed = observe_link(&self.input.root, &entry.path, managed)?;
            ensure!(
                observed.matches(directory, &entry.stamp),
                super::changed(&entry.path)
            );
            Ok(observed)
        })();
        (self.check_cancelled)()?;
        Ok(LinkProbe(result))
    }

    pub(super) fn file_from_link_probe(
        &self,
        entry: &Observation,
        artifact: bool,
        probe: LinkProbe,
    ) -> FileOutcome {
        let mut outcome = FileOutcome::new(entry);
        if artifact && self.enabled(TemporaryArtifact) {
            outcome.node.categories.push(TemporaryArtifact);
        }
        match probe.0 {
            Ok(LinkObservation { link, target, .. }) => {
                outcome.node.link_can_own_lyrics = target_can_own_lyrics(target);
                if let Some(encoded) = &mut outcome.node.member.stamp
                    && let Some(mut proof) = super::ScanProof::decode(encoded)
                {
                    proof.link_finding = target.finding();
                    *encoded = proof.encode();
                }
                outcome.music =
                    entry.is_audio_name() && matches!(target, Resolved(FileType::RegularFile));
                outcome.node.member.entry.preview = Some(Symlink);
                if let Some(reason) = target.finding() {
                    let classify = self.enabled(InvalidSymlink);
                    let detail = link.detail.clone();
                    if classify {
                        outcome.node.categories.push(InvalidSymlink);
                    }
                    let finding = CleanupFinding {
                        kind: reason,
                        path: entry.path.clone(),
                        detail,
                    };
                    match reason {
                        LinkUnverifiable => {
                            outcome.node.status = ScanIssue;
                            outcome.gap = Some(finding.clone());
                        }
                        TargetParentMissing => outcome.node.status = NeedsConfirmation,
                        _ => {}
                    }
                    if classify || reason == LinkUnverifiable {
                        outcome.node.findings.push(finding);
                    }
                }
                outcome.node.member.entry.link = Some(link);
            }
            Err(error) => {
                outcome.problem(
                    ReadError,
                    Some(crate::application::diagnostics::error_message(&error)),
                    true,
                );
                outcome.node.invalidate();
            }
        }
        outcome
    }

    fn read_file<T>(
        &mut self,
        directory: &PinnedDirectory,
        entry: &Observation,
        read: impl Fn(&File) -> Result<T>,
    ) -> Result<Result<T>> {
        (self.check_cancelled)()?;
        let result = (|| {
            let file = open_regular_file(directory, entry.name())?;
            entry.verify_open(&file)?;
            let read_guard = guard_for_removal(file)?;
            let file = read_guard.file();
            let result = read(file).with_context(|| format!("Read cleanup file {:?}", entry.path));
            entry.verify_open(file)?;
            entry.verify_named(directory)?;
            result
        })();
        (self.check_cancelled)()?;
        Ok(result)
    }
}

enum Content {
    Embedded { empty_tags: usize, unknown: bool },
    Lyric(LyricState, Option<LyricIssue>),
    Cue(cue::AudioSheet),
    RipLog(bool),
    None,
}

fn embedded_read_error(error: anyhow::Error) -> anyhow::Error {
    for cause in error.chain() {
        if cause.is::<io::Error>() || cause.is::<rustix::io::Errno>() || cause.is::<ReadChanged>() {
            return error;
        }
        if let Some(error) = cause.downcast_ref::<lofty::error::LoftyError>()
            && let lofty::error::ErrorKind::Io(io) = error.kind()
        {
            // Lofty exposes this error through kind(), outside the cause chain.
            let kind = io.kind();
            return anyhow::Error::new(io::Error::from(kind)).context(error.to_string());
        }
    }
    // Unrecognized container and parser errors are stable for this input version.
    error.context(io::Error::from(io::ErrorKind::InvalidData))
}

fn is_named_attachment(name: &str, extension: &str, layout: Layout) -> bool {
    let name = stem(name).to_ascii_lowercase();
    let named = matches!(
        name.as_str(),
        "albumart" | "back" | "booklet" | "cover" | "folder" | "front" | "inlay" | "tray"
    );
    (image_extension(extension) || extension == "pdf") && (named || layout == Layout::Artwork)
}

fn is_checksum(extension: &str) -> bool {
    matches!(extension, "sfv" | "md5" | "sha1" | "sha256" | "accurip")
}

fn is_rip_log(bytes: &[u8]) -> bool {
    let decoded;
    let bytes = if bytes.starts_with(b"\xff\xfe") || bytes.starts_with(b"\xfe\xff") {
        let (text, _, malformed) = encoding_rs::Encoding::for_bom(bytes)
            .unwrap()
            .0
            .decode(bytes);
        if malformed {
            return false;
        }
        decoded = text;
        decoded.as_bytes()
    } else {
        bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
    };
    bytes
        .split(|byte| matches!(byte, b'\r' | b'\n'))
        .take(60)
        .any(|line| {
            let line = line.trim_ascii_start();
            [
                b"EAC extraction logfile from ".as_slice(),
                b"XLD extraction logfile from ",
                b"Log created by: CUERipper ",
                b"Log created by: dBpoweramp ",
                b"dBpoweramp Release ",
                b"Exact Audio Copy V",
                b"X Lossless Decoder version ",
                b"Whipper ",
            ]
            .into_iter()
            .any(|signature| line.starts_with(signature))
        })
}

fn is_system_clutter(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".ds_store" | "thumbs.db" | "desktop.ini"
    )
}

fn lyric_issue(issue: Option<LyricIssue>) -> &'static str {
    match issue {
        Some(LyricIssue::AmbiguousEncoding) => "Ambiguous lyric encoding",
        Some(LyricIssue::Undecodable) => "Invalid or unsupported lyric encoding",
        Some(LyricIssue::CorruptText) => "Damaged lyric text",
        Some(LyricIssue::Truncated) => "Lyric text could not be read in full",
        Some(LyricIssue::UnsupportedFormat) => "Unsupported lyric format",
        Some(LyricIssue::MalformedFormat) | None => "Invalid lyric or subtitle syntax",
    }
}
