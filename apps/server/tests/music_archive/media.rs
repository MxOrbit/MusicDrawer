use std::{fs, os::unix::fs::MetadataExt, path::Path};

use anyhow::{Context, Result};
use lofty::{
    config::WriteOptions,
    id3::v2::Id3v2Tag,
    prelude::{Accessor, TagExt},
    tag::{ItemKey, Tag, TagType},
};

use super::fixture::Library;

pub const FIRST: &str = "10000000-0000-4000-8000-000000000001";
pub const SECOND: &str = "10000000-0000-4000-8000-000000000002";

pub struct Original {
    inode: u64,
    bytes: Vec<u8>,
}

impl Original {
    pub(super) fn read(path: &Path) -> Result<Self> {
        Ok(Self {
            inode: fs::metadata(path)?.ino(),
            bytes: fs::read(path)?,
        })
    }

    pub fn check(&self, library: &Library, path: &str) -> Result<()> {
        let target = library.root.join(path);
        let metadata = fs::symlink_metadata(&target).with_context(|| format!("missing {path}"))?;
        assert!(metadata.is_file(), "{path}");
        assert_eq!(metadata.ino(), self.inode, "{path}");
        assert!(fs::read(target)? == self.bytes, "bytes changed at {path}");
        Ok(())
    }
}

pub struct Song<'a> {
    pub title: Option<&'a str>,
    pub artist: Option<&'a str>,
    pub album: Option<&'a str>,
    pub album_artist: Option<&'a str>,
    pub release: Option<&'a str>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub total: Option<u32>,
    pub recording_date: Option<&'a str>,
}

impl<'a> Song<'a> {
    pub fn loose(title: &'a str) -> Self {
        Self {
            title: Some(title),
            artist: Some("Singer"),
            album: None,
            album_artist: None,
            release: None,
            track: None,
            disc: None,
            total: None,
            recording_date: None,
        }
    }

    pub fn album(album: &'a str, title: &'a str) -> Self {
        Self {
            album: Some(album),
            album_artist: Some("Band"),
            ..Self::loose(title)
        }
    }

    pub fn write(&self, library: &Library, relative: &str) -> Result<Original> {
        let path = library.root.join(relative);
        fs::create_dir_all(path.parent().context("song parent")?)?;
        let kind = match path.extension().and_then(|ext| ext.to_str()) {
            Some("flac") => {
                fs::write(&path, FLAC)?;
                TagType::VorbisComments
            }
            Some("mp3") => {
                let mut frame = [0u8; 104];
                frame[..28].copy_from_slice(&[
                    0xff, 0xfb, 0x10, 0xc4, 0, 3, 0xc0, 0, 1, 0xa4, 0, 0, 0, 0x20, 0, 0, 0x34,
                    0x80, 0, 0, 4, b'L', b'A', b'M', b'E', b'4', b'.', b'1',
                ]);
                fs::write(&path, frame.repeat(10))?;
                TagType::Id3v2
            }
            Some("wav") => {
                library.wav(relative, self.title)?;
                TagType::Id3v2
            }
            _ => anyhow::bail!("unsupported fixture {relative}"),
        };
        let mut tags = Tag::new(kind);
        for (key, value) in [
            (ItemKey::TrackTitle, self.title),
            (ItemKey::TrackArtist, self.artist),
            (ItemKey::AlbumTitle, self.album),
            (ItemKey::AlbumArtist, self.album_artist),
            (ItemKey::RecordingDate, self.recording_date),
        ] {
            if let Some(text) = value {
                assert!(tags.insert_text(key, text.into()), "{relative}");
            }
        }
        if let Some(track) = self.track {
            tags.set_track(track);
        }
        if let Some(number) = self.disc {
            tags.set_disk(number);
        }
        if let Some(total) = self.total {
            tags.set_disk_total(total);
        }
        if kind == TagType::Id3v2 {
            let mut native = Id3v2Tag::from(tags);
            if let Some(id) = self.release {
                native.insert_user_text("MusicBrainz Album Id".into(), id.into());
            }
            native.save_to_path(&path, WriteOptions::default())?;
        } else {
            if let Some(id) = self.release {
                assert!(tags.insert_text(ItemKey::MusicBrainzReleaseId, id.into()));
            }
            tags.save_to_path(&path, WriteOptions::default())?;
        }
        Original::read(&path)
    }
}

const FLAC: &[u8] = b"fLaC\x00\x00\x00\x22\x00\x50\x00\x50\x00\x00\x00\x00\x00\xb5\
    \x01\xf4\x00\xf0\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\
    \x00\x00\x00\x00\x84\x00\x00\x0e\x06\x00\x00\x00ffmpeg\x00\x00\x00\x00\
    \xff\xf8\x64\x08\x00\x4f\x09\x00\x00\x00\x7c\xa7";
