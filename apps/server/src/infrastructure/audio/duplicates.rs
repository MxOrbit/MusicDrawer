use std::{
    fs::File,
    io::{self, BufReader, Read, Seek},
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use lofty::{
    config::ParseOptions,
    file::{AudioFile, FileType, TaggedFile, TaggedFileExt},
    probe::Probe,
};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use serde::{Deserialize, Serialize};
use symphonia::{
    core::{
        audio::{AudioSpec, Channels, GenericAudioBufferRef, Position},
        codecs::{
            CodecParameters,
            audio::{AudioCodecId, AudioDecoderOptions, well_known::*},
        },
        formats::{FormatOptions, FormatReader, Track, probe::Hint, well_known::FORMAT_ID_MP3},
        io::{MediaSourceStream, MediaSourceStreamOptions},
        meta::MetadataOptions,
        packet::Packet,
        units::TimeBase,
    },
    default::{get_codecs, get_probe},
};

use crate::{
    domain::{
        diagnostics::FileErrorStage, duplicates::DuplicateFile, inventory::CachedMedia,
        lyrics::LyricTrack, media::Media,
    },
    infrastructure::{
        discovery::{FileObservation, ReadChanged, physical_identity},
        filesystem::{self, FileIdentity, open_parent},
    },
};

use super::{
    media_snapshot, media_with_cache, open_regular_file, parse_snapshot, supported_types,
    tagging::EmbeddedLyrics,
};

pub struct Inspected {
    pub file: DuplicateFile,
    pub identity: FileIdentity,
    pub metadata_read: bool,
    pub modified_nanos: i128,
    pub bytes: String,
    pub pcm: Option<String>,
    pub fingerprint: Option<Vec<u32>>,
    pub diagnostics: Vec<(FileErrorStage, anyhow::Error)>,
    pub(crate) cached_analysis: Option<ComparisonCache>,
}

// Bump this when the decoder, PCM normalization or saved quality fields change.
const ANALYSIS_VERSION: u32 = 2;
const MAX_CACHED_FINGERPRINT_WORDS: usize = 16_384;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct ComparisonCache {
    algorithm: u32,
    extension: String,
    bytes: String,
    pcm: Option<String>,
    duration_ms: Option<u64>,
    sample_rate: Option<u32>,
    bit_depth: Option<u16>,
    channels: Option<u16>,
    codec: Option<String>,
    lossless: Option<bool>,
    weak: Option<(String, Vec<u32>)>,
}

pub(crate) struct AnalysisHint<'a> {
    pub cached: Option<&'a ComparisonCache>,
    pub weak_tool: Option<&'a str>,
}

pub fn inspect(root: &Path, path: &str, include_weak: bool) -> Result<Inspected> {
    inspect_cached(root, path, include_weak, None)
}

/// Read audio properties and comparison evidence from the same open regular file.
pub(crate) fn inspect_cached(
    root: &Path,
    path: &str,
    include_weak: bool,
    cache: Option<(&FileObservation, &CachedMedia)>,
) -> Result<Inspected> {
    inspect_with_analysis(root, path, include_weak, cache, None)
}

pub(crate) fn inspect_with_analysis(
    root: &Path,
    path: &str,
    include_weak: bool,
    cache: Option<(&FileObservation, &CachedMedia)>,
    analysis: Option<AnalysisHint<'_>>,
) -> Result<Inspected> {
    let supported = supported_types(Path::new(path));
    ensure!(
        !supported.is_empty(),
        "unsupported music extension in {path:?}"
    );
    let (parent, name) = open_parent(root, path).context("open audio parent")?;
    let mut file = open_regular_file(&parent, name).context("open duplicate candidate")?;
    let identity = FileIdentity::from_file(&file)?;
    let meta = file.metadata()?;
    let changed = (meta.ctime(), meta.ctime_nsec());
    let size = meta.len();
    let modified_nanos = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let modified_ms = i64::try_from(modified_nanos.div_euclid(1_000_000))?;

    let mut hash = blake3::Hasher::new();
    let count = io::copy(&mut (&file).take(size.saturating_add(1)), &mut hash)
        .context("hash duplicate candidate bytes")?;
    if count != size {
        return Err(ReadChanged).context("file changed while hashing duplicate candidate");
    }
    let bytes = hash.finalize().to_hex().to_string();
    let extension = super::music_extension(Path::new(path)).context("music extension")?;
    let weak_tool = analysis.as_ref().and_then(|hint| hint.weak_tool);
    let previous = analysis
        .as_ref()
        .and_then(|hint| hint.cached)
        .filter(|row| {
            row.algorithm == ANALYSIS_VERSION && row.extension == extension && row.bytes == bytes
        });

    let mut diagnostics = Vec::new();
    let mut sidecars = Vec::new();
    let (lyrics, cacheable_lyrics) =
        match super::super::monitor::comparison_lyrics(&parent, name, &mut sidecars)
            .context("inspect paired lyrics")
        {
            Ok(lyrics) => (lyrics, true),
            Err(error) => {
                sidecars.clear();
                diagnostics.push((FileErrorStage::Read, error));
                (None, false)
            }
        };
    // Ogg still loads the entire comment packet with tags disabled.
    let skip_tags = matches!(
        supported,
        [FileType::Wav | FileType::Flac | FileType::Mpeg | FileType::Mp4]
    );
    let cached = match cache {
        Some((observed, cached))
            if skip_tags
                && cacheable_lyrics
                // Reinspect embedded tracks for title and timestamp conflicts.
                && cached.media.lyrics_bytes.unwrap_or_default() <= lyrics.as_ref().map_or(0, |l| l.size)
                && changed == observed.changed
                && lyrics == observed.lyrics
                && cached.matches(observed, path) =>
        {
            ensure!(
                physical_identity(&file, &identity)? == observed.identity,
                ReadChanged
            );
            read_properties(&mut file, supported).map(|tagged| (tagged, &cached.media))
        }
        _ => None,
    };
    let (tagged, media) = if let Some((tagged, media)) = cached {
        (Some(tagged), media.clone())
    } else {
        let lyrics_bytes = lyrics
            .as_ref()
            .map(|entry| entry.size)
            .filter(|&size| size > 0);
        match parse_snapshot(&file, path, ParseOptions::new())
            .context("read tags and audio properties")
        {
            Ok((tagged, albums)) => {
                let media = if cacheable_lyrics {
                    media_with_cache(&tagged, albums, changed, path, lyrics)
                } else {
                    media_snapshot(&tagged, lyrics_bytes)
                };
                (Some(tagged), media)
            }
            Err(error) => {
                diagnostics.push((FileErrorStage::Read, error));
                (
                    None,
                    Media {
                        lyrics_bytes,
                        ..Media::default()
                    },
                )
            }
        }
    };
    let mut display = display_file(path, media, tagged.as_ref(), size, modified_ms);

    let (pcm, decoded) = if let Some(previous) = previous {
        display.duration_ms = previous.duration_ms;
        display.sample_rate = previous.sample_rate;
        display.bit_depth = previous.bit_depth;
        display.channels = previous.channels;
        display.codec.clone_from(&previous.codec);
        display.lossless = previous.lossless;
        (previous.pcm.clone(), true)
    } else {
        match decode_pcm(&mut file, &mut display) {
            Ok(pcm) => (pcm, true),
            Err(error) => {
                diagnostics.push((FileErrorStage::Verify, error));
                (None, false)
            }
        }
    };

    let track = LyricTrack {
        title: display.media.title.as_deref(),
        duration_ms: display.duration_ms,
    };
    let external = sidecars
        .iter()
        .filter(|(_, analysis)| analysis.suitable_for(track))
        .map(|(size, _)| size)
        .sum::<u64>();
    let embedded = tagged.as_ref().map_or(0, |tagged| {
        EmbeddedLyrics::read(tagged).suitable_bytes(track)
    });
    display.scan_lyrics_bytes = embedded + external;

    let weak_cached = previous
        .and_then(|row| row.weak.as_ref())
        .filter(|(tool, _)| Some(tool.as_str()) == weak_tool);
    let fingerprint = if !include_weak {
        None
    } else if let Some((_, words)) = weak_cached {
        Some(words.clone())
    } else {
        match file
            .rewind()
            .context("seek to fingerprint audio")
            .and_then(|()| fingerprint(&file, path, display.duration_ms))
        {
            Ok(fingerprint) => Some(fingerprint),
            Err(error) => {
                diagnostics.push((
                    FileErrorStage::Fingerprint,
                    error.context("fingerprint audio"),
                ));
                None
            }
        }
    };

    let after = file.metadata()?;
    if changed != (after.ctime(), after.ctime_nsec())
        || identity != FileIdentity::from_file(&file)?
        || identity != filesystem::identity(root, path)?
    {
        return Err(ReadChanged).context("file changed while inspecting duplicate candidate");
    }

    let cacheable_fingerprint = fingerprint
        .as_ref()
        .filter(|words| words.len() <= MAX_CACHED_FINGERPRINT_WORDS);
    let weak_updated =
        weak_tool.is_some() && weak_cached.is_none() && cacheable_fingerprint.is_some();
    let cached_analysis =
        (analysis.is_some() && decoded && tagged.is_some() && (previous.is_none() || weak_updated))
            .then(|| ComparisonCache {
                algorithm: ANALYSIS_VERSION,
                extension: extension.to_owned(),
                bytes: bytes.clone(),
                pcm: pcm.clone(),
                duration_ms: display.duration_ms,
                sample_rate: display.sample_rate,
                bit_depth: display.bit_depth,
                channels: display.channels,
                codec: display.codec.clone(),
                lossless: display.lossless,
                weak: weak_tool
                    .zip(cacheable_fingerprint)
                    .map(|(tool, words)| (tool.to_owned(), words.clone())),
            });
    Ok(Inspected {
        metadata_read: tagged.is_some(),
        file: display,
        identity,
        modified_nanos,
        bytes,
        pcm,
        fingerprint,
        diagnostics,
        cached_analysis,
    })
}

fn decode_pcm(file: &mut File, display: &mut DuplicateFile) -> Result<Option<String>> {
    file.rewind().context("seek to decode PCM")?;
    let mut format = get_probe()
        .probe(
            &Hint::new(),
            MediaSourceStream::new(
                Box::new(file.try_clone().context("open PCM decoder input")?),
                MediaSourceStreamOptions::default(),
            ),
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .context("probe audio container for PCM decoding")?;
    inspect_pcm(format.as_mut(), display).context("decode and verify complete PCM")
}

fn read_tags(
    file: &File,
    supported: &[FileType],
    options: ParseOptions,
) -> Result<Option<TaggedFile>> {
    let probe = Probe::new(BufReader::new(file))
        .options(options)
        .guess_file_type()?;
    match probe.file_type() {
        Some(kind) if supported.contains(&kind) => Ok(Some(probe.read()?)),
        _ => Ok(None),
    }
}

fn read_properties(file: &mut File, supported: &[FileType]) -> Option<TaggedFile> {
    file.rewind().ok()?;
    let options = ParseOptions::new().read_tags(false).read_cover_art(false);
    let tagged = read_tags(file, supported, options).ok()??;
    let properties = tagged.properties();
    (!properties.duration().is_zero()
        && properties.audio_bitrate().is_some_and(|value| value > 0)
        && properties.sample_rate().is_some_and(|value| value > 0)
        && properties.channels().is_some_and(|value| value > 0)
        && (!matches!(tagged.file_type(), FileType::Wav | FileType::Flac)
            || properties.bit_depth().is_some_and(|value| value > 0)))
    .then_some(tagged)
}

fn display_file(
    path: &str,
    media: Media,
    tagged: Option<&TaggedFile>,
    size: u64,
    modified_ms: i64,
) -> DuplicateFile {
    let properties = tagged.map(AudioFile::properties);
    let codec = tagged.and_then(|tag| match tag.file_type() {
        FileType::Flac => Some(("flac", true)),
        FileType::Mpeg => Some(("mp3", false)),
        FileType::Vorbis => Some(("vorbis", false)),
        FileType::Opus => Some(("opus", false)),
        FileType::Speex => Some(("speex", false)),
        _ => None,
    });
    DuplicateFile {
        scan_lyrics_bytes: 0,
        path: path.into(),
        file_id: None,
        media,
        codec: codec.map(|(name, _)| name.into()),
        lossless: codec.map(|(_, lossless)| lossless),
        duration_ms: properties
            .and_then(|p| u64::try_from(p.duration().as_millis()).ok())
            .filter(|ms| *ms > 0),
        bitrate_kbps: properties
            .and_then(|p| p.audio_bitrate())
            .filter(|v| *v > 0),
        sample_rate: properties.and_then(|p| p.sample_rate()).filter(|v| *v > 0),
        bit_depth: properties
            .and_then(|p| p.bit_depth())
            .filter(|v| *v > 0)
            .map(u16::from),
        channels: properties
            .and_then(|p| p.channels())
            .filter(|v| *v > 0)
            .map(u16::from),
        size,
        modified_ms,
    }
}

fn inspect_pcm(format: &mut dyn FormatReader, file: &mut DuplicateFile) -> Result<Option<String>> {
    let mut tracks = format.tracks().iter().filter_map(|track| {
        track
            .codec_params
            .as_ref()
            .and_then(CodecParameters::audio)
            .map(|params| (track, params))
    });
    let Some((track, params)) = tracks.next() else {
        return Ok(None);
    };
    let single_track = tracks.next().is_none();
    let spec = params.sample_rate.zip(params.channels.clone());
    file.sample_rate = params.sample_rate.filter(|v| *v > 0).or(file.sample_rate);
    file.bit_depth = params
        .bits_per_sample
        .and_then(|v| u16::try_from(v).ok())
        .filter(|v| *v > 0)
        .or(file.bit_depth);
    file.channels = params
        .channels
        .as_ref()
        .and_then(|v| u16::try_from(v.count()).ok())
        .filter(|v| *v > 0)
        .or(file.channels);
    if params.codec == CODEC_ID_OPUS {
        file.codec = Some("opus".into());
        file.lossless = Some(false);
    }
    if let Some(duration) = track
        .time_base
        .zip(track.duration)
        .and_then(|(base, dur)| base.calc_duration(dur))
        .and_then(|time| u64::try_from(time.as_nanos() / 1_000_000).ok())
        .filter(|ms| *ms > 0)
    {
        file.duration_ms = Some(duration);
    }
    let mut decoder =
        get_codecs().make_audio_decoder(params, &AudioDecoderOptions::default().verify(true))?;
    let codec = decoder.codec_info().short_name;
    file.codec = Some(codec.into());
    file.lossless = lossless(params.codec, codec);

    let Some((rate, Channels::Positioned(positions))) = spec else {
        return Ok(None);
    };
    let Some(frames) = track.num_frames.filter(|frames| *frames > 0) else {
        return Ok(None);
    };
    // MPEG streams without gapless metadata may have only an estimated frame count.
    if !single_track
        || track.time_base != TimeBase::try_from_recip(rate)
        || positions.is_empty()
        || (params.codec == CODEC_ID_MP3 && track.delay.is_none() && track.padding.is_none())
    {
        return Ok(None);
    }
    let track = track.clone();
    let native_mp3 = format.format_info().format == FORMAT_ID_MP3;
    // Symphonia 0.6.1 maps MPEG ChannelMode::Mono to FRONT_LEFT in the
    // reader and FRONT_CENTER in the decoder. Match the exact mono mask only.
    let positions = if native_mp3 && positions == Position::FRONT_LEFT {
        Position::FRONT_CENTER
    } else {
        positions
    };
    let mut pcm = Pcm::new(rate, positions);
    let mut encoded_frames = 0_u64;
    while let Some(mut packet) = format.next_packet()? {
        if packet.track_id != track.id {
            continue;
        }
        if native_mp3 {
            // Symphonia 0.6.1's MPEG reader sets dur to the full block length in
            // trimmed_dur. The gapless decoder already removes both trims.
            encoded_frames = encoded_frames
                .checked_add(packet.dur.get())
                .context("MP3 frame count overflow")?;
            // The reader reports the distance past the track end, which can
            // include padding in earlier packets. Only trim this block's share.
            ensure!(
                packet.trim_end.get() <= u64::from(track.padding.unwrap_or_default()),
                "MP3 packet exceeds declared padding"
            );
            packet.trim_end = packet.trim_end.min(packet.dur);
            packet.dur = packet
                .dur
                .checked_sub(packet.trim_start)
                .and_then(|dur| dur.checked_sub(packet.trim_end))
                .context("MP3 trims exceed packet duration")?;
        }
        let audio = decoder.decode(&packet)?;
        pcm.push(&track, &packet, audio)?;
    }
    if native_mp3 {
        // A whole missing or extra padding packet can leave the same valid PCM count.
        let discard = u64::from(track.delay.unwrap_or_default())
            + u64::from(track.padding.unwrap_or_default());
        ensure!(
            encoded_frames.checked_sub(discard) == Some(frames),
            "MP3 frame count disagrees with gapless metadata"
        );
    }
    ensure!(
        pcm.frames == frames && decoder.finalize().verify_ok != Some(false),
        "decoded frame count or codec verification disagrees with the container"
    );
    file.duration_ms = u64::try_from(u128::from(frames) * 1_000 / u128::from(rate))
        .ok()
        .filter(|v| *v > 0)
        .or(file.duration_ms);
    Ok(Some(pcm.finish()))
}

fn lossless(codec: AudioCodecId, name: &str) -> Option<bool> {
    match codec {
        CODEC_ID_FLAC | CODEC_ID_ALAC => Some(true),
        CODEC_ID_AAC | CODEC_ID_MP3 | CODEC_ID_OPUS | CODEC_ID_VORBIS | CODEC_ID_PCM_ALAW
        | CODEC_ID_PCM_MULAW => Some(false),
        _ if name.starts_with("pcm_") => Some(true),
        _ => None,
    }
}

struct Pcm {
    hash: blake3::Hasher,
    spec: AudioSpec,
    frames: u64,
    float: Option<bool>,
    integers: Vec<i32>,
    floats: Vec<f64>,
    canonical: Vec<u8>,
}

impl Pcm {
    fn new(rate: u32, positions: Position) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(b"musicdrawer-pcm-v1\0");
        hash.update(&rate.to_le_bytes());
        hash.update(&positions.bits().to_le_bytes());
        Self {
            hash,
            spec: AudioSpec::new(rate, Channels::Positioned(positions)),
            frames: 0,
            float: None,
            integers: Vec::new(),
            floats: Vec::new(),
            canonical: Vec::new(),
        }
    }

    fn push(
        &mut self,
        track: &Track,
        packet: &Packet,
        audio: GenericAudioBufferRef<'_>,
    ) -> Result<()> {
        let frames = packet.dur.get();
        ensure!(
            u64::try_from(audio.frames())? == frames,
            "packet duration disagrees with decoded audio"
        );
        if frames == 0 {
            return Ok(());
        }
        let time = packet.pts.checked_add(packet.trim_start);
        let expected = track.start_ts.checked_add(self.frames.into());
        ensure!(
            time.is_some() && time == expected,
            "non-contiguous PCM timestamps"
        );
        ensure!(
            *audio.spec() == self.spec,
            "PCM sample rate or layout changed"
        );
        let float = matches!(
            audio,
            GenericAudioBufferRef::F32(_) | GenericAudioBufferRef::F64(_)
        );
        match self.float {
            None => {
                self.float = Some(float);
                self.hash.update(&[u8::from(float)]);
            }
            Some(previous) => ensure!(previous == float, "PCM sample representation changed"),
        }

        self.canonical.clear();
        if float {
            // Extending f32 to f64 is exact. Keep all f64 mantissa bits as well.
            audio.copy_to_vec_interleaved(&mut self.floats);
            for &sample in &self.floats {
                ensure!(sample.is_finite(), "non-finite PCM sample");
                self.canonical.extend(sample.to_le_bytes());
            }
        } else {
            // View integer samples as signed, left-aligned i32 values without quantizing.
            audio.copy_to_vec_interleaved(&mut self.integers);
            for &sample in &self.integers {
                self.canonical.extend(sample.to_le_bytes());
            }
        }
        self.hash.update(&self.canonical);
        self.frames = self
            .frames
            .checked_add(frames)
            .context("PCM frame count overflow")?;
        Ok(())
    }

    fn finish(mut self) -> String {
        self.hash.update(&self.frames.to_le_bytes());
        self.hash.finalize().to_hex().to_string()
    }
}

const MAX_FPCALC_OUTPUT: usize = 8 * 1024 * 1024;
const MAX_FPCALC_DIAGNOSTIC: usize = 1_024;
const LOOKUP_WINDOW_SECS: u64 = 120;

/// Checks that fpcalc is executable and its libraries are available on this host.
pub(crate) fn check_weak_availability() -> Result<String> {
    let output = fpcalc(
        Command::new("fpcalc").arg("-version"),
        Duration::from_secs(2),
    )?;
    ensure!(
        output.starts_with(b"fpcalc version "),
        "unexpected fpcalc version response"
    );
    Ok(String::from_utf8(output)?.trim().to_owned())
}

#[derive(Deserialize)]
struct Fingerprint<T> {
    duration: f64,
    fingerprint: T,
}

impl Fingerprint<Vec<u32>> {
    fn complete(self, duration_ms: u64) -> Result<Vec<u32>> {
        verify_coverage(
            self.duration,
            self.fingerprint.len() as u64,
            duration_ms,
            duration_ms,
        )?;
        Ok(self.fingerprint)
    }
}

fn verify_coverage(
    reported_secs: f64,
    words: u64,
    duration_ms: u64,
    coverage_ms: u64,
) -> Result<()> {
    // Algorithm 2 consumes 11,025 samples/sec with one 1,365-sample step
    // per word after its 28,666-sample analysis window and startup delay.
    // The reported duration is container metadata, so check the number
    // of words too. Allow for codec delay, EOF flushing and rounding.
    const TOLERANCE_MS: u64 = 500;
    let samples = words * 1_365 + 28_666;
    let measured = samples * 1_000 / 11_025;
    ensure!(
        reported_secs.is_finite()
            && reported_secs > 0.0
            && ((reported_secs * 1_000.0).round() as u64).abs_diff(duration_ms) <= TOLERANCE_MS
            && measured.abs_diff(coverage_ms) <= TOLERANCE_MS
            && words != 0,
        "fingerprint does not cover the expected audio duration"
    );
    Ok(())
}

/// Computes a compact Chromaprint for AcoustID on a blocking worker.
pub fn lookup_fingerprint(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
) -> Result<(String, u32)> {
    lookup_fingerprint_with(root, path, expected, |file, path| {
        let length = LOOKUP_WINDOW_SECS.to_string();
        fpcalc_audio(file, path, Duration::from_secs(25), &["-length", &length])
    })
}

fn lookup_fingerprint_with(
    root: &Path,
    path: &str,
    expected: &FileIdentity,
    run: impl FnOnce(&File, &str) -> Result<Vec<u8>>,
) -> Result<(String, u32)> {
    let supported = supported_types(Path::new(path));
    ensure!(!supported.is_empty(), "unsupported music extension");
    let (parent, name) = open_parent(root, path)?;
    let mut file = open_regular_file(&parent, name)?;
    let before = file.metadata()?;
    ensure!(
        &FileIdentity::from_file(&file)? == expected,
        "music file changed"
    );
    let options = ParseOptions::new().read_tags(false).read_cover_art(false);
    let tagged = read_tags(&file, supported, options)?.context("unknown audio container")?;
    let duration_ms = u64::try_from(tagged.properties().duration().as_millis())?;
    ensure!(
        duration_ms >= 3_000,
        "audio is too short for fingerprint lookup"
    );

    file.rewind()?;
    let output = run(&file, path)?;
    let after = file.metadata()?;
    ensure!(
        (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec())
            && &FileIdentity::from_file(&file)? == expected
            && &filesystem::identity(root, path)? == expected,
        "music file changed while fingerprinting"
    );
    let result: Fingerprint<String> = serde_json::from_slice(&output)
        .map_err(|_| anyhow::anyhow!("invalid compact fpcalc output"))?;
    result.for_lookup(duration_ms)
}

impl Fingerprint<String> {
    fn for_lookup(self, duration_ms: u64) -> Result<(String, u32)> {
        let binary = URL_SAFE_NO_PAD.decode(&self.fingerprint)?;
        // The compact header stores the zero-based algorithm and a 24-bit word count.
        let [1, high, mid, low, payload @ ..] = binary.as_slice() else {
            bail!("invalid compact algorithm 2 fingerprint");
        };
        let words = u64::from(u32::from_be_bytes([0, *high, *mid, *low]));
        ensure!(
            words * 3 <= payload.len() as u64 * 8,
            "truncated compact fingerprint"
        );
        verify_coverage(
            self.duration,
            words,
            duration_ms,
            duration_ms.min(LOOKUP_WINDOW_SECS * 1_000),
        )?;
        // Use the full track duration, even when the fingerprint was clipped to 120 seconds.
        Ok((self.fingerprint, u32::try_from(duration_ms / 1_000)?))
    }
}

fn fingerprint(file: &File, path: &str, duration_ms: Option<u64>) -> Result<Vec<u32>> {
    let duration_ms =
        duration_ms.context("track duration unavailable for fingerprint verification")?;
    let timeout = Duration::from_secs((10 + duration_ms / 10_000).min(180));
    let output = fpcalc_audio(file, path, timeout, &["-raw", "-length", "0"])?;
    let fingerprint: Fingerprint<Vec<u32>> =
        serde_json::from_slice(&output).context("parse fpcalc fingerprint response")?;
    fingerprint.complete(duration_ms)
}

fn fpcalc_audio(file: &File, path: &str, timeout: Duration, options: &[&str]) -> Result<Vec<u8>> {
    let extension = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    // Force an audio demuxer so untrusted inputs cannot select a playlist parser.
    let demuxer = match extension.to_ascii_lowercase().as_str() {
        "mp3" => "mp3",
        "flac" => "flac",
        "wav" => "wav",
        "m4a" => "mov",
        "ogg" | "oga" | "opus" => "ogg",
        _ => bail!("no fingerprint demuxer for this extension"),
    };
    // A seekable inherited descriptor also supports M4A with a trailing moov atom.
    let input = if cfg!(target_os = "linux") {
        "/proc/self/fd/0"
    } else {
        "/dev/fd/0"
    };
    fpcalc(
        Command::new("fpcalc")
            .args(["-json", "-algorithm", "2", "-format", demuxer])
            .args(options)
            .arg(input)
            .stdin(Stdio::from(file.try_clone()?)),
        timeout,
    )
}

fn fpcalc(command: &mut Command, timeout: Duration) -> Result<Vec<u8>> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start fpcalc")?;
    let result = read_child(&mut child, timeout);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn read_child(child: &mut Child, timeout: Duration) -> Result<Vec<u8>> {
    let stdout = child.stdout.take().context("open fpcalc stdout")?;
    let stderr = child.stderr.take().context("open fpcalc stderr")?;
    let mut stdout = File::from(std::os::fd::OwnedFd::from(stdout));
    let mut stderr = File::from(std::os::fd::OwnedFd::from(stderr));
    for pipe in [&stdout, &stderr] {
        fcntl_setfl(pipe, fcntl_getfl(pipe)? | OFlags::NONBLOCK)?;
    }
    let start = Instant::now();
    let mut output = Vec::new();
    let mut diagnostic = Vec::new();
    let mut buffer = [0; 8192];
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    loop {
        ensure!(start.elapsed() < timeout, "fpcalc timed out");
        let mut progressed = false;
        if !stdout_eof
            && let Some(n) = read_pipe(&mut stdout, &mut buffer).context("read fpcalc output")?
        {
            stdout_eof = n == 0;
            ensure!(
                n <= MAX_FPCALC_OUTPUT - output.len(),
                "fpcalc output exceeds limit"
            );
            output.extend_from_slice(&buffer[..n]);
            progressed |= n != 0;
        }
        if !stderr_eof
            && let Some(n) =
                read_pipe(&mut stderr, &mut buffer).context("read fpcalc diagnostics")?
        {
            stderr_eof = n == 0;
            let retained = n.min(MAX_FPCALC_DIAGNOSTIC - diagnostic.len());
            diagnostic.extend_from_slice(&buffer[..retained]);
            progressed |= n != 0;
        }
        if stdout_eof
            && stderr_eof
            && let Some(status) = child.try_wait()?
        {
            if !status.success() {
                let diagnostic = String::from_utf8_lossy(&diagnostic);
                let message = diagnostic.trim();
                if message.is_empty() {
                    bail!("fpcalc exited with {status}");
                }
                return Err(
                    anyhow::anyhow!("{message}").context(format!("fpcalc exited with {status}"))
                );
            }
            return Ok(output);
        }
        if !progressed {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn read_pipe(pipe: &mut File, buffer: &mut [u8]) -> io::Result<Option<usize>> {
    match pipe.read(buffer) {
        Ok(n) => Ok(Some(n)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;
