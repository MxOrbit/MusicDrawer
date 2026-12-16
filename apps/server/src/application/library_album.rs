use std::{
    collections::{BTreeMap, HashMap},
    slice,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{
    Application,
    album_planning::{NamingEvidence, evidence},
};
use crate::{
    domain::{
        inventory::FileRecord,
        organization::{
            AlbumTags, ArchiveReleaseTrack, ReleaseIdentity, album_root_for, archive_album,
            music_releases,
        },
    },
    infrastructure::storage::AlbumDirectory,
};

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub(crate) struct LibraryAlbum {
    pub(crate) title: String,
    pub(crate) artist: Option<String>,
    /// Album directory relative to the music root.
    pub(crate) directory: String,
    /// Current inventory records in disc, track and path order.
    pub(crate) tracks: Vec<FileRecord>,
    /// Album-specific positions keyed by inventory file ID.
    positions: BTreeMap<String, LibraryTrackPosition>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
struct LibraryTrackPosition {
    #[schema(required = true)]
    disc: Option<u32>,
    #[schema(required = true)]
    track: Option<u32>,
}

impl LibraryTrackPosition {
    fn order(self) -> (u32, u32) {
        (
            self.disc.unwrap_or(u32::MAX),
            self.track.unwrap_or(u32::MAX),
        )
    }
}

struct Registration {
    row: AlbumDirectory,
    naming: Option<NamingEvidence>,
}

impl Registration {
    fn track<'a>(&self, releases: &'a [ArchiveReleaseTrack]) -> Option<&'a ArchiveReleaseTrack> {
        let candidates = releases.iter().filter(|track| {
            track.release().usable()
                && self.naming.as_ref().is_none_or(|naming| {
                    track.release().normalized_title() == naming.release.normalized_title()
                })
        });
        if let Some(exact) = candidates
            .clone()
            .find(|track| track.release().matches_key(&self.row.release_key))
        {
            return Some(exact);
        }
        let naming = self.naming.as_ref()?;
        let mut compatible =
            candidates.filter(|track| naming.release.same_release(track.release()));
        let first = compatible.next()?;
        compatible.next().is_none().then_some(first)
    }
}

fn track_releases(record: &FileRecord, native: Option<AlbumTags>) -> Vec<ArchiveReleaseTrack> {
    let Some(media) = &record.media else {
        return Vec::new();
    };
    let tags = native.unwrap_or_else(|| AlbumTags {
        albums: media.album.iter().cloned().collect(),
        album_artists: media.album_artist.iter().cloned().collect(),
        track_artists: media.artist.iter().cloned().collect(),
        dates: media.date.iter().cloned().collect(),
        discs: vec![media.disc],
        tracks: vec![media.track],
        ..Default::default()
    });
    music_releases(&tags).unwrap_or_default()
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn same_release(left: &ReleaseIdentity, right: &ReleaseIdentity) -> bool {
    left.normalized_title() == right.normalized_title()
        && (left.same_release(right) || left.key() == right.key())
}

fn position(directory: &str, path: &str, track: &ArchiveReleaseTrack) -> LibraryTrackPosition {
    let disc = track.disc().filter(|number| *number > 0).or_else(|| {
        let folder = parent(path);
        if folder == directory || album_root_for(path) != directory {
            return None;
        }
        folder
            .rsplit('/')
            .next()?
            .trim_start_matches(|ch: char| !ch.is_ascii_digit())
            .parse()
            .ok()
            .filter(|number| *number > 0)
    });
    LibraryTrackPosition {
        disc,
        track: track.track().filter(|number| *number > 0),
    }
}

impl Application {
    async fn library_album_registration(&self, path: &str) -> Result<Option<Registration>> {
        let Some(row) = self.music_registration(path).await? else {
            return Ok(None);
        };
        let naming = evidence(&row)?;
        Ok(Some(Registration { row, naming }))
    }

    pub(crate) async fn library_album(&self, track_id: &str) -> Result<Option<LibraryAlbum>> {
        let root = self.inventory_root_key()?;
        let Some((anchor, tags)) = self.store.inventory_album_track(root, track_id).await? else {
            return Ok(None);
        };
        let releases = track_releases(&anchor, tags);
        let Some(primary) = releases.first() else {
            return Ok(None);
        };
        let registered = self.library_album_registration(&anchor.path).await?;
        let registered = registered
            .as_ref()
            .and_then(|entry| Some((entry, entry.track(&releases)?)));
        let (mut directory, reference, naming) = match registered {
            Some((entry, track)) => (entry.row.directory.clone(), track, entry.naming.as_ref()),
            None => (album_root_for(&anchor.path), primary, None),
        };
        // A root-level disc name has no containing album directory to identify
        // sibling discs. Restrict it to its own directory.
        if directory.is_empty() {
            directory = parent(&anchor.path).to_owned();
        }
        let no_discs = Default::default();
        let discs = naming.map_or(&no_discs, |naming| &naming.discs);
        let mut members = Vec::new();
        if directory.is_empty() {
            members.push((anchor, reference.clone()));
        } else {
            let rows = self
                .store
                .inventory_album_tracks(root, &directory, discs)
                .await?;
            if !rows.iter().any(|(record, _)| {
                record.id == anchor.id
                    && record.path == anchor.path
                    && record.revision == anchor.revision
            }) {
                return Ok(None);
            }
            let mut registrations = HashMap::new();
            for (record, tags) in rows {
                let folder = parent(&record.path);
                let conventional = folder == directory || album_root_for(&record.path) == directory;
                if !conventional
                    && !folder
                        .strip_prefix(&directory)
                        .and_then(|path| path.strip_prefix('/'))
                        .is_some_and(|disc| discs.contains(disc))
                {
                    continue;
                }
                let releases = track_releases(&record, tags);
                let selected = registered
                    .and_then(|(entry, _)| entry.track(&releases))
                    .or_else(|| conventional.then(|| releases.first()).flatten());
                let Some(track) = selected else {
                    continue;
                };
                if folder != directory && folder != parent(&anchor.path) {
                    // A nested registration can establish an independent
                    // physical copy even when the directory looks like a disc.
                    if !registrations.contains_key(folder) {
                        let entry = self.library_album_registration(&record.path).await?;
                        registrations.insert(folder.to_owned(), entry);
                    }
                    if registrations[folder].as_ref().is_some_and(|entry| {
                        entry.row.directory != directory && entry.track(&releases).is_some()
                    }) {
                        continue;
                    }
                }
                members.push((record, track.clone()));
            }
        }

        let (mut members, other): (Vec<_>, Vec<_>) = members
            .into_iter()
            .partition(|(_, track)| same_release(reference.release(), track.release()));
        let release_key = reference.release().key();
        // A sparse tag can be compatible with several mutually exclusive
        // releases. Keep only exact matches when the candidates disagree.
        if !ReleaseIdentity::compatible_set(members.iter().map(|(_, track)| track.release())) {
            members.retain(|(_, track)| track.release().key() == release_key);
        } else {
            members.retain(|(_, track)| {
                track.release().key() == release_key
                    || !other
                        .iter()
                        .any(|(_, peer)| same_release(track.release(), peer.release()))
            });
        }
        let positions = members
            .iter()
            .map(|(record, track)| (record.id.clone(), position(&directory, &record.path, track)))
            .collect::<BTreeMap<_, _>>();
        members.sort_by(|(left, _), (right, _)| {
            positions[&left.id]
                .order()
                .cmp(&positions[&right.id].order())
                .then_with(|| left.path.cmp(&right.path))
        });
        let (tracks, releases): (Vec<_>, Vec<_>) = members.into_iter().unzip();
        let Ok(album) =
            archive_album(&releases).or_else(|_| archive_album(slice::from_ref(reference)))
        else {
            return Ok(None);
        };
        Ok(Some(LibraryAlbum {
            title: album.title.to_owned(),
            artist: album.artist.map(str::to_owned),
            directory,
            tracks,
            positions,
        }))
    }
}

#[cfg(test)]
mod tests;
