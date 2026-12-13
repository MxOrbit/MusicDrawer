use std::{collections::BTreeSet, path::Path};

use anyhow::{Context, Result};
use tokio::{sync::mpsc, task::spawn_blocking};

use crate::{
    application::{
        Application, diagnostics::error_message, relocation::freeze_manual_input, root_key,
        sources::observe_source_file,
    },
    domain::{
        jobs::{Job, TagSelection},
        organization::album_root_for,
    },
    infrastructure::{
        discovery,
        filesystem::release_archive::{self, Inspection},
    },
};

const PAGE: usize = 256;

impl Application {
    async fn capture_selected_albums(&self, job: &Job, paths: &[String]) -> Result<()> {
        let current = self
            .store
            .selected_archive_paths(&job.id, &root_key(&self.root)?)
            .await?;
        let mut groups = Vec::with_capacity(paths.len());
        for original in paths {
            super::queue::check_cancelled()?;
            // Keep the original result key. Physical verification belongs to
            // group planning, where a hot file can defer only its album.
            let path = current.get(original).unwrap_or(original);
            groups.push((album_root_for(path), original.clone()));
        }
        super::queue::check_cancelled()?;
        self.store
            .seal_selected_archive_inputs(&job.id, &groups)
            .await
    }

    async fn stage_manual_album_paths(
        &self,
        job: &Job,
        inputs: &[(String, String, Option<String>)],
    ) -> Result<()> {
        let groups = inputs
            .iter()
            .map(|(path, _, _)| (album_root_for(path), path.clone()))
            .collect::<Vec<_>>();
        let key = root_key(&self.root)?;
        self.store
            .freeze_manual_inputs(&job.id, &key, inputs)
            .await?;
        self.store.add_archive_inputs(&job.id, &groups).await
    }

    async fn stage_source_album_paths(&self, job: &Job, paths: &[String]) -> Result<()> {
        let groups = paths
            .iter()
            .map(|path| (album_root_for(path), path.clone()))
            .collect::<Vec<_>>();
        self.store.add_archive_inputs(&job.id, &groups).await?;
        let key = root_key(&self.root)?;
        let root = self.root.clone();
        let paths = paths.to_owned();
        let job_id = job.id.clone();
        let captured = spawn_blocking(move || -> Result<Vec<_>> {
            let scan = discovery::ScanRoot::open(&root).context("open music root for album input capture")?;
            Ok(paths
                .into_iter()
                .map(|path| {
                    let observation = match scan.exact(&path) {
                        Ok(discovery::ScanPath::Audio(stamp)) => Some(stamp),
                        Ok(_) => None,
                        Err(error) => {
                            tracing::debug!(job = %job_id, ?path, stage = "discover", detail = %error_message(&error), "could not inspect album input");
                            None
                        }
                    };
                    let claim = if let Some(stamp) = &observation {
                        observe_source_file(&root, &path)
                            .ok()
                            .filter(|(_, file)| &file.identity == stamp.file_identity())
                    } else {
                        None
                    };
                    (path, observation, claim)
                })
                .collect())
        })
        .await??;
        let mut inputs = Vec::with_capacity(captured.len());
        let mut verified_claims = Vec::new();
        for (path, stamp, observation) in captured {
            let physical = stamp.map(|stamp| stamp.physical_identity());
            let claim = match observation {
                Some((version, observed)) => {
                    let verified = self
                        .verify_source_claim(job, &path, &version, &observed)
                        .await?;
                    if verified == Some(true)
                        && let Some(physical) = &physical
                    {
                        verified_claims.push((path.clone(), physical.clone(), version));
                    }
                    verified.is_some()
                }
                None if physical.is_some() => {
                    self.store.source_version(&job.id, &path).await?.is_some()
                }
                None => false,
            };
            // Peers use normal physical binding. Claimed paths can have a row
            // already, and must bind the version verified during this capture.
            inputs.push((path, if claim { None } else { physical }));
        }
        self.store
            .freeze_file_inputs(&job.id, &key, &inputs)
            .await?;
        self.store
            .bind_captured_archive_claims(&job.id, &key, &verified_claims)
            .await
    }

    // Scheduled incremental runs select the album with a changed track. Freeze
    // all eligible peers now so a later arrival cannot enter the saved move.
    async fn stage_source_album_peers(&self, job: &Job, album: String) -> Result<()> {
        if album.is_empty()
            || !Path::new(&album).starts_with(&job.directory)
            || !self.source_path_owned(job, &album).await?
        {
            return Ok(());
        }
        let root = self.root.clone();
        let paths = spawn_blocking(move || match release_archive::inventory(&root, &album) {
            Ok(Inspection::Ready(tree)) => tree
                .audio()
                .iter()
                .map(|(path, _)| path.clone())
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .await?;
        for page in paths.chunks(PAGE) {
            super::super::queue::check_cancelled()?;
            self.stage_source_album_paths(job, page).await?;
        }
        Ok(())
    }

    // Finish discovery before moving the first folder. Restarts replay partial
    // pages until the input set is sealed, then use only the durable snapshot.
    pub(super) async fn capture_album_inputs(&self, job: &Job) -> Result<Result<()>> {
        let mut albums = BTreeSet::new();
        match &job.selection {
            Some(TagSelection::Paths { paths }) if job.origin.is_none() => {
                self.capture_selected_albums(job, paths).await?;
                return Ok(Ok(()));
            }
            Some(TagSelection::Paths { paths }) => {
                for page in paths.chunks(PAGE) {
                    super::super::queue::check_cancelled()?;
                    let mut included = Vec::new();
                    for path in page {
                        if self.source_path_owned(job, path).await? {
                            included.push(path.clone());
                        }
                    }
                    self.stage_source_album_paths(job, &included).await?;
                    for path in &included {
                        let album = album_root_for(path);
                        if albums.insert(album.clone()) {
                            self.stage_source_album_peers(job, album).await?;
                        }
                    }
                }
            }
            None if job.origin.is_some() => {
                if let Err(error) = self.capture_source_versions(job).await? {
                    return Ok(Err(error));
                }
                let mut after = None;
                loop {
                    let paths = self
                        .store
                        .unprocessed_source_paths(&job.id, after.as_deref(), PAGE as u32)
                        .await?;
                    if paths.is_empty() {
                        break;
                    }
                    super::super::queue::check_cancelled()?;
                    self.stage_source_album_paths(job, &paths).await?;
                    for path in &paths {
                        let album = album_root_for(path);
                        if albums.insert(album.clone()) {
                            self.stage_source_album_peers(job, album).await?;
                        }
                    }
                    after = paths.last().cloned();
                }
            }
            None => {
                let (tx, mut rx) = mpsc::channel(PAGE);
                let root = self.root.clone();
                let directory = job.directory.clone();
                let walker = spawn_blocking(move || {
                    let scan = discovery::ScanRoot::open(&root)?;
                    discovery::walk(&root, &directory, |entry| {
                        let input = entry.and_then(|path| freeze_manual_input(&scan, path));
                        tx.blocking_send(input).is_ok()
                    })
                });
                let mut page = Vec::with_capacity(PAGE);
                while let Some(entry) = rx.recv().await {
                    super::super::queue::check_cancelled()?;
                    match entry {
                        Ok(path) => page.push(path),
                        Err(error) => self.record_walk_error(job, error).await?,
                    }
                    if page.len() == PAGE {
                        self.stage_manual_album_paths(job, &page).await?;
                        page.clear();
                    }
                }
                if let Err(error) = walker.await.context("joining album discovery")? {
                    return Ok(Err(error));
                }
                if !page.is_empty() {
                    self.stage_manual_album_paths(job, &page).await?;
                }
            }
        }
        self.store.seal_job_inputs(&job.id).await?;
        self.store.seal_archive_inputs(&job.id).await?;
        Ok(Ok(()))
    }
}
