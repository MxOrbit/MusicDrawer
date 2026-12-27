use super::*;
use crate::infrastructure::discovery;
use lofty::{
    config::WriteOptions,
    picture::{MimeType, Picture, PictureType},
    tag::{Accessor, ItemKey, Tag, TagExt, TagType},
};
use std::{fs, os::unix::fs::symlink, time::UNIX_EPOCH};

fn write_wave(
    path: &Path,
    rate: u32,
    channels: u16,
    depth: u16,
    format: u16,
    samples: &[u8],
) -> Result<()> {
    let block = channels * (depth / 8);
    let size = u32::try_from(samples.len())?;
    let mut data = b"RIFF".to_vec();
    data.extend((36 + size).to_le_bytes());
    data.extend(b"WAVEfmt ");
    data.extend(16_u32.to_le_bytes());
    data.extend(format.to_le_bytes());
    data.extend(channels.to_le_bytes());
    data.extend(rate.to_le_bytes());
    data.extend((u32::from(block) * rate).to_le_bytes());
    data.extend(block.to_le_bytes());
    data.extend(depth.to_le_bytes());
    data.extend(b"data");
    data.extend(size.to_le_bytes());
    data.extend(samples);
    fs::write(path, data)?;
    Ok(())
}

#[test]
fn complete_digest_survives_invalid_audio_and_uses_precise_mtime() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let bytes = b"unrecognized music";
    fs::write(root.join("unknown.opus"), bytes)?;
    let file = File::open(root.join("unknown.opus"))?;
    let modified = UNIX_EPOCH + Duration::new(10, 123_456_789);
    file.set_modified(modified)?;
    fs::write(root.join("unknown.LRC"), b"lyrics")?;
    // No duration is available, so the weak evidence fails before starting
    // fpcalc while the exact file digest remains usable.
    let result = inspect(&root, "unknown.opus", true)?;
    assert_eq!(result.bytes, blake3::hash(bytes).to_hex().as_str());
    assert!(result.pcm.is_none() && result.fingerprint.is_none());
    assert!(result.diagnostics.iter().any(|(stage, error)| {
        *stage == FileErrorStage::Fingerprint
            && format!("{error:#}").contains("track duration unavailable")
    }));
    assert_eq!(result.file.size, bytes.len() as u64);
    assert_eq!(result.file.media.lyrics_bytes, Some(6));
    let stat = file.metadata()?;
    assert_eq!(
        result.modified_nanos,
        i128::from(stat.mtime()) * 1_000_000_000 + i128::from(stat.mtime_nsec())
    );
    assert_eq!(result.file.modified_ms, 10_123);

    symlink("unknown.opus", root.join("link.opus"))?;
    fs::create_dir(root.join("actual"))?;
    fs::copy(root.join("unknown.opus"), root.join("actual/unknown.opus"))?;
    symlink("actual", root.join("outside"))?;
    assert!(inspect(&root, "link.opus", false).is_err());
    assert!(inspect(&root, "outside/unknown.opus", false).is_err());
    Ok(())
}

#[test]
fn analysis_cache_requires_current_bytes_and_the_fingerprint_tool_version() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = "song.wav";
    let mut samples = vec![0; 16_000];
    write_wave(&root.join(path), 8_000, 1, 16, 1, &samples)?;
    let original = inspect_with_analysis(
        &root,
        path,
        false,
        None,
        Some(AnalysisHint {
            cached: None,
            weak_tool: None,
        }),
    )?;
    let mut cached = original.cached_analysis.context("fresh analysis")?;
    let fingerprint = vec![10, 20, 30];
    cached.weak = Some(("fpcalc fixture".into(), fingerprint.clone()));
    let reused = inspect_with_analysis(
        &root,
        path,
        true,
        None,
        Some(AnalysisHint {
            cached: Some(&cached),
            weak_tool: Some("fpcalc fixture"),
        }),
    )?;
    assert_eq!(reused.file, original.file);
    assert_eq!(reused.pcm, original.pcm);
    assert_eq!(reused.fingerprint, Some(fingerprint));
    assert!(reused.cached_analysis.is_none());

    samples[14] = 1;
    write_wave(&root.join(path), 8_000, 1, 16, 1, &samples)?;
    let changed = inspect_with_analysis(
        &root,
        path,
        false,
        None,
        Some(AnalysisHint {
            cached: Some(&cached),
            weak_tool: None,
        }),
    )?;
    assert_ne!(changed.bytes, original.bytes);
    assert_ne!(changed.pcm, original.pcm);
    assert!(changed.fingerprint.is_none());
    assert!(changed.cached_analysis.is_some());
    Ok(())
}

#[test]
fn canonical_integer_pcm_hash_keeps_low_bits_and_ignores_tags() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let samples = (0..32_000)
        .map(|i| (i % 1009) as i16 - 300)
        .collect::<Vec<_>>();
    let pcm16 = samples
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect::<Vec<_>>();
    let pcm24 = samples
        .iter()
        .flat_map(|v| {
            let [lo, hi] = v.to_le_bytes();
            [0, lo, hi]
        })
        .collect::<Vec<_>>();
    write_wave(&root.join("same.wav"), 16_000, 2, 16, 1, &pcm16)?;
    fs::copy(root.join("same.wav"), root.join("tagged.wav"))?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title("Retagged".into());
    tag.insert_text(ItemKey::UnsyncLyrics, "Words".into());
    tag.save_to_path(root.join("tagged.wav"), WriteOptions::default())?;
    fs::write(root.join("tagged.lrc"), b"lyrics")?;
    write_wave(&root.join("wider.wav"), 16_000, 2, 24, 1, &pcm24)?;
    let mut finer = pcm24;
    let last_sample = finer.len() - 3;
    finer[last_sample] = 1;
    write_wave(&root.join("low-bit.wav"), 16_000, 2, 24, 1, &finer)?;
    write_wave(&root.join("faster.wav"), 32_000, 2, 16, 1, &pcm16)?;
    write_wave(&root.join("mono.wav"), 16_000, 1, 16, 1, &pcm16)?;

    let same = inspect(&root, "same.wav", false)?;
    let tagged = inspect(&root, "tagged.wav", false)?;
    assert!(same.pcm.is_some());
    assert_ne!(same.bytes, tagged.bytes);
    assert_eq!(same.pcm, tagged.pcm);
    assert_eq!(same.pcm, inspect(&root, "wider.wav", false)?.pcm);
    for path in ["low-bit.wav", "faster.wav", "mono.wav"] {
        let pcm = inspect(&root, path, false)?.pcm;
        assert!(pcm.is_some(), "{path}");
        assert_ne!(same.pcm, pcm, "{path}");
    }
    assert_eq!(tagged.file.media.title.as_deref(), Some("Retagged"));
    assert_eq!(tagged.file.media.lyrics_bytes, Some(11));
    assert_eq!(same.file.lossless, Some(true));
    assert_eq!(same.file.duration_ms, Some(1_000));
    assert_eq!(same.file.sample_rate, Some(16_000));
    assert_eq!(same.file.channels, Some(2));
    assert_eq!(same.file.bit_depth, Some(16));
    assert_eq!(same.file.bitrate_kbps, Some(512));
    Ok(())
}

fn verify_cache_inspection(
    root: &Path,
    path: &str,
    uses_cache: bool,
) -> Result<(FileObservation, CachedMedia)> {
    let fresh = inspect(root, path, false)?;
    let before = discovery::observe_file(root, path, &fresh.identity)?;
    let mut cached = CachedMedia {
        identity: before.identity.clone(),
        version: before.version.clone(),
        media: fresh.file.media.clone(),
    };
    assert!(cached.media.cache.is_some());
    // A marker makes it observable whether the comparison reused inventory metadata.
    cached.media.title = Some("Cache marker".into());
    let actual = inspect_cached(root, path, false, Some((&before, &cached)))?;
    let mut expected_file = fresh.file;
    if uses_cache {
        expected_file.media = cached.media.clone();
        let mut file = File::open(root.join(path))?;
        let (full, _) = parse_snapshot(&file, path, ParseOptions::new())?;
        let properties = read_properties(&mut file, supported_types(Path::new(path)))
            .context("expected usable properties")?;
        assert_eq!(properties.properties(), full.properties(), "{path}");
    }
    assert_eq!(actual.file, expected_file, "{path}");
    assert_eq!(actual.bytes, fresh.bytes, "{path}");
    assert_eq!(actual.pcm, fresh.pcm, "{path}");
    assert_eq!(actual.identity, fresh.identity, "{path}");
    assert_eq!(actual.modified_nanos, fresh.modified_nanos, "{path}");
    assert!(actual.metadata_read, "{path}");
    Ok((before, cached))
}

#[test]
fn cached_tagged_wav_retains_live_properties_and_evidence_and_rechecks_lyrics() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = "covered.wav";
    let wav = root.join(path);
    write_wave(&wav, 8_000, 1, 16, 1, &vec![0; 16_000])?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title("Live title".into());
    let mut image = b"P6\n768 512\n255\n".to_vec();
    image.resize(image.len() + 768 * 512 * 3, 127);
    tag.push_picture(
        Picture::unchecked(image)
            .mime_type(MimeType::from_str("image/x-portable-pixmap"))
            .pic_type(PictureType::CoverFront)
            .build(),
    );
    tag.save_to_path(&wav, WriteOptions::default())?;
    let lrc = root.join("covered.lrc");
    fs::write(&lrc, b"[00:00.00]First")?;
    let (before, cached) = verify_cache_inspection(&root, path, true)?;
    assert!(cached.media.has_cover);

    fs::write(&lrc, b"[00:00.00]Other")?;
    let current = discovery::observe_file(&root, path, &filesystem::identity(&root, path)?)?;
    assert_eq!(current.identity, before.identity);
    assert_ne!(current.version, before.version);
    let read = inspect_cached(&root, path, false, Some((&current, &cached)))?;
    assert_eq!(read.file.media.title.as_deref(), Some("Live title"));
    assert_eq!(read.file.sample_rate, Some(8_000));
    assert_eq!(read.file.bitrate_kbps, Some(128));
    assert_eq!(read.file.duration_ms, Some(1_000));
    assert!(read.pcm.is_some());
    Ok(())
}

#[test]
fn failed_properties_parse_still_keeps_fresh_byte_evidence() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = "empty.wav";
    write_wave(&root.join(path), 8_000, 1, 16, 1, &[])?;
    let mut media = super::super::read(&root, path)?;
    media.title = Some("Cache marker".into());
    let before = discovery::observe_file(&root, path, &filesystem::identity(&root, path)?)?;
    let cached = CachedMedia {
        identity: before.identity.clone(),
        version: before.version.clone(),
        media,
    };
    let read = inspect_cached(&root, path, false, Some((&before, &cached)))?;
    assert!(!read.metadata_read);
    assert!(read.file.media.title.is_none());
    assert!(
        read.diagnostics
            .iter()
            .any(|(stage, _)| *stage == FileErrorStage::Read)
    );
    assert_eq!(
        read.bytes,
        blake3::hash(&fs::read(root.join(path))?).to_hex().as_str()
    );
    Ok(())
}

#[test]
fn gapless_mp3_rechecks_old_analysis_and_rejects_incomplete_audio() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = "silent.mp3";
    // Silent MPEG-1 Layer III, mono, 128 kbps at 44.1 kHz. Six blocks minus
    // 576 delay and 1926 padding leave 4410 samples. The last block is entirely padding.
    let mut block = [0_u8; 417];
    block[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0xc0]);
    let mut bytes = block.repeat(7);
    bytes[21..33].copy_from_slice(b"Info\0\0\0\x01\0\0\0\x06");
    bytes[33..42].copy_from_slice(b"LAME3.100");
    bytes[54..57].copy_from_slice(&[0x24, 0x07, 0x86]);
    fs::write(root.join(path), &bytes)?;
    let analyze = |cached| {
        inspect_with_analysis(
            &root,
            path,
            false,
            None,
            Some(AnalysisHint {
                cached,
                weak_tool: None,
            }),
        )
    };
    let fresh = analyze(None)?;
    assert!(fresh.pcm.is_some(), "{:?}", fresh.diagnostics);
    assert_eq!(fresh.file.duration_ms, Some(100));
    let mut old = fresh.cached_analysis.context("fresh MP3 analysis")?;
    old.algorithm = 1;
    old.pcm = None;
    assert_eq!(analyze(Some(&old))?.pcm, fresh.pcm);

    let mut corrupt = bytes.clone();
    // Invalid Layer III side information (big_values exceeds 288).
    corrupt[3 * block.len() + 7..3 * block.len() + 9].fill(0xff);
    for bad in [
        &bytes[..bytes.len() - 1],
        &bytes[..bytes.len() - block.len()],
        &[bytes.as_slice(), &block].concat(),
        &corrupt,
    ] {
        fs::write(root.join(path), bad)?;
        let rejected = analyze(None)?;
        assert!(rejected.pcm.is_none() && rejected.cached_analysis.is_none());
        assert!(
            rejected
                .diagnostics
                .iter()
                .any(|(stage, _)| *stage == FileErrorStage::Verify)
        );
        assert_eq!(rejected.bytes, blake3::hash(bad).to_hex().as_str());
    }
    Ok(())
}

fn synthesize_mp3(root: &Path, path: &str, source: &str) -> Result<Inspected> {
    let status = Command::new("ffmpeg")
        .current_dir(root)
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            source,
            "-t",
            "1",
            "-c:a",
            "libmp3lame",
            path,
        ])
        .status()?;
    assert!(status.success());
    let result = inspect(root, path, false)?;
    assert!(result.pcm.is_some(), "{:?}", result.diagnostics);
    assert_eq!(result.file.duration_ms, Some(1_000));
    Ok(result)
}

#[test]
#[ignore = "requires ffmpeg with libmp3lame"]
fn gapless_mp3_preserves_channel_layout_and_order() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let mono = synthesize_mp3(&root, "mono.mp3", "anullsrc=r=44100:cl=mono")?;
    let stereo = synthesize_mp3(&root, "stereo.mp3", "anullsrc=r=44100:cl=stereo")?;
    assert_eq!(mono.file.channels, Some(1));
    assert_eq!(stereo.file.channels, Some(2));
    assert_ne!(mono.pcm, stereo.pcm);

    let left = synthesize_mp3(&root, "left.mp3", "aevalsrc=0.2*sin(2*PI*440*t)|0:s=44100")?;
    let right = synthesize_mp3(&root, "right.mp3", "aevalsrc=0|0.2*sin(2*PI*440*t):s=44100")?;
    assert_ne!(left.pcm, right.pcm);
    Ok(())
}

#[test]
#[ignore = "requires ffmpeg with libmp3lame"]
fn gapless_mp3_verifies_complete_pcm() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let result = synthesize_mp3(&root, "silent.mp3", "anullsrc=r=44100:cl=stereo")?;
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title("Retagged silence".into());
    tag.save_to_path(root.join("silent.mp3"), WriteOptions::default())?;
    let tagged = inspect(&root, "silent.mp3", false)?;
    assert_ne!(result.bytes, tagged.bytes);
    assert_eq!(result.pcm, tagged.pcm);
    Ok(())
}

#[test]
#[ignore = "requires ffmpeg with FLAC, MP3, AAC and Opus encoding"]
fn cache_preserves_properties_for_real_containers() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let samples = (0..64_000)
        .flat_map(|i| ((i % 12_947) as i16 - 783).to_le_bytes())
        .collect::<Vec<_>>();
    write_wave(&root.join("source.wav"), 32_000, 2, 16, 1, &samples)?;
    for (path, codec, uses_cache) in [
        ("track.flac", "flac", true),
        ("track.mp3", "libmp3lame", true),
        ("track.m4a", "aac", true),
        ("track.opus", "libopus", false),
    ] {
        let status = Command::new("ffmpeg")
            .current_dir(&root)
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-i",
                "source.wav",
                "-c:a",
                codec,
                "-metadata",
                "title=Recorded track",
                path,
            ])
            .status()?;
        assert!(status.success(), "{path}");
        verify_cache_inspection(&root, path, uses_cache)?;
    }
    Ok(())
}

#[test]
fn float_precision_and_truncated_pcm_are_not_treated_as_equal() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let float = 0.5_f64;
    write_wave(
        &root.join("f32.wav"),
        8_000,
        1,
        32,
        3,
        &0.5_f32.to_le_bytes(),
    )?;
    write_wave(&root.join("f64.wav"), 8_000, 1, 64, 3, &float.to_le_bytes())?;
    let changed = f64::from_bits(float.to_bits() + 1);
    write_wave(
        &root.join("finer.wav"),
        8_000,
        1,
        64,
        3,
        &changed.to_le_bytes(),
    )?;
    let pcm = inspect(&root, "f64.wav", false)?.pcm;
    assert!(pcm.is_some());
    assert_eq!(pcm, inspect(&root, "f32.wav", false)?.pcm);
    assert_ne!(pcm, inspect(&root, "finer.wav", false)?.pcm);
    write_wave(&root.join("truncated.wav"), 8_000, 1, 16, 1, &[1, 2, 3, 4])?;
    File::options()
        .write(true)
        .open(root.join("truncated.wav"))?
        .set_len(46)?;
    let truncated = inspect(&root, "truncated.wav", false)?;
    assert!(truncated.pcm.is_none());
    assert_eq!(
        truncated.bytes,
        blake3::hash(&fs::read(root.join("truncated.wav"))?)
            .to_hex()
            .as_str()
    );
    Ok(())
}

#[test]
fn validates_full_track_fingerprint_coverage() -> Result<()> {
    let duration_ms = 150_000;
    let words = (duration_ms * 11_025 / 1_000 - 28_666) / 1_365;
    let output = |duration, count| Fingerprint {
        duration,
        fingerprint: vec![u32::MAX; count],
    };
    assert_eq!(
        output(150.0, words as usize).complete(duration_ms)?.len(),
        words as usize
    );
    assert!(output(150.0, 900).complete(duration_ms).is_err());
    assert!(output(140.0, words as usize).complete(duration_ms).is_err());
    assert!(output(0.0, words as usize).complete(duration_ms).is_err());
    Ok(())
}

#[test]
fn lookup_requires_compact_algorithm_two_and_keeps_full_duration() -> Result<()> {
    let words: u32 = (120 * 11_025 - 28_666) / 1_365;
    let mut binary = words.to_be_bytes().to_vec();
    binary[0] = 1;
    binary.resize(binary.len() + (words as usize * 3).div_ceil(8), 0);
    let result = |binary: &[u8], duration| Fingerprint {
        duration,
        fingerprint: URL_SAFE_NO_PAD.encode(binary),
    };
    let compact = URL_SAFE_NO_PAD.encode(&binary);
    assert_eq!(result(&binary, 150.6).for_lookup(150_600)?, (compact, 150));
    assert!(result(&binary, 120.0).for_lookup(150_600).is_err());
    assert!(result(&binary, 150.6).for_lookup(50_000).is_err());
    assert!(result(&binary[..4], 150.6).for_lookup(150_600).is_err());
    binary[0] = 0;
    assert!(result(&binary, 150.6).for_lookup(150_600).is_err());
    Ok(())
}

#[test]
fn lookup_fingerprints_the_pinned_file_and_rejects_a_swapped_path() -> Result<()> {
    const COMPACT: &str = "AQAAE0mUaEkSZSoAAAAAAAAA";
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let path = "track.WAV";
    write_wave(&root.join(path), 8_000, 1, 16, 1, &vec![0; 80_000])?;
    let expected = filesystem::identity(&root, path)?;
    let run = |mut file: &File, requested: &str| {
        assert_eq!(requested, path);
        assert_eq!(FileIdentity::from_file(&file)?, expected);
        let mut header = [0; 4];
        file.read_exact(&mut header)?;
        assert_eq!(&header, b"RIFF");
        Ok(serde_json::to_vec(
            &serde_json::json!({"duration": 5.0, "fingerprint": COMPACT}),
        )?)
    };
    assert_eq!(
        lookup_fingerprint_with(&root, path, &expected, run)?,
        (COMPACT.into(), 5)
    );

    let moved = root.join("moved.wav");
    let swapped = lookup_fingerprint_with(&root, path, &expected, |file, path| {
        fs::rename(root.join(path), &moved)?;
        fs::copy(&moved, root.join(path))?;
        run(file, path)
    });
    assert!(
        swapped
            .unwrap_err()
            .to_string()
            .contains("changed while fingerprinting")
    );
    assert!(
        lookup_fingerprint_with(&root, path, &expected, |_, _| panic!(
            "stale input reached fpcalc"
        ))
        .is_err()
    );

    fs::remove_file(root.join(path))?;
    symlink(&moved, root.join(path))?;
    assert!(
        lookup_fingerprint_with(&root, path, &expected, |_, _| panic!(
            "symlink input reached fpcalc"
        ))
        .is_err()
    );
    Ok(())
}

#[test]
fn bounds_fpcalc_process_and_rejects_nonzero_exit() -> Result<()> {
    let error = fpcalc(Command::new("sleep").arg("60"), Duration::from_millis(30)).unwrap_err();
    assert!(error.to_string().contains("timed out"));
    let error = fpcalc(&mut Command::new("yes"), Duration::from_secs(3)).unwrap_err();
    assert!(error.to_string().contains("output exceeds"));
    let error = fpcalc(
        Command::new("sh").args(["-c", "printf 'sample decoder error' >&2; exit 3"]),
        Duration::from_secs(3),
    )
    .unwrap_err();
    assert!(error.to_string().contains("exited with"));
    assert!(format!("{error:#}").contains("sample decoder error"));
    Ok(())
}

#[test]
#[ignore = "requires ffmpeg with FLAC encoding"]
fn verified_pcm_matches_lossless_transcode() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let samples = (0..64_000)
        .flat_map(|i| ((i % 12_947) as i16 - 783).to_le_bytes())
        .collect::<Vec<_>>();
    write_wave(&root.join("source.wav"), 32_000, 2, 16, 1, &samples)?;
    let status = Command::new("ffmpeg")
        .current_dir(&root)
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-i",
            "source.wav",
            "copy.flac",
        ])
        .status()?;
    assert!(status.success());
    let wave = inspect(&root, "source.wav", false)?;
    let flac = inspect(&root, "copy.flac", false)?;
    assert!(wave.pcm.is_some());
    assert_eq!(wave.pcm, flac.pcm);
    assert_ne!(wave.bytes, flac.bytes);

    let mut unknown = fs::read(root.join("copy.flac"))?;
    // Clear the STREAMINFO total sample count while preserving rate/layout/depth.
    unknown[21] &= 0xf0;
    unknown[22..26].fill(0);
    fs::write(root.join("unknown.flac"), unknown)?;
    assert!(inspect(&root, "unknown.flac", false)?.pcm.is_none());
    Ok(())
}
