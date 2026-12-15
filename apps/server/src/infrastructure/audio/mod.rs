mod albums;
pub mod duplicates;
pub(crate) mod source_assets;
pub mod tagging;
pub(crate) mod viewer;

pub(crate) use tagging::{preserve_staged_audio_metadata, strip_empty_embedded_lyrics};

use std::fs::File;
use std::io::{BufReader, Seek};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use lofty::config::ParseOptions;
use lofty::file::{AudioFile, FileType, TaggedFile, TaggedFileExt};
use lofty::mp4::{AtomData, AtomIdent, Mp4File};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, ItemValue, TagItem};
use rustix::fd::AsFd;
use rustix::fs::{Mode, OFlags, openat};

use crate::domain::media::{Media, MediaCache, PreferredLyrics};
use crate::domain::organization::AlbumTags;

use super::discovery::ReadChanged;
use super::filesystem::{FileIdentity, PinnedDirectory, open_parent};
pub(super) use super::monitor::paired_lyrics as preferred_lyrics;

pub(crate) const MUSIC_EXTENSIONS: [&str; 7] = ["mp3", "flac", "m4a", "ogg", "oga", "opus", "wav"];

fn supported_types(path: &Path) -> &'static [FileType] {
    match music_extension(path) {
        Some("mp3") => &[FileType::Mpeg],
        Some("flac") => &[FileType::Flac],
        Some("m4a") => &[FileType::Mp4],
        Some("ogg" | "oga") => &[FileType::Vorbis, FileType::Opus, FileType::Speex],
        Some("opus") => &[FileType::Opus],
        Some("wav") => &[FileType::Wav],
        _ => &[],
    }
}

pub(crate) fn is_music(path: &Path) -> bool {
    music_extension(path).is_some()
}

pub(super) fn music_extension(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?;
    MUSIC_EXTENSIONS
        .into_iter()
        .find(|supported| extension.eq_ignore_ascii_case(supported))
}

pub(crate) fn open_regular_file(directory: impl AsFd, name: &str) -> Result<File> {
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = File::from(openat(directory, name, flags, Mode::empty())?);
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    Ok(file)
}

/// Read existing metadata on a blocking worker.
pub fn read(root: &Path, path: &str) -> Result<Media> {
    read_with_identity(root, path).map(|(media, _)| media)
}

pub fn read_with_identity(root: &Path, path: &str) -> Result<(Media, FileIdentity)> {
    let (parent, name) = open_parent(root, path)?;
    let file =
        open_regular_file(&parent, name).with_context(|| format!("open music file {path:?}"))?;
    let lyrics = preferred_lyrics(&parent, name)?;
    let result = read_opened(&file, path, lyrics.clone());
    ensure!(lyrics == preferred_lyrics(&parent, name)?, ReadChanged);
    result
}

/// Read the display metadata and release evidence from the same open audio file.
pub fn read_albums(root: &Path, path: &str) -> Result<(Media, FileIdentity, AlbumTags)> {
    let (media, identity) = read_with_identity(root, path)?;
    let albums = media
        .cache
        .as_ref()
        .context("missing album metadata")?
        .albums
        .clone();
    Ok((media, identity, albums))
}

pub(super) fn read_opened(
    file: &File,
    path: &str,
    lyrics: Option<PreferredLyrics>,
) -> Result<(Media, FileIdentity)> {
    let identity = FileIdentity::from_file(file)?;
    let changed = tagging::change_time(file)?;
    let read = parse_snapshot(file, path, ParseOptions::new().read_properties(false))
        .map(|(tagged, albums)| media_with_cache(&tagged, albums, changed, path, lyrics));
    ensure!(
        identity == FileIdentity::from_file(file)? && changed == tagging::change_time(file)?,
        ReadChanged
    );
    Ok((read?, identity))
}

pub(super) fn parse_snapshot(
    file: &File,
    path: &str,
    options: ParseOptions,
) -> Result<(TaggedFile, AlbumTags)> {
    let supported = supported_types(Path::new(path));
    ensure!(
        !supported.is_empty(),
        "unsupported music extension in {path:?}"
    );
    let mut reader = BufReader::new(file);
    reader.rewind()?;
    let probe = Probe::new(reader)
        .options(options)
        .guess_file_type()
        .with_context(|| format!("identify music file {path:?}"))?;
    ensure!(
        probe
            .file_type()
            .is_some_and(|kind| supported.contains(&kind)),
        "unrecognized or unexpected audio container in {path:?}"
    );
    if probe.file_type() == Some(FileType::Mp4) {
        // The generic MP4 conversion drops all but the first data atom per key.
        let mp4 = Mp4File::read_from(&mut probe.into_inner(), options)
            .with_context(|| format!("read tags in {path:?}"))?;
        let albums = mp4.ilst().map(albums::mp4_tags).unwrap_or_default();
        Ok((mp4_snapshot(mp4), albums))
    } else {
        let mut tagged = probe
            .read()
            .with_context(|| format!("read tags in {path:?}"))?;
        tagging::restore_uslt(file, &mut tagged)?;
        let albums = albums::generic_tags(&tagged);
        Ok((tagged, albums))
    }
}

/// Count individually removable empty tags, including those alongside usable lyrics.
/// The caller supplies a locked, checked file.
pub(crate) fn embedded_lyric_evidence(file: &File, path: &str) -> Result<(usize, bool)> {
    let options = ParseOptions::new()
        .read_properties(false)
        .read_cover_art(false);
    let (tagged, _) = parse_snapshot(file, path, options)?;
    let lyrics = tagging::EmbeddedLyrics::read(&tagged);
    let (removable, opaque_comments) = tagging::removable_lyric_evidence(file, tagged.file_type())?;
    Ok((
        removable,
        lyrics.unknown() || opaque_comments || lyrics.empty_count() > removable,
    ))
}

fn mp4_snapshot(mut file: Mp4File) -> TaggedFile {
    let lyrics = AtomIdent::Fourcc(*b"\xa9lyr");
    let entries = file
        .ilst_mut()
        .into_iter()
        .flat_map(|ilst| ilst.remove(&lyrics))
        .flat_map(|atom| atom.into_data())
        .collect::<Vec<_>>();
    let mut tagged = TaggedFile::from(file);
    if let Some(tag) = tagged.primary_tag_mut() {
        for entry in entries {
            let value = match entry {
                AtomData::UTF8(text) | AtomData::UTF16(text) => ItemValue::Text(text),
                _ => ItemValue::Binary(Vec::new()),
            };
            tag.push_unchecked(TagItem::new(ItemKey::Lyrics, value));
        }
    }
    tagged
}

pub(super) fn media_with_cache(
    tagged: &TaggedFile,
    albums: AlbumTags,
    changed: (i64, i64),
    path: &str,
    lyrics: Option<PreferredLyrics>,
) -> Media {
    let embedded = tagging::EmbeddedLyrics::read(tagged);
    let mut media = snapshot(tagged, lyrics.as_ref(), &embedded);
    if let Some(extension) = music_extension(Path::new(path)) {
        media.cache = Some(Box::new(MediaCache::new(
            albums,
            changed,
            tagging::embedded_fields(tagged, &embedded),
            extension,
            lyrics,
        )));
    }
    media
}

fn media_snapshot(tagged: &TaggedFile, sidecar_bytes: Option<u64>) -> Media {
    let embedded = tagging::EmbeddedLyrics::read(tagged);
    build_media(
        tagged,
        embedded.bytes() + sidecar_bytes.unwrap_or_default(),
        embedded.unknown(),
    )
}

fn snapshot(
    tagged: &TaggedFile,
    lyrics: Option<&PreferredLyrics>,
    embedded: &tagging::EmbeddedLyrics<'_>,
) -> Media {
    build_media(
        tagged,
        embedded.bytes() + lyrics.map_or(0, |entry| entry.size),
        embedded.unknown() || lyrics.is_some_and(|entry| entry.lyrics_unknown),
    )
}

fn build_media(tagged: &TaggedFile, lyrics_bytes: u64, lyrics_unknown: bool) -> Media {
    let primary = tagged.primary_tag();
    let tags = primary.into_iter().chain(
        tagged
            .tags()
            .iter()
            .filter(|tag| primary.is_none_or(|primary| !std::ptr::eq(*tag, primary))),
    );

    Media {
        title: tags
            .clone()
            .find_map(|tag| tag.title().map(|value| value.into_owned())),
        artist: tags
            .clone()
            .find_map(|tag| tag.artist().map(|value| value.into_owned())),
        album: tags
            .clone()
            .find_map(|tag| tag.album().map(|value| value.into_owned())),
        album_artist: tags
            .clone()
            .find_map(|tag| tag.get_string(ItemKey::AlbumArtist).map(str::to_owned)),
        date: tags.clone().find_map(|tag| {
            [ItemKey::RecordingDate, ItemKey::ReleaseDate, ItemKey::Year]
                .into_iter()
                .find_map(|key| tag.get_string(key))
                .map(str::to_owned)
        }),
        disc: tags.clone().find_map(Accessor::disk),
        track: tags.clone().find_map(Accessor::track),
        has_cover: tags.clone().any(|tag| !tag.pictures().is_empty()),
        lyrics_bytes: (lyrics_bytes > 0).then_some(lyrics_bytes),
        lyrics_unknown,
        cache: None,
    }
}

fn media_with_sidecars(
    tagged: &TaggedFile,
    directory: &PinnedDirectory,
    name: &str,
) -> Result<Media> {
    let lyrics = preferred_lyrics(directory, name)?;
    Ok(snapshot(
        tagged,
        lyrics.as_ref(),
        &tagging::EmbeddedLyrics::read(tagged),
    ))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use lofty::config::WriteOptions;
    use lofty::picture::{MimeType, Picture, PictureType};
    use lofty::tag::{Tag, TagExt, TagType};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    pub(in crate::infrastructure) fn write_wav(path: &Path) -> Result<()> {
        let audio = [0; 160];
        let mut wave = b"RIFF".to_vec();
        wave.extend((36_u32 + audio.len() as u32).to_le_bytes());
        wave.extend(b"WAVEfmt ");
        wave.extend(16_u32.to_le_bytes());
        wave.extend(1_u16.to_le_bytes()); // PCM format
        wave.extend(1_u16.to_le_bytes()); // Mono
        wave.extend(8000_u32.to_le_bytes());
        wave.extend(16000_u32.to_le_bytes());
        wave.extend(2_u16.to_le_bytes()); // Block alignment
        wave.extend(16_u16.to_le_bytes());
        wave.extend(b"data");
        wave.extend((audio.len() as u32).to_le_bytes());
        wave.extend(audio);
        fs::write(path, wave)?;
        Ok(())
    }

    #[test]
    fn reads_tags_cover_and_lyric_sizes() -> Result<()> {
        use crate::domain::tagging::TagField;
        use utoipa::PartialSchema;

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let sound = root.join("song.WAV");
        write_wav(&sound)?;
        let mut untagged = read(&root, "song.WAV")?;
        assert!(untagged.cache.take().unwrap().present.is_empty());
        assert_eq!(untagged, Media::default());

        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Title".into());
        tag.set_artist("Artist".into());
        tag.set_album("Album".into());
        tag.set_track(7);
        let embedded_lyrics = "歌詞";
        tag.insert_text(ItemKey::UnsyncLyrics, embedded_lyrics.into());
        // A 1×1 binary PPM image embedded in an APIC frame.
        tag.push_picture(
            Picture::unchecked(b"P6\n1 1\n255\n\xff\0\0".to_vec())
                .mime_type(MimeType::from_str("image/x-portable-pixmap"))
                .pic_type(PictureType::CoverFront)
                .build(),
        );
        tag.save_to_path(&sound, WriteOptions::default())?;
        let lrc = b"[00:00.00]Line";
        fs::write(root.join("song.LRC"), lrc)?;
        let mut media = read(&root, "song.WAV")?;
        let json = serde_json::to_value(&media)?;
        assert!(json.get("cache").is_none());
        let schema = serde_json::to_value(Media::schema())?;
        assert!(schema["properties"].get("cache").is_none());
        let cache = media.cache.take().unwrap();
        let encoded = serde_json::to_value(cache.as_ref())?;
        assert_eq!(
            serde_json::from_value::<MediaCache>(encoded.clone())?,
            *cache
        );
        let mut with_cache = json;
        with_cache["cache"] = encoded;
        assert_eq!(serde_json::from_value::<Media>(with_cache)?, media);
        assert_eq!(
            cache.present,
            [
                TagField::Title,
                TagField::Artist,
                TagField::Album,
                TagField::Track,
                TagField::Lyrics,
                TagField::Artwork
            ]
        );
        assert_eq!(
            media,
            Media {
                title: Some("Title".into()),
                artist: Some("Artist".into()),
                album: Some("Album".into()),
                track: Some(7),
                has_cover: true,
                lyrics_bytes: Some((embedded_lyrics.len() + lrc.len()) as u64),
                ..Media::default()
            }
        );
        Ok(())
    }

    #[test]
    fn rejects_symlink_paths_and_invalid_media() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("album"))?;
        write_wav(&root.join("album/song.wav"))?;
        symlink("album", root.join("alias"))?;
        symlink("album/song.wav", root.join("link.wav"))?;
        fs::copy(root.join("album/song.wav"), root.join("mislabeled.mp3"))?;
        fs::write(root.join("invalid.flac"), b"bad audio")?;
        fs::write(root.join("lyric.txt"), b"outside sidecar")?;
        symlink("../lyric.txt", root.join("album/song.lrc"))?;
        for path in [
            "link.wav",
            "alias/song.wav",
            "mislabeled.mp3",
            "invalid.flac",
            "../song.wav",
            "lyric.txt",
        ] {
            assert!(read(&root, path).is_err(), "{path}");
        }
        assert_eq!(read(&root, "album/song.wav")?.lyrics_bytes, None);
        Ok(())
    }

    #[test]
    #[ignore = "requires ffmpeg with MP3, AAC, Vorbis and Opus encoders"]
    fn reads_locally_generated_container_fixtures() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        for (extension, encoder) in [
            ("mp3", "libmp3lame"),
            ("flac", "flac"),
            ("m4a", "aac"),
            ("ogg", "vorbis"),
            ("oga", "vorbis"),
            ("opus", "libopus"),
            ("wav", "pcm_s16le"),
        ] {
            let name = format!("music.{extension}");
            let output = Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=0.2",
                    "-strict",
                    "experimental",
                    "-ac",
                    "2",
                    "-c:a",
                    encoder,
                    "-metadata",
                    "title=Fixture Title",
                    "-metadata",
                    "artist=Fixture Artist",
                    "-metadata",
                    "album=Fixture Album",
                    "-metadata",
                    "track=3/9",
                ])
                .arg(root.join(&name))
                .output()?;
            assert!(
                output.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let media = read(&root, &name)?;
            assert_eq!(media.title.as_deref(), Some("Fixture Title"), "{name}");
            assert_eq!(media.artist.as_deref(), Some("Fixture Artist"), "{name}");
            assert_eq!(media.album.as_deref(), Some("Fixture Album"), "{name}");
            // FFmpeg's WAV muxer omits the track field. The ID3-in-WAV test
            // above covers track extraction for that container.
            let track = (extension != "wav").then_some(3);
            assert_eq!(media.track, track, "{name}");
            assert!(!media.has_cover, "{name}");
            assert_eq!(media.lyrics_bytes, None, "{name}");
        }
        Ok(())
    }
}
