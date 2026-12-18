use rustix::fs::{FileType, Stat};
use serde::{Deserialize, Serialize};

use crate::{
    domain::{cleanup::CleanupFindingKind, inventory::FileVersion},
    infrastructure::{
        filesystem::{DirectoryId, cleanup::stamp},
        storage::ManagedLink,
    },
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(in crate::application::cleanup) struct EntryIdentity {
    device: u64,
    inode: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    #[cfg(target_vendor = "apple")]
    birth: (i64, i64),
}

impl EntryIdentity {
    pub(in crate::application::cleanup) fn same_inode(&self, other: &Self) -> bool {
        self.inode_key() == other.inode_key()
    }

    pub(in crate::application::cleanup) fn inode_key(&self) -> (u64, u64) {
        (self.device, self.inode)
    }

    #[allow(clippy::unnecessary_cast)] // Stat widths vary by platform.
    pub(in crate::application::cleanup) fn of(stat: &Stat) -> Self {
        Self {
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
            mode: stat.st_mode as u32,
            uid: stat.st_uid as u32,
            gid: stat.st_gid as u32,
            #[cfg(target_vendor = "apple")]
            birth: (stat.st_birthtime, stat.st_birthtime_nsec),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(in crate::application::cleanup) struct ScanProof {
    pub version: EntryVersion,
    pub parents: Vec<DirectoryId>,
    pub link_finding: Option<CleanupFindingKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ancestor_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<CleanupDependency>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory: Option<FileVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_lyrics: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_alias: Option<ManagedLink>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(in crate::application::cleanup) struct CleanupDependency {
    pub path: String,
    pub stamp: String,
}

impl ScanProof {
    pub(in crate::application::cleanup) fn capture(stat: &Stat, parents: &[DirectoryId]) -> Self {
        Self {
            version: EntryVersion::of(stat),
            parents: parents.to_vec(),
            link_finding: None,
            ancestor_digest: None,
            dependencies: Vec::new(),
            inventory: None,
            library_lyrics: None,
            library_alias: None,
        }
    }

    pub(in crate::application::cleanup) fn encode(&self) -> String {
        let mut encoded = self.version.exact.clone();
        encoded.push(':');
        encoded.push_str(&serde_json::to_string(self).expect("serializable cleanup stamp"));
        encoded
    }

    pub(in crate::application::cleanup) fn decode(encoded: &str) -> Option<Self> {
        let (exact, fields) = encoded.split_once(':')?;
        let proof: Self = serde_json::from_str(fields).ok()?;
        (proof.version.exact == exact).then_some(proof)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(in crate::application::cleanup) struct EntryVersion {
    pub exact: String,
    pub identity: EntryIdentity,
    pub links: u64,
    pub changed_at: i64,
    size: i64,
    modified: (i64, i64),
}

impl EntryVersion {
    #[allow(clippy::unnecessary_cast)] // Stat widths vary by platform.
    pub(in crate::application::cleanup) fn of(stat: &Stat) -> Self {
        Self {
            exact: stamp(stat),
            identity: EntryIdentity::of(stat),
            links: stat.st_nlink as u64,
            changed_at: {
                let (seconds, nanos) = (stat.st_mtime as i64, stat.st_mtime_nsec as i64)
                    .max((stat.st_ctime as i64, stat.st_ctime_nsec as i64));
                seconds
                    .saturating_mul(1000)
                    .saturating_add(nanos / 1_000_000)
            },
            size: stat.st_size as i64,
            modified: (stat.st_mtime as i64, stat.st_mtime_nsec as i64),
        }
    }

    // A rename can advance ctime; a verified unlink can also lower nlink.
    pub(in crate::application::cleanup) fn matches(&self, current: &Stat, links: u64) -> bool {
        let current = Self::of(current);
        self.matches_metadata(&current, links) && self.size == current.size
    }

    pub(in crate::application::cleanup) fn matches_after_rename(&self, current: &Stat) -> bool {
        let directory = FileType::from_raw_mode(current.st_mode) == FileType::Directory;
        let current = Self::of(current);
        // XFS can resize a shortform directory when its new parent needs a wider inode number.
        self.matches_metadata(&current, self.links) && (directory || self.size == current.size)
    }

    fn matches_metadata(&self, current: &Self, links: u64) -> bool {
        self.identity == current.identity
            && self.modified == current.modified
            && links == current.links
    }
}

pub(in crate::application::cleanup) fn exact_stamp(encoded: &str) -> &str {
    encoded.split_once(':').map_or(encoded, |(exact, _)| exact)
}
