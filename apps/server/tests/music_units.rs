#[path = "music_units/fixture.rs"]
mod fixture;

use std::{fs, path::Path};

use anyhow::{Context, Result};
use fixture::{ALBUM, Library, LyricSource, RELEASE, fix_mtime, replace_same_size, track};
use musicdrawer::domain::{
    duplicates::{DuplicateEvidence, DuplicateGroup},
    inventory::{FileRecord, InventoryChange, JobFile},
    jobs::ItemStatus,
    quality::AudioQualityReason,
    refinement::RefinementFile,
    tagging::TagField,
};
use serde_json::json;

const LIVE: &str = "Inbox/简单爱 (Live).lrc";
const LIVE_TEXT: &str = "[ti:简单爱 (Live)]\n[00:00.10]现场版\n";
const EMPTY: &str = "[ti:简单爱]\n[00:00.10]                     \n";
const EXTERNAL: &str = "[ti:简单爱]\n[00:00.10]纯音乐，请欣赏\n";
const DECLARATION: &str = "纯音乐，请欣赏";
const DECLARED: &[([u8; 3], &str)] = &[(*b"eng", EMPTY), (*b"zho", DECLARATION)];
const SUBRIP: &str = "1\n00:00:00,100 --> 00:00:00,900\n日本語字幕\n";
const ASS: &str = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.10,0:00:00.90,Default,,0,0,0,,Sous-titres français\n";
const VTT: &str = "WEBVTT\n\n00:00:00.100 --> 00:00:00.900\n한국어 자막\n";

// Source suffix, published suffix, and exact bytes. Only bare LRC is normalized.
const SIDECARS: &[(&str, &str, &str)] = &[
    (".LrC", ".lrc", "[00:00.10]原文\n"),
    (".zh.lrc", ".zh.lrc", "[00:00.10]简体歌词\n"),
    (".en.LRC", ".en.LRC", "[00:00.10]English lyrics\n"),
    (".繁体.lrc", ".繁体.lrc", "[00:00.10]繁體歌詞\n"),
    (".ja.SRT", ".ja.SRT", SUBRIP),
    (".fr.ass", ".fr.ass", ASS),
    (".ko.VtT", ".ko.VtT", VTT),
];

fn lyrics_bytes(record: &FileRecord) -> Option<u64> {
    record
        .media
        .as_ref()
        .expect("readable WAV media")
        .lyrics_bytes
}

fn write_sidecars(stem: &Path, sidecars: &[(&str, &str, &str)]) -> Result<()> {
    for &(suffix, _, text) in sidecars {
        fs::write(
            stem.with_file_name(format!(
                "{}{suffix}",
                stem.file_name().unwrap().to_string_lossy()
            )),
            text,
        )?;
    }
    Ok(())
}

fn assert_sidecars(stem: &Path, sidecars: &[(&str, &str, &str)]) -> Result<u64> {
    let directory = stem.parent().context("sidecar parent")?;
    let names = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut total = 0;
    for &(_, suffix, text) in sidecars {
        let name = format!("{}{suffix}", stem.file_name().unwrap().to_string_lossy());
        assert!(
            names.iter().any(|entry| entry == name.as_str()),
            "{name} in {names:?}"
        );
        assert_eq!(fs::read(directory.join(name))?, text.as_bytes());
        total += text.len() as u64;
    }
    Ok(total)
}

fn assert_retired_stem(stem: &Path, sidecars: &[(&str, &str, &str)], published: bool) {
    let name = stem.file_name().unwrap().to_string_lossy();
    assert!(!stem.with_extension("wav").exists(), "{stem:?}");
    for &(source, target, _) in sidecars {
        let suffix = if published { target } else { source };
        let path = stem.with_file_name(format!("{name}{suffix}"));
        assert!(!path.exists(), "{path:?}");
    }
}

#[tokio::test]
async fn rename_and_archive_tracks_keep_language_suffixes_and_leave_live_lyrics() -> Result<()> {
    const INPUT: &str = "Inbox/简单爱.wav";
    const RENAMED: &str = "Inbox/简单爱 - Performer.wav";
    const ARCHIVED: &str = "Tracks/简单爱.wav";
    let library = Library::offline().await?;
    track(&library.path(INPUT), ALBUM, None, 17, &[])?;
    write_sidecars(&library.path("Inbox/简单爱"), SIDECARS)?;
    fs::write(library.path(LIVE), LIVE_TEXT)?;
    fs::create_dir(library.path("Tracks"))?;

    let before = fs::read(library.path(INPUT))?;
    let lyric_total = SIDECARS.iter().map(|(_, _, text)| text.len() as u64).sum();
    library.scan("Inbox").await?;
    let indexed = library.file(INPUT).await?;
    assert_eq!(lyrics_bytes(&indexed), Some(lyric_total));

    let rename = library.job(json!({
        "kind": "archive_music", "directory": "Inbox",
        "archive_music": {"tracks":{"filename_template":"{title} - {artist}", "include_album_tracks":true}}
    })).await?;
    assert_eq!((rename.updated, rename.skipped, rename.failed), (1, 0, 0));
    assert_eq!(library.file(RENAMED).await?.id, indexed.id);
    assert_eq!(fs::read(library.path(RENAMED))?, before);
    assert_retired_stem(&library.path("Inbox/简单爱"), SIDECARS, false);
    assert_sidecars(&library.path("Inbox/简单爱 - Performer"), SIDECARS)?;
    assert_eq!(fs::read(library.path(LIVE))?, LIVE_TEXT.as_bytes());

    let mut request = json!({
        "kind": "archive_music", "directory": "Inbox",
        "archive_music": {"tracks":{
            "destination":"Tracks", "directory_template":"", "filename_template":"{title}",
            "include_album_tracks":true, "output":"copy", "conflict":"skip"
        }}
    });
    let occupied = library.path("Tracks/简单爱.ko.VtT");
    let foreign = VTT.replace("한국어 자막", "기존 자막");
    fs::write(&occupied, &foreign)?;
    let blocked = library.job(request.clone()).await?;
    assert_eq!(
        (blocked.updated, blocked.skipped, blocked.failed),
        (0, 1, 0)
    );
    let [conflict]: [JobFile; 1] = library
        .get(&format!(
            "/api/jobs/{}/items?reason=destination_exists",
            blocked.id
        ))
        .await?;
    assert_eq!(conflict.result.path, RENAMED);
    assert!(!library.path(ARCHIVED).exists());
    assert_eq!(fs::read(&occupied)?, foreign.as_bytes());
    assert_eq!(fs::read(library.path(RENAMED))?, before);
    assert_sidecars(&library.path("Inbox/简单爱 - Performer"), SIDECARS)?;
    fs::remove_file(occupied)?;

    request["archive_music"]["tracks"]["output"] = json!("move");
    let archive = library.job(request).await?;
    assert_eq!(
        (archive.updated, archive.skipped, archive.failed),
        (1, 0, 0)
    );
    assert_retired_stem(&library.path("Inbox/简单爱 - Performer"), SIDECARS, true);
    assert_eq!(
        assert_sidecars(&library.path("Tracks/简单爱"), SIDECARS)?,
        lyric_total
    );
    assert_eq!(fs::read(library.path(ARCHIVED))?, before);
    assert_eq!(fs::read(library.path(LIVE))?, LIVE_TEXT.as_bytes());
    assert!(!library.path("Tracks/简单爱 (Live).lrc").exists());

    library.scan("").await?;
    let current = library.file(ARCHIVED).await?;
    assert_eq!(current.id, indexed.id);
    assert_eq!(lyrics_bytes(&current), Some(lyric_total));
    Ok(())
}

#[tokio::test]
async fn unified_album_archive_reserves_one_stem_for_audio_and_all_translations() -> Result<()> {
    const INPUT: &str = "Inbox/Incoming/简单爱.wav";
    const TARGET: &str = "Library/Studio/简单爱.wav";
    const MOVED: &str = "Library/Studio/简单爱 (3).wav";
    const TARGET_LYRIC: &str = "Library/Studio/简单爱.en.LRC";
    const RESERVED: &str = "Library/Studio/简单爱 (2).ja.SRT";
    const TARGET_TEXT: &str = "[00:00.10]Target lyrics\n";
    let library = Library::offline().await?;
    track(&library.path(INPUT), ALBUM, Some(RELEASE), 17, &[])?;
    track(&library.path(TARGET), ALBUM, Some(RELEASE), 23, &[])?;
    write_sidecars(&library.path("Inbox/Incoming/简单爱"), SIDECARS)?;
    fs::write(library.path(TARGET_LYRIC), TARGET_TEXT)?;
    fs::write(library.path(RESERVED), SUBRIP)?;
    let original = fs::read(library.path(INPUT))?;
    let existing = fs::read(library.path(TARGET))?;
    assert_ne!(original, existing);
    library.scan("").await?;
    let input = library.file(INPUT).await?;
    let target = library.file(TARGET).await?;

    let job = library
        .job(json!({
            "kind":"archive_music", "directory":"Inbox",
            "archive_music":{"albums":{
                "destination":"Library", "directory_template":"{album}", "lookup_release_date":false
            }}
        }))
        .await?;
    assert_eq!((job.updated, job.skipped, job.failed), (1, 0, 0));
    let [row]: [JobFile; 1] = library
        .get(&format!(
            "/api/jobs/{}/items?reason=album_collision_kept",
            job.id
        ))
        .await?;
    assert_eq!(row.result.path, INPUT);
    assert_eq!(row.result.actual_path, MOVED);
    assert_eq!(row.file_id.as_deref(), Some(input.id.as_str()));
    assert_eq!(fs::read(library.path(MOVED))?, original);
    assert_eq!(fs::read(library.path(TARGET))?, existing);
    assert_eq!(
        fs::read(library.path(TARGET_LYRIC))?,
        TARGET_TEXT.as_bytes()
    );
    assert_eq!(fs::read(library.path(RESERVED))?, SUBRIP.as_bytes());
    assert!(!library.path("Library/Studio/简单爱 (2).wav").exists());
    assert_retired_stem(&library.path("Inbox/Incoming/简单爱"), SIDECARS, false);
    let total = assert_sidecars(&library.path("Library/Studio/简单爱 (3)"), SIDECARS)?;

    library.scan("Library").await?;
    let moved = library.file(MOVED).await?;
    assert_eq!(moved.id, input.id);
    assert_eq!(lyrics_bytes(&moved), Some(total));
    let still_there = library.file(TARGET).await?;
    assert_eq!(still_there.id, target.id);
    assert_eq!(lyrics_bytes(&still_there), Some(TARGET_TEXT.len() as u64));
    Ok(())
}

const BLANK_TRACK: &str = "A/简单爱.wav";
const BLANK_SIDECAR: &str = "A/简单爱.zh.lrc";
const DECLARED_TRACK: &str = "B/简单爱.wav";
const BROKEN_TRACK: &str = "C/简单爱.wav";
const BROKEN_SIDECAR: &str = "C/简单爱.ja.srt";
const BROKEN: &[u8] = b"1\n00:00:00,100 --> 00:00:00,900\n\xff\0\xfe\xff\0\n";

fn write_lyric_states(library: &Library) -> Result<()> {
    track(&library.path(BLANK_TRACK), ALBUM, None, 17, &[])?;
    // Identical PCM from another release. This still belongs in strict duplicate results.
    track(
        &library.path(DECLARED_TRACK),
        "Other pressing",
        None,
        17,
        DECLARED,
    )?;
    track(&library.path(BROKEN_TRACK), ALBUM, None, 23, &[])?;
    fs::write(library.path(BLANK_SIDECAR), EMPTY)?;
    fs::write(library.path(BROKEN_SIDECAR), BROKEN)?;
    for path in [BLANK_TRACK, DECLARED_TRACK] {
        fix_mtime(&library.path(path))?;
    }
    Ok(())
}

#[tokio::test]
async fn scan_and_strict_duplicates_agree_on_usable_lyrics_after_an_in_place_edit() -> Result<()> {
    let library = Library::offline().await?;
    write_lyric_states(&library)?;
    library.scan("").await?;
    let blank = library.file(BLANK_TRACK).await?;
    let declared = library.file(DECLARED_TRACK).await?;
    assert_eq!(lyrics_bytes(&blank), None);
    assert_eq!(lyrics_bytes(&declared), Some(DECLARATION.len() as u64));
    assert_eq!(lyrics_bytes(&library.file(BROKEN_TRACK).await?), None);

    let group = duplicate_group(&library).await?;
    assert_eq!(group.recommended, DECLARED_TRACK);
    assert_eq!(
        group.recommendation_reason,
        Some(AudioQualityReason::ValidLyrics)
    );
    assert_eq!(group.pairs.len(), 1);
    assert_eq!(group.pairs[0].evidence, DuplicateEvidence::IdenticalPcm);
    assert_duplicate_lyrics(&group, &blank);
    assert_duplicate_lyrics(&group, &declared);

    replace_same_size(&library.path(BLANK_SIDECAR), EMPTY, EXTERNAL)?;
    let rescan = library.scan("").await?;
    let [changed]: [JobFile; 1] = library
        .get(&format!(
            "/api/jobs/{}/items?observation=updated",
            rescan.id
        ))
        .await?;
    assert_eq!(changed.result.observation, Some(InventoryChange::Updated));
    let updated = changed
        .current
        .context("edited sidecar must leave its WAV indexed")?;
    assert_eq!(updated.id, blank.id);
    assert_eq!(lyrics_bytes(&updated), Some(EXTERNAL.len() as u64));

    let group = duplicate_group(&library).await?;
    assert_duplicate_lyrics(&group, &updated);
    assert_duplicate_lyrics(&group, &declared);
    assert_eq!(group.recommended, BLANK_TRACK);
    assert_eq!(
        group.recommendation_reason,
        Some(AudioQualityReason::StableOrder)
    );
    assert_eq!(fs::read(library.path(BROKEN_SIDECAR))?, BROKEN);
    Ok(())
}

async fn duplicate_group(library: &Library) -> Result<DuplicateGroup> {
    let job = library
        .job(json!({
            "kind":"find_duplicates", "duplicates":{"include_weak":false}
        }))
        .await?;
    assert_eq!(job.failed, 0);
    let [group]: [DuplicateGroup; 1] = library
        .get(&format!(
            "/api/jobs/{}/duplicates?match_level=strict",
            job.id
        ))
        .await?;
    assert_eq!(group.files.len(), 2);
    Ok(group)
}

#[tokio::test]
async fn recommendations_reject_wrong_lyrics_and_preserve_scan_evidence_after_rescan() -> Result<()>
{
    let library = Library::offline().await?;
    for name in ["A.wav", "B.wav"] {
        track(&library.path(name), ALBUM, None, 17, &[])?;
        fix_mtime(&library.path(name))?;
    }
    fs::write(library.path("A.en.lrc"), "[ti:Other song]\n[59:10.00]wrong")?;
    fs::write(library.path("B.lrc"), EXTERNAL)?;
    library.scan("").await?;
    let job = library.job(json!({"kind":"find_duplicates"})).await?;
    let groups = format!("/api/jobs/{}/duplicates", job.id);
    let [first]: [DuplicateGroup; 1] = library.get(&groups).await?;
    assert_eq!(first.recommended, "B.wav");
    assert_eq!(
        first.recommendation_reason,
        Some(AudioQualityReason::ValidLyrics)
    );
    let snapshot = |group: &DuplicateGroup| {
        let mut values: Vec<_> = group
            .files
            .iter()
            .map(|file| (file.path.clone(), file.scan_lyrics_bytes))
            .collect();
        values.sort();
        values
    };
    assert_eq!(
        snapshot(&first),
        [
            ("A.wav".into(), Some(0)),
            ("B.wav".into(), Some(EXTERNAL.len() as u64))
        ]
    );
    fs::rename(library.path("B.lrc"), library.path("A.lrc"))?;
    library.scan("").await?;
    let [historical]: [DuplicateGroup; 1] = library.get(&groups).await?;
    assert_eq!(snapshot(&first), snapshot(&historical));
    assert_eq!(historical.recommended, "B.wav");
    assert_eq!(lyrics_bytes(&library.file("B.wav").await?), None);
    assert_eq!(duplicate_group(&library).await?.recommended, "A.wav");
    Ok(())
}

fn assert_duplicate_lyrics(group: &DuplicateGroup, record: &FileRecord) {
    let file = group
        .files
        .iter()
        .find(|file| file.path == record.path)
        .expect("indexed duplicate");
    assert_eq!(file.file_id.as_deref(), Some(record.id.as_str()));
    assert_eq!(file.media.lyrics_bytes, lyrics_bytes(record));
}

#[tokio::test]
async fn fill_only_tagging_writes_missing_lyrics_and_preserves_a_valid_embedded_track() -> Result<()>
{
    let (source, providers) = LyricSource::start().await?;
    let library = Library::start(providers).await?;
    write_lyric_states(&library)?;
    // Prime a cache hit with usable content, then replace that text with timestamps only.
    fs::write(library.path(BLANK_SIDECAR), EXTERNAL)?;
    library.scan("").await?;
    let blank = library.file(BLANK_TRACK).await?;
    let declared = library.file(DECLARED_TRACK).await?;
    let malformed = library.file(BROKEN_TRACK).await?;
    assert_eq!(lyrics_bytes(&blank), Some(EXTERNAL.len() as u64));
    replace_same_size(&library.path(BLANK_SIDECAR), EXTERNAL, EMPTY)?;
    let protected = fs::read(library.path(DECLARED_TRACK))?;
    let unreadable = fs::read(library.path(BROKEN_TRACK))?;

    let tag = library
        .job(json!({
            "kind":"tag",
            "selection":{"mode":"files","ids":[blank.id,declared.id,malformed.id]},
            "tagging":{"catalogs":["netease"],"fields":["lyrics"],"overwrite":false}
        }))
        .await?;
    let rows: Vec<JobFile> = library
        .get(&format!(
            "/api/jobs/{}/items?include_unchanged=true",
            tag.id
        ))
        .await?;
    assert_eq!(
        (tag.updated, tag.unchanged, tag.failed),
        (1, 2, 0),
        "{rows:#?}"
    );
    let row = rows
        .iter()
        .find(|row| row.result.path == BLANK_TRACK)
        .context("missing Tag result")?;
    assert_eq!(row.result.status, ItemStatus::Updated);
    assert_eq!(row.result.updated_fields, [TagField::Lyrics]);
    assert_eq!(row.file_id.as_deref(), Some(blank.id.as_str()));
    assert_eq!(source.requested_songs(), ["91"]);

    let native: RefinementFile = library
        .get(&format!("/api/refinement/files?file_id={}", blank.id))
        .await?;
    assert_eq!(native.tags.lyrics.as_deref(), Some("补全歌词"));
    assert_eq!(fs::read(library.path(BLANK_SIDECAR))?, EMPTY.as_bytes());
    assert_eq!(fs::read(library.path(DECLARED_TRACK))?, protected);
    assert_eq!(fs::read(library.path(BROKEN_TRACK))?, unreadable);
    assert_eq!(fs::read(library.path(BROKEN_SIDECAR))?, BROKEN);

    library.scan("").await?;
    let current = library.file(BLANK_TRACK).await?;
    assert_eq!(current.id, blank.id);
    assert!(lyrics_bytes(&current).is_some_and(|bytes| bytes > 0));
    Ok(())
}
