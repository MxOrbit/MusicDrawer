use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

use tokio::sync::Mutex;

use super::{Input, MusicNaming};
use crate::domain::organization::{MusicArchiveOptions, ReleaseIdentity};

pub(super) struct Edition {
    pub members: Vec<(String, Arc<Input>)>,
    pub container: Option<String>,
    pub writer: Mutex<()>,
    pub naming: std::sync::OnceLock<MusicNaming>,
}

#[derive(Clone)]
pub(super) enum Assignment {
    Album(Arc<Edition>),
    Ambiguous,
}

type Members = Vec<(String, Arc<Input>)>;

fn assign(result: &mut HashMap<String, Assignment>, members: Members, container: Option<String>) {
    let edition = Arc::new(Edition {
        members,
        container,
        writer: Mutex::default(),
        naming: std::sync::OnceLock::new(),
    });
    for (original, _) in &edition.members {
        result.insert(original.clone(), Assignment::Album(edition.clone()));
    }
}

// A directory containing several editions is a source of loose tracks, not
// evidence that a particular existing set owns them. A CD subfolder belongs
// to the same physical container as its siblings.
fn independent(
    result: &mut HashMap<String, Assignment>,
    members: Members,
    mixed: &BTreeSet<String>,
    source: &str,
) {
    let mut containers = BTreeMap::<String, Members>::new();
    let mut loose = Vec::new();
    for (original, input) in members {
        if !input.registered && (input.album == source || mixed.contains(&input.album)) {
            loose.push((original, input));
        } else {
            containers
                .entry(input.album.clone())
                .or_default()
                .push((original, input));
        }
    }
    if !loose.is_empty() {
        if containers.is_empty() {
            assign(result, loose, Some(source.to_owned()));
        } else {
            for (original, _) in loose {
                result.insert(original, Assignment::Ambiguous);
            }
        }
    }
    for (directory, members) in containers {
        assign(result, members, Some(directory));
    }
}

#[derive(Default)]
struct Bucket {
    evidence: Vec<ReleaseIdentity>,
    members: Members,
}

impl Bucket {
    fn accepts(&self, candidate: &ReleaseIdentity) -> bool {
        ReleaseIdentity::compatible_set(self.evidence.iter().chain([candidate]))
    }
}

pub(super) fn group(
    inputs: &BTreeMap<String, Arc<Input>>,
    source: &str,
    options: &MusicArchiveOptions,
) -> HashMap<String, Assignment> {
    let mut result = HashMap::new();
    let Some(rule) = &options.albums else {
        return result;
    };
    if rule.destination.is_none() {
        return result;
    }
    let mut by_id = HashMap::<String, usize>::new();
    let mut by_title = HashMap::<String, BTreeSet<usize>>::new();
    let mut buckets = Vec::<Bucket>::new();
    let mut first = HashMap::new();
    let mut mixed = BTreeSet::new();
    let mut candidates = Vec::new();
    for (original, input) in inputs {
        let Some(release) = &input.release else {
            mixed.insert(input.album.clone());
            continue;
        };
        // Establish strong groups first so an underspecified track cannot
        // bridge an ordinary and deluxe issue sharing a name.
        let key = release.key();
        let rank = if key.starts_with("mb:") {
            0
        } else if release.naming_artist().is_some() && release.date().is_some() {
            1
        } else {
            2
        };
        candidates.push((rank, key, original, input, release));
    }
    candidates.sort_by_key(|(rank, ..)| *rank);
    for (rank, key, original, input, release) in candidates {
        let title = release.normalized_title();
        let existing = if rank == 0 {
            by_id.get(&key).copied()
        } else {
            let mut compatible = by_title
                .get(&title)
                .into_iter()
                .flatten()
                .copied()
                .filter(|&index| buckets[index].accepts(release));
            let candidate = compatible.next();
            if compatible.next().is_some() {
                result.insert(original.clone(), Assignment::Ambiguous);
                mixed.insert(input.album.clone());
                continue;
            }
            candidate
        };
        let index = existing.unwrap_or_else(|| {
            buckets.push(Bucket::default());
            buckets.len() - 1
        });
        if rank == 0 {
            by_id.insert(key, index);
        }
        by_title.entry(title).or_default().insert(index);
        if *first.entry(&input.album).or_insert(index) != index {
            mixed.insert(input.album.clone());
        }
        let bucket = &mut buckets[index];
        if !bucket.evidence.contains(release) {
            bucket.evidence.push(release.clone());
        }
        bucket.members.push((original.clone(), input.clone()));
    }
    for bucket in buckets {
        if rule.merge_albums {
            assign(&mut result, bucket.members, None);
        } else {
            independent(&mut result, bucket.members, &mixed, source);
        }
    }
    result
}
