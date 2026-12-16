use std::{collections::BTreeSet, path::Path};

use anyhow::{Context, Result};
use rustix::fs::{AtFlags, Dir, FileType, statat};
use tokio::task::spawn_blocking;

use super::{Application, Input, Job, directory, scope::Known};
use crate::{
    application::{album_planning::normalized, queue::Deferred},
    domain::{
        music_unit::{is_lyric, language_base, lyric_suffix, stem, stem_key},
        organization::{ArchiveMode, ArchiveOutput, MusicBranch},
    },
    infrastructure::{
        audio::is_music,
        discovery::{AudioStamp, ReadChanged, ScanPath, ScanRoot},
        filesystem::{lyrics, merge_audio, open_parent},
    },
};

/// Database moves may disambiguate only past occupancies this job can prove.
pub(super) async fn permits(
    app: &Application,
    job: &Job,
    known: &Known,
    original: &str,
    input: &Input,
    target: &str,
) -> Result<bool> {
    let Some(options) = &job.archive_music else {
        return Ok(true);
    };
    let rule = match input.branch {
        Some(MusicBranch::Album) => options
            .albums
            .as_ref()
            .map(|rule| (rule.output, rule.destination.as_deref())),
        Some(MusicBranch::Track) => options
            .tracks
            .as_ref()
            .map(|rule| (rule.output, rule.destination.as_deref())),
        None => None,
    };
    let Some((ArchiveOutput::Move, destination)) = rule else {
        return Ok(true);
    };
    let member = &input.member;
    if options.mode != ArchiveMode::Database || member.path == target {
        return Ok(true);
    }
    let root = app.root.clone();
    let anchor = destination
        .unwrap_or_else(|| directory(&member.path))
        .to_owned();
    let source = member.path.clone();
    let expected = member.identity.clone();
    let media = member.media.clone();
    let target = target.to_owned();
    let blockers = spawn_blocking(move || {
        let plan = merge_audio::prepare(&root, &source, &media, &anchor, &target, &expected)?;
        let merge_audio::Plan::Ready(intent) = plan else {
            // The physical planner owns in-place candidates and its own errors.
            return Ok(Some(Vec::new()));
        };
        if !intent.renamed() {
            return Ok(Some(Vec::new()));
        }
        blockers(&root, &source, &target, &intent.target_path())
    })
    .await?;
    let blockers = match blockers {
        Err(error) if error.is::<ReadChanged>() => return Err(Deferred::busy_path(original)),
        other => other?,
    };
    let Some(blockers) = blockers else {
        return Ok(false);
    };
    let mut moves = None;
    for (path, stamp) in blockers {
        if !app.source_archive_candidate_allowed(job, &path).await? {
            return Ok(false);
        }
        let identity = stamp.physical_identity();
        if known.targets.get(&path) == Some(&identity) && !identity.ends_with(":-") {
            continue;
        }
        if let Some((saved, version)) = app.store.frozen_file(&job.id, &path).await?
            && saved == identity
            && (!identity.ends_with(":-")
                || version.as_deref()
                    == Some(serde_json::to_string(stamp.file_identity())?.as_str()))
        {
            continue;
        }
        if moves.is_none() {
            moves = Some(app.store.job_file_moves(&job.id).await?);
        }
        let mut acknowledged = false;
        for (original, _, target, expected) in moves.as_ref().expect("loaded moves") {
            if target != &path || !stamp.file_identity().same_file(expected) {
                continue;
            }
            if let Some((saved, _)) = app.store.frozen_file(&job.id, original).await?
                && saved == identity
                && (!identity.ends_with(":-") || stamp.file_identity() == expected)
            {
                acknowledged = true;
                break;
            }
            // A selected ID can be bound without a frozen path row. Require
            // the move receipt to agree with that ID at the target.
            if let Some(input) = app.store.job_inventory_input(&job.id, original).await?
                && let Some(current) = app
                    .store
                    .inventory_input(app.inventory_root_key()?, &input.file.id)
                    .await?
                && current.path == path
                && current.file.identity == identity
                && (!identity.ends_with(":-") || stamp.file_identity() == expected)
            {
                acknowledged = true;
                break;
            }
        }
        if !acknowledged {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Return the physical audio owners of the rejected names. A bare sidecar or
/// a non-regular audio entry blocks the stem without proving a known owner.
fn blockers(
    root: &Path,
    source: &str,
    proposed: &str,
    chosen: &str,
) -> Result<Option<Vec<(String, AudioStamp)>>> {
    let (target_dir, _) = open_parent(root, chosen)?;
    let (source_dir, source_name) = open_parent(root, source)?;
    let same_dir = target_dir.ancestors.last() == source_dir.ancestors.last();
    let folder = Path::new(directory(chosen));
    let base = proposed
        .rsplit('/')
        .next()
        .context("missing proposed name")?;
    let names = Dir::read_from(&target_dir)?
        .filter_map(|entry| match entry {
            Ok(entry) => entry
                .file_name()
                .to_str()
                .ok()
                .map(|name| Ok(name.to_owned())),
            Err(error) => Some(Err(error)),
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let source_lyrics = lyrics::lyric_names(&source_dir, source_name)?;
    let mut audio = BTreeSet::new();
    let base = folder
        .join(base)
        .to_str()
        .context("non-UTF-8 destination")?
        .to_owned();
    for candidate in std::iter::once(base.clone()).chain(merge_audio::earlier_names(&base, chosen))
    {
        let name = candidate
            .rsplit('/')
            .next()
            .context("missing candidate name")?;
        let key = normalized(stem(name));
        let mut blocked = false;
        for entry in &names {
            if is_music(Path::new(entry)) && normalized(stem(entry)) == key {
                blocked = true;
                if !same_dir || entry != source_name {
                    audio.insert(entry.clone());
                }
            }
        }
        let mut conflicting_lyrics = lyrics::lyric_names(&target_dir, name)?;
        for lyric in &source_lyrics {
            let suffix = lyric_suffix(source_name, lyric).context("missing lyric suffix")?;
            let suffix = if suffix.eq_ignore_ascii_case(".lrc") {
                ".lrc"
            } else {
                suffix
            };
            let projected = format!("{}{suffix}", stem(name));
            let projected_key = normalized(&projected);
            conflicting_lyrics.extend(
                names
                    .iter()
                    .filter(|entry| normalized(entry) == projected_key)
                    .cloned(),
            );
            if language_base(stem(&projected)).is_some()
                && stem_key(stem(name)) != stem_key(stem(&projected))
            {
                let projected_stem = stem_key(stem(&projected));
                for entry in &names {
                    if is_music(Path::new(entry))
                        && stem_key(stem(entry)) == projected_stem
                        && statat(&target_dir, entry, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
                            FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                        })
                    {
                        blocked = true;
                        if !same_dir || entry != source_name {
                            audio.insert(entry.clone());
                        }
                    }
                }
            }
        }
        conflicting_lyrics.sort_unstable();
        conflicting_lyrics.dedup();
        for lyric in conflicting_lyrics {
            blocked = true;
            if same_dir && source_lyrics.contains(&lyric) {
                continue;
            }
            if !is_lyric(&lyric) {
                return Ok(None);
            }
            let owners = lyrics::owners(&target_dir, &lyric)?;
            if owners.is_empty() {
                return Ok(None);
            }
            audio.extend(
                owners
                    .into_iter()
                    .filter(|owner| !same_dir || owner != source_name),
            );
        }
        if !blocked {
            // Native name folding can exceed the normalized namespace.
            // A collision without an identifiable owner is unverified.
            return Ok(None);
        }
    }
    let scan = ScanRoot::open(root)?;
    let mut found = Vec::new();
    for name in audio {
        let path = folder
            .join(name)
            .to_str()
            .context("non-UTF-8 occupant")?
            .to_owned();
        let ScanPath::Audio(stamp) = scan.probe(&path)? else {
            return Ok(None);
        };
        found.push((path, stamp));
    }
    Ok(Some(found))
}
