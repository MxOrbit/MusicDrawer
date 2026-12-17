mod date;
mod naming;
mod retry;

use anyhow::Result;
use tokio::task::spawn_blocking;

use super::{Application, queue, root_key};
use crate::{
    domain::{diagnostics::SourceLookup, jobs::Job, media::Media},
    infrastructure::{discovery, filesystem::FileIdentity},
};

pub(super) use naming::{MusicNaming, NamingMember};
pub(super) use retry::{AlbumLookupWait, plan_album_lookups};

struct Member {
    path: String,
    identity: FileIdentity,
    media: Media,
    version: Option<MemberVersion>,
}

#[derive(Clone)]
struct MemberVersion {
    physical_identity: String,
    version: String,
    changed: (i64, i64),
}

impl Member {
    async fn changed_source(app: &Application, members: &[Self]) -> Result<Option<String>> {
        let proof: Vec<_> = members
            .iter()
            .map(|member| {
                (
                    member.path.clone(),
                    member.identity.clone(),
                    member.version.clone(),
                )
            })
            .collect();
        let root = app.root.clone();
        Ok(spawn_blocking(move || {
            proof.into_iter().find_map(|(path, identity, version)| {
                let current = version.is_some_and(|version| {
                    discovery::observe_file(&root, &path, &identity).is_ok_and(|seen| {
                        seen.identity == version.physical_identity
                            && seen.version == version.version
                            && seen.changed == version.changed
                    })
                });
                (!current).then_some(path)
            })
        })
        .await?)
    }
}
