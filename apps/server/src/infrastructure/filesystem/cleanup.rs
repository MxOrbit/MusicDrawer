use rustix::fs::Stat;

use super::activity::EntryStamp;

pub(crate) fn stamp(stat: &Stat) -> String {
    let bytes = serde_json::to_vec(&EntryStamp::of(stat)).expect("file stamps are serializable");
    blake3::hash(&bytes).to_hex().to_string()
}
