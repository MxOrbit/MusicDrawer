use std::path::Path;

use anyhow::{Context, Result};

use super::{Work, lyric_files::LockedWrite};

impl Work {
    pub(super) fn reconcile_locked_lyrics(
        &mut self,
        root: &Path,
        checkpoint: &mut impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        // Writes advance in order. Keep the published prefix for receipt and
        // link repair, and withdraw the suffix before touching any private file.
        if self.discarded_lyric.is_none() {
            for (index, write) in self.sidecars.iter().enumerate() {
                match write.locked_write(root, &self.path, &self.ancestors)? {
                    LockedWrite::Reconcile => continue,
                    LockedWrite::Skip => {}
                    LockedWrite::Discard(stage) => self.discarded_lyric = Some(stage),
                }
                self.sidecars.truncate(index);
                checkpoint(self)?;
                break;
            }
        }
        if let Some(stage) = &self.discarded_lyric {
            let audio = self.audio.as_ref().context("missing staged lyric audio")?;
            stage.discard(root, &self.path, &self.ancestors, || {
                audio.verify(root, &self.path)
            })?;
            self.discarded_lyric = None;
            checkpoint(self)?;
        }
        Ok(())
    }
}
