use std::path::Path;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES, relative_component, release::ReleaseIdentity};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseMode {
    #[default]
    First,
    Link,
    Copy,
}

/// Ordered embedded values from a single tag format, before correlating releases.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumTags {
    pub(crate) albums: Vec<String>,
    pub(crate) release_ids: Vec<String>,
    pub(crate) album_artists: Vec<String>,
    pub(crate) track_artists: Vec<String>,
    pub(crate) dates: Vec<String>,
    /// Explicit release dates from a tag that has been checked.
    #[serde(default)]
    pub(crate) release_dates: Option<Vec<String>>,
    pub(crate) discs: Vec<Option<u32>>,
    #[serde(default)]
    pub(crate) disc_totals: Vec<Option<u32>>,
    pub(crate) tracks: Vec<Option<u32>>,
    pub(crate) compilation: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AlbumPlacement {
    pub path: String,
    /// Key for looking up a release folder. A user-chosen folder has no release key.
    pub release_key: Option<String>,
    pub release: Option<ReleaseIdentity>,
}

pub(super) fn valid_directory(directory: &str) -> bool {
    directory.len() < MAX_PATH_BYTES
        && (directory.is_empty() || directory.split('/').all(relative_component))
}

pub(super) fn join(directory: &str, component: &str) -> String {
    if directory.is_empty() {
        component.to_owned()
    } else {
        format!("{directory}/{component}")
    }
}

pub(super) fn placement(
    directory: &str,
    name: &str,
    release: Option<ReleaseIdentity>,
) -> Option<AlbumPlacement> {
    let extension = Path::new(name).extension()?.to_str()?;
    let lyric_name_bytes = name.len() - extension.len() + 3;
    if !relative_component(name)
        || crate::domain::music_unit::is_lyric(name)
        || lyric_name_bytes > MAX_COMPONENT_BYTES
    {
        return None;
    }
    let path = join(directory, name);
    if path.len() - name.len() + name.len().max(lyric_name_bytes) > MAX_PATH_BYTES {
        return None;
    }
    let release_key = release.as_ref().map(ReleaseIdentity::key);
    Some(AlbumPlacement {
        path,
        release_key,
        release,
    })
}
