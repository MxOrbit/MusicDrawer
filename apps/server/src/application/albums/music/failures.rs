use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    application::{diagnostics::error_message, queue},
    domain::{
        diagnostics::{FileError, FileErrorStage, SourceLookup},
        jobs::{ItemStatus, JobItem},
        tagging::TagField,
    },
    infrastructure::{
        discovery::{ReadChanged, ScanReadBusy},
        filesystem::{activity::MoveBusy, lyrics::Conflict},
    },
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(in crate::application::albums) struct Issue {
    kind: Kind,
    error: FileError,
    paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sources: Vec<SourceLookup>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Lyrics,
    Read,
    Changed,
    Busy,
    Blocked,
    LookupExhausted,
}

impl Issue {
    pub(in crate::application::albums) fn read(path: &str, error: anyhow::Error) -> Result<Self> {
        queue::check_cancelled()?;
        if queue::is_cancellation(&error)
            || error.is::<queue::Deferred>()
            || error.is::<sqlx::Error>()
            || error.is::<serde_json::Error>()
            || error.is::<tokio::task::JoinError>()
        {
            return Err(error);
        }
        let mut paths = Vec::new();
        let (kind, stage) = if let Some(conflict) = error.downcast_ref::<Conflict>() {
            paths.clone_from(&conflict.paths);
            (Kind::Lyrics, FileErrorStage::Read)
        } else if error.is::<ReadChanged>() {
            (Kind::Changed, FileErrorStage::Verify)
        } else if error.is::<ScanReadBusy>() || error.is::<MoveBusy>() {
            (Kind::Busy, FileErrorStage::Read)
        } else {
            (Kind::Read, FileErrorStage::Read)
        };
        let message = match kind {
            Kind::Lyrics => {
                "Lyrics with the same language and format have different contents.".into()
            }
            _ => error_message(&error.context(format!("Read archive evidence for {path:?}"))),
        };
        Ok(Self {
            kind,
            error: FileError { stage, message },
            paths,
            sources: Vec::new(),
        })
    }

    pub(super) fn blocked(mut paths: Vec<String>) -> Self {
        paths.sort_unstable();
        paths.dedup();
        Self {
            kind: Kind::Blocked,
            error: FileError {
                stage: FileErrorStage::Plan,
                message: "Archive decision depends on evidence from the listed files.".into(),
            },
            paths,
            sources: Vec::new(),
        }
    }

    pub(super) fn lookup_exhausted(fields: &[TagField], sources: Vec<SourceLookup>) -> Self {
        let fields = fields
            .iter()
            .map(|field| field.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        Self {
            kind: Kind::LookupExhausted,
            error: FileError {
                stage: FileErrorStage::Plan,
                message: format!(
                    "Album naming evidence is still missing after provider retries ({fields})."
                ),
            },
            paths: Vec::new(),
            sources,
        }
    }

    pub(in crate::application::albums) fn item(&self, path: String) -> JobItem {
        let reason = match self.kind {
            Kind::Lyrics => "lyrics_conflict",
            Kind::Read => "read_failed",
            Kind::Changed => "source_file_changed",
            Kind::Busy => "external_busy",
            Kind::Blocked => "archive_dependency_failed",
            Kind::LookupExhausted => "retry_exhausted",
        };
        let mut item = JobItem::failed(path, reason)
            .with_file_error(self.error.stage, self.error.message.clone());
        let details = item.details.as_mut().expect("file error details");
        details.sources.clone_from(&self.sources);
        match self.kind {
            Kind::Lyrics => details.archive_conflicting_paths.clone_from(&self.paths),
            Kind::Blocked => {
                item.status = ItemStatus::Skipped;
                details.archive_blocked_by.clone_from(&self.paths);
            }
            _ => {}
        }
        item
    }
}
