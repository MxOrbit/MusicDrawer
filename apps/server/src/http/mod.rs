mod cleanup;
mod duplicates;
mod job_diagnostics;
mod library;
mod library_delete;
mod listeners;
mod refinement;
mod rules;
mod sources;
mod viewer;

use crate::{
    application::{Application, ArchiveReview, MusicRootChanged, queued},
    domain::{
        admission::QueueNode,
        cleanup::CleanupOptions,
        diagnostics::JobFileDetails,
        duplicates::{
            DuplicateEvidence, DuplicateFile, DuplicateGroup, DuplicateOptions, DuplicatePair,
            DuplicatePreview, DuplicateState,
        },
        inventory::{FileFilter, JobFile, JobOutcomeCount, RetrySelectionError},
        jobs::{Job, JobKind, JobStatus, ManualJobConfig},
        media::Media,
        organization::{
            AlbumRule, ArchiveMode, MusicArchiveOptions, TrackRule, valid_music_archive_options,
        },
        refinement::Catalog,
        sources::{JobOrigin, Source, SourceConfig, Trigger},
        tagging::{MatchMode, TaggingOptions},
    },
    infrastructure::{discovery, storage::InventorySelectionChanged},
};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{StatusCode, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::get,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, convert::Infallible, path::PathBuf, time::Duration};
use tokio::task::spawn_blocking;
use tower_http::{
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::domain::jobs::{CancelJob, CancelPreview, CancelScope, JobAttempt, WorkflowSummary};

// The console sends the complete selection as UUIDs. A 100,000-file list
// exceeds Axum's default JSON limit, even before the task options are added.
const SELECTION_BODY_BYTES: usize = 8 * 1024 * 1024;
const SELECTION_BODY_LIMIT: DefaultBodyLimit = DefaultBodyLimit::max(SELECTION_BODY_BYTES);

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct CreateJob {
    kind: JobKind,
    #[serde(default)]
    directory: String,
    #[serde(default)]
    tagging: Option<TaggingOptions>,
    /// Save the complete configuration when a new manual job is accepted.
    /// Omission and false keep existing preferences. Retry submissions never write preferences.
    remember_configuration: Option<bool>,
    archive_music: Option<MusicArchiveOptions>,
    /// Optional for `find_duplicates` jobs. Defaults to strict matching.
    duplicates: Option<DuplicateOptions>,
    /// Scanned categories and optional automatic cleanup authorization.
    cleanup_scan: Option<CleanupOptions>,
    selection: Option<JobSelection>,
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum JobSelection {
    Files {
        ids: Vec<String>,
        /// On submission, require every selected file to be available at or below this revision.
        max_revision: Option<i64>,
    },
    MissingTags {
        job_id: String,
    },
    /// A selection that must still be safe to retry from this source job.
    RetryItems {
        job_id: String,
        ids: Vec<String>,
    },
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct JobPreferenceScope {
    kind: JobPreferenceKind,
    #[serde(default)]
    #[schema(required = false)]
    directory: String,
    selection: Option<JobSelection>,
}

#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum JobPreferenceKind {
    Scan,
    CleanupScan,
    FindDuplicates,
    Tag,
    Refine,
    ArchiveMusic,
}

impl From<JobPreferenceKind> for JobKind {
    fn from(kind: JobPreferenceKind) -> Self {
        match kind {
            JobPreferenceKind::Scan => Self::Scan,
            JobPreferenceKind::CleanupScan => Self::CleanupScan,
            JobPreferenceKind::FindDuplicates => Self::FindDuplicates,
            JobPreferenceKind::Tag => Self::Tag,
            JobPreferenceKind::Refine => Self::Refine,
            JobPreferenceKind::ArchiveMusic => Self::ArchiveMusic,
        }
    }
}

#[derive(Serialize, ToSchema)]
struct JobPreferenceResponse {
    #[schema(required = true)]
    config: Option<ManualJobConfig>,
    /// Folder whose saved settings were returned, including a fallback from another folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    source_directory: Option<String>,
    /// Common parent of the resolved selection. An empty path denotes the music root.
    #[serde(skip_serializing_if = "Option::is_none")]
    selection_directory: Option<String>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct DirectoryQuery {
    #[serde(default)]
    path: String,
}

#[derive(Serialize, ToSchema)]
struct Directories {
    path: String,
    directories: Vec<String>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct JobsQuery {
    offset: Option<u32>,
    limit: Option<u32>,
}

#[derive(Serialize, ToSchema)]
struct ErrorBody {
    code: String,
}

struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(ErrorBody {
                code: self.1.to_owned(),
            }),
        )
            .into_response()
    }
}

fn internal(err: impl std::fmt::Display) -> ApiError {
    tracing::error!(%err, "request failed");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
}

async fn lookup(app: &Application, id: &str) -> Result<Job, ApiError> {
    app.public_job_snapshot(id)
        .await
        .map_err(internal)?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "job_not_found"))
}

#[utoipa::path(get, path="/api/directories", params(DirectoryQuery), responses(
    (status=200, body=Directories), (status=400, body=ErrorBody)))]
async fn directories(
    State(app): State<Application>,
    query: Result<Query<DirectoryQuery>, QueryRejection>,
) -> Result<Json<Directories>, ApiError> {
    let Query(query) = query.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_query"))?;
    let root = app.root.clone();
    let path = query.path.clone();
    let directories = spawn_blocking(move || discovery::directories(&root, &path))
        .await
        .map_err(internal)?
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "directory_unavailable"))?;
    Ok(Json(Directories {
        path: query.path,
        directories,
    }))
}

fn supports_file_selection(kind: JobKind) -> bool {
    matches!(
        kind,
        JobKind::ArchiveMusic | JobKind::Tag | JobKind::FindDuplicates
    )
}

/// Read the remembered configuration for a manual job without changing its freshness.
#[utoipa::path(post, path="/api/jobs/preferences", request_body=JobPreferenceScope, responses(
    (status=200, body=JobPreferenceResponse), (status=400, body=ErrorBody),
    (status=409, body=ErrorBody), (status=500, body=ErrorBody)))]
async fn job_preferences(
    State(app): State<Application>,
    input: Result<Json<JobPreferenceScope>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(mut scope) = input.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_job"))?;
    let kind = JobKind::from(scope.kind);
    if scope.selection.is_some()
        && !supports_file_selection(kind)
        && !matches!(
            (&scope.selection, kind),
            (Some(JobSelection::Files { .. }), JobKind::Refine)
        )
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_job"));
    }
    app.normalize_directory_paths([&mut scope.directory])
        .await
        .map_err(internal)?;
    let root = app
        .verified_inventory_root()
        .await
        .map_err(preference_scope_error)?;
    let selected = scope.selection.is_some();
    let directory = match scope.selection {
        Some(selection) => {
            let (ids, _, _) =
                resolve_selection(&app, kind, &mut scope.directory, selection).await?;
            app.selected_configuration_directory(root, &scope.directory, &ids)
                .await
                .map_err(preference_scope_error)?
        }
        None => {
            require_directory(&app, &scope.directory).await?;
            scope.directory
        }
    };
    let (source_directory, config) = app
        .store
        .manual_job_config_with_source(root, kind, &directory)
        .await
        .map_err(internal)?
        .unzip();
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(JobPreferenceResponse {
            config,
            source_directory,
            selection_directory: selected.then_some(directory),
        }),
    ))
}

fn preference_scope_error(error: anyhow::Error) -> ApiError {
    if error.is::<InventorySelectionChanged>() {
        ApiError(StatusCode::CONFLICT, "selection_changed")
    } else if error.is::<MusicRootChanged>() {
        ApiError(StatusCode::CONFLICT, "music_root_changed")
    } else {
        internal(error)
    }
}

/// Submit a batch job. Manual refinement uses `POST /api/refinement/jobs`.
#[utoipa::path(post, path="/api/jobs", request_body=CreateJob, responses(
    (status=202, body=Job), (status=400, body=ErrorBody), (status=404, body=ErrorBody), (status=409, body=ErrorBody),
    (status=503, body=ErrorBody)))]
async fn create_job(
    State(app): State<Application>,
    input: Result<Json<CreateJob>, JsonRejection>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let Json(mut input) = input.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_job"))?;
    if let Some(options) = &mut input.archive_music {
        app.normalize_archive_paths(Some(&mut input.directory), Some(options))
            .await
            .map_err(internal)?;
        options.normalize();
        options.normalize_scope(&input.directory, input.selection.is_some());
    } else {
        app.normalize_directory_paths([&mut input.directory])
            .await
            .map_err(internal)?;
    }
    if matches!(
        input.kind,
        JobKind::Refine | JobKind::Workflow | JobKind::LibraryDelete
    ) || input.kind != JobKind::Tag && input.tagging.is_some()
        || (input.kind == JobKind::ArchiveMusic) != input.archive_music.is_some()
        || input.kind != JobKind::FindDuplicates && input.duplicates.is_some()
        || input.kind != JobKind::CleanupScan && input.cleanup_scan.is_some()
        || !supports_file_selection(input.kind) && input.selection.is_some()
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_job"));
    }
    let remember_configuration = input.remember_configuration.unwrap_or(false)
        && !matches!(input.selection, Some(JobSelection::RetryItems { .. }));
    let (selected, retry_source, max_revision) = match input.selection {
        Some(selection) => {
            let (ids, source, max_revision) =
                resolve_selection(&app, input.kind, &mut input.directory, selection).await?;
            (Some(ids), source, max_revision)
        }
        None => (None, None, None),
    };
    if input.kind == JobKind::Tag && input.tagging.is_none() {
        input.tagging = Some(TaggingOptions::defaults_for(&app.catalogs()));
    }
    if input.kind == JobKind::CleanupScan {
        let options = input
            .cleanup_scan
            .get_or_insert_with(CleanupOptions::default);
        validate_cleanup(options)?;
    }
    if let Some(tagging) = &input.tagging {
        validate_catalog(&app, tagging)?;
    }
    if let Some(options) = &input.archive_music {
        validate_music_archive(&app, options, &input.directory).await?;
    }
    if selected.is_none() || !input.directory.is_empty() {
        require_directory(&app, &input.directory).await?;
    }
    let duplicates =
        (input.kind == JobKind::FindDuplicates).then(|| input.duplicates.unwrap_or_default());
    let job = Job {
        selected_count: selected.as_ref().map(|ids| ids.len() as i64),
        tagging: input.tagging.unwrap_or_default(),
        archive_music: input.archive_music,
        duplicates,
        cleanup_scan: input.cleanup_scan,
        ..queued(input.kind, input.directory).map_err(internal)?
    };
    let job = app
        .submit_manual(
            job,
            selected.as_deref(),
            retry_source.as_deref(),
            max_revision,
            remember_configuration,
        )
        .await
        .map_err(|error| {
            if error.is::<InventorySelectionChanged>() || error.is::<MusicRootChanged>() {
                return preference_scope_error(error);
            }
            if error.is::<RetrySelectionError>() {
                return job_diagnostics::selection_error(error);
            }
            duplicates::error(error)
        })?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

fn validate_cleanup(options: &mut CleanupOptions) -> Result<(), ApiError> {
    options.normalize();
    if !options.valid() {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_job"));
    }
    Ok(())
}

fn validate_catalog(app: &Application, options: &TaggingOptions) -> Result<(), ApiError> {
    let available = app.catalogs();
    require_available_catalogs(&options.catalogs, &available)?;
    if !options.valid_for(&available) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_tagging_options"));
    }
    Ok(())
}

fn require_available_catalogs(catalogs: &[Catalog], available: &[Catalog]) -> Result<(), ApiError> {
    if catalogs.iter().any(|catalog| !available.contains(catalog)) {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
        ));
    }
    Ok(())
}

fn validate_archive_catalogs(app: &Application, catalogs: &[Catalog]) -> Result<(), ApiError> {
    require_available_catalogs(catalogs, &app.catalogs())?;
    if catalogs.is_empty()
        || catalogs
            .iter()
            .enumerate()
            .any(|(index, catalog)| catalogs[..index].contains(catalog))
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_tagging_options"));
    }
    Ok(())
}

async fn validate_music_archive(
    app: &Application,
    options: &MusicArchiveOptions,
    directory: &str,
) -> Result<(), ApiError> {
    if !valid_music_archive_options(options) || !options.keeps_disposition_outside(directory) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_template"));
    }
    if let Some(albums) = &options.albums
        && albums.lookup_enabled()
    {
        validate_archive_catalogs(app, &albums.catalogs)?;
    }
    for destination in options.target_directories() {
        require_directory(app, destination).await?;
    }
    Ok(())
}

async fn require_directory(app: &Application, path: &str) -> Result<(), ApiError> {
    let path = path.to_owned();
    let root = app.root.clone();
    spawn_blocking(move || discovery::resolve_directory(&root, &path))
        .await
        .map_err(internal)?
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "directory_unavailable"))?;
    Ok(())
}

async fn resolve_selection(
    app: &Application,
    kind: JobKind,
    directory: &mut String,
    selection: JobSelection,
) -> Result<(Vec<String>, Option<String>, Option<i64>), ApiError> {
    let invalid = || ApiError(StatusCode::BAD_REQUEST, "invalid_selection");
    match selection {
        JobSelection::Files { ids, max_revision } => {
            job_diagnostics::validate_ids(&ids)?;
            Ok((ids, None, max_revision))
        }
        JobSelection::RetryItems { job_id, ids } => {
            job_diagnostics::validate_ids(&ids)?;
            Ok((ids, Some(job_id), None))
        }
        JobSelection::MissingTags { job_id } => {
            if kind != JobKind::Tag {
                return Err(invalid());
            }
            let source = app
                .store
                .snapshot(&job_id)
                .await
                .map_err(internal)?
                .ok_or_else(invalid)?;
            let key = app.inventory_root_key().map_err(internal)?;
            if source.kind != JobKind::ArchiveMusic
                || !matches!(
                    source.status,
                    JobStatus::Completed | JobStatus::PartiallyFailed | JobStatus::Failed
                )
                || source.missing_tags == 0
                || (!directory.is_empty() && *directory != source.directory)
                || app
                    .store
                    .root_key(&job_id)
                    .await
                    .map_err(internal)?
                    .as_deref()
                    != Some(key)
            {
                return Err(invalid());
            }
            let filter = FileFilter {
                reason: Some("missing_tags".into()),
                include_normal: true,
                ..FileFilter::default()
            };
            let files = app
                .store
                .matching_file_ids(key, Some(&job_id), &filter)
                .await
                .map_err(internal)?;
            if files.is_empty() {
                return Err(ApiError(StatusCode::CONFLICT, "selection_changed"));
            }
            if directory.is_empty() && !source.directory.is_empty() {
                let current = app
                    .store
                    .inventory_records(key, &files)
                    .await
                    .map_err(internal)?;
                if current.iter().all(|file| {
                    crate::domain::sources::contains_path(&source.directory, &file.path)
                }) {
                    *directory = source.directory;
                }
            }
            Ok((files, None, None))
        }
    }
}

#[utoipa::path(get, path="/api/queue", responses((status=200, body=Vec<QueueNode>)))]
async fn queue(State(app): State<Application>) -> Result<Json<Vec<QueueNode>>, ApiError> {
    app.queue_snapshot().await.map(Json).map_err(internal)
}

#[utoipa::path(post, path="/api/queue/{id}/cancel", params(("id"=String, Path)), responses(
    (status=204, description="Cancelled a queued duplicate deletion or requested cancellation of manual cleanup"),
    (status=409, body=ErrorBody)))]
async fn cancel_deletion(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    if app.cancel_cleanup_operation(&id).await.map_err(internal)?
        || app.cancel_deletion(&id).await.map_err(internal)?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(StatusCode::CONFLICT, "job_already_finished"))
    }
}

#[utoipa::path(get, path="/api/jobs", params(JobsQuery), responses(
    (status=200, body=Vec<Job>), (status=400, body=ErrorBody)))]
async fn jobs(
    State(app): State<Application>,
    query: Result<Query<JobsQuery>, QueryRejection>,
) -> Result<Json<Vec<Job>>, ApiError> {
    let Query(query) = query.map_err(library::query_error)?;
    let limit = library::page_size(query.limit)?;
    let mut jobs = app
        .store
        .list_job_page(query.offset.unwrap_or_default(), limit)
        .await
        .map_err(internal)?;
    for job in &mut jobs {
        app.decorate_job(job).await.map_err(internal)?;
    }
    Ok(Json(jobs))
}

#[utoipa::path(get, path="/api/jobs/{id}", params(("id"=String, Path)), responses(
    (status=200, body=Job), (status=404, body=ErrorBody)))]
async fn job(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<Json<Job>, ApiError> {
    Ok(Json(lookup(&app, &id).await?))
}

#[utoipa::path(get, path="/api/jobs/{id}/items", params(("id"=String, Path), library::BrowseQuery), responses(
    (status=200, body=Vec<JobFile>), (status=400, body=ErrorBody), (status=404, body=ErrorBody)))]
async fn items(
    State(app): State<Application>,
    Path(id): Path<String>,
    query: Result<Query<library::BrowseQuery>, QueryRejection>,
) -> Result<Json<Vec<JobFile>>, ApiError> {
    let Query(query) = query.map_err(library::query_error)?;
    let (filter, offset, limit) = query.page()?;
    lookup(&app, &id).await?;
    let key = app.inventory_root_key().map_err(internal)?;
    let files = app
        .store
        .job_files(key, &id, &filter, offset, limit)
        .await
        .map_err(internal)?;
    Ok(Json(files))
}

/// Read this job's results for the given inventory file IDs.
#[utoipa::path(post, path="/api/jobs/{id}/records", params(("id"=String, Path)),
    request_body=library::RecordsRequest, responses(
    (status=200, body=Vec<JobFile>), (status=400, body=ErrorBody), (status=404, body=ErrorBody)))]
async fn job_records(
    State(app): State<Application>,
    Path(id): Path<String>,
    request: Result<Json<library::RecordsRequest>, JsonRejection>,
) -> Result<Json<Vec<JobFile>>, ApiError> {
    let Json(request) = request.map_err(library::selection_error)?;
    lookup(&app, &id).await?;
    let key = app.inventory_root_key().map_err(internal)?;
    let files = app
        .store
        .job_records(key, &id, &request.ids)
        .await
        .map_err(internal)?;
    Ok(Json(files))
}

/// Read the recorded processing details for a file in this job.
#[utoipa::path(get, path="/api/jobs/{id}/items/{row_id}/details", params(("id"=String, Path), ("row_id"=String, Path)), responses(
    (status=200, body=JobFileDetails), (status=404, body=ErrorBody)))]
async fn job_item_details(
    State(app): State<Application>,
    Path((id, row_id)): Path<(String, String)>,
) -> Result<Json<JobFileDetails>, ApiError> {
    lookup(&app, &id).await?;
    let key = app.inventory_root_key().map_err(internal)?;
    let details = app
        .store
        .job_file_details(key, &id, &row_id)
        .await
        .map_err(internal)?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "job_item_not_found"))?;
    Ok(Json(details))
}

/// Inspect an old archive plan with an empty source and no pending attachments.
#[utoipa::path(get, path="/api/jobs/{id}/items/{row_id}/archive-review",
    params(("id"=String, Path), ("row_id"=String, Path)),
    responses((status=200, body=ArchiveReview), (status=204), (status=404, body=ErrorBody)))]
async fn inspect_archive(
    State(app): State<Application>,
    Path((id, row_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let job = lookup(&app, &id).await?;
    match app
        .review_archive(&job, &row_id, None)
        .await
        .map_err(internal)?
    {
        Some(review) => Ok(Json(review).into_response()),
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

/// Retire the reviewed plan without moving or deleting any files.
#[utoipa::path(post, path="/api/jobs/{id}/items/{row_id}/archive-review",
    params(("id"=String, Path), ("row_id"=String, Path)), request_body=ArchiveReview,
    responses((status=204), (status=400, body=ErrorBody), (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
async fn confirm_archive(
    State(app): State<Application>,
    Path((id, row_id)): Path<(String, String)>,
    request: Result<Json<ArchiveReview>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(review) = request.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_request"))?;
    let job = lookup(&app, &id).await?;
    app.review_archive(&job, &row_id, Some(&review))
        .await
        .map_err(internal)?
        .ok_or(ApiError(StatusCode::CONFLICT, "archive_review_unavailable"))?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(post, path="/api/jobs/{id}/selection", params(("id"=String, Path)),
    request_body=library::SelectionRequest, responses(
    (status=200, body=library::SelectionSnapshot), (status=400, body=ErrorBody), (status=404, body=ErrorBody)))]
async fn select_items(
    State(app): State<Application>,
    Path(id): Path<String>,
    request: Result<Json<library::SelectionRequest>, JsonRejection>,
) -> Result<Json<library::SelectionSnapshot>, ApiError> {
    let Json(request) = request.map_err(library::selection_error)?;
    lookup(&app, &id).await?;
    library::select(&app, Some(&id), request).await
}

#[utoipa::path(get, path="/api/jobs/{id}/outcomes", params(("id"=String, Path)), responses(
    (status=200, body=Vec<JobOutcomeCount>), (status=404, body=ErrorBody)))]
async fn job_outcomes(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<Json<Vec<JobOutcomeCount>>, ApiError> {
    lookup(&app, &id).await?;
    let key = app.inventory_root_key().map_err(internal)?;
    let counts = app
        .store
        .job_outcome_counts(key, &id)
        .await
        .map_err(internal)?;
    Ok(Json(counts))
}

/// Count reasons across the whole run by default, or within the supplied file filters.
#[utoipa::path(get, path="/api/jobs/{id}/reason-counts", params(("id"=String, Path), library::BrowseQuery), responses(
    (status=200, body=BTreeMap<String, i64>), (status=400, body=ErrorBody), (status=404, body=ErrorBody)))]
async fn reason_counts(
    State(app): State<Application>,
    Path(id): Path<String>,
    query: Result<Query<library::BrowseQuery>, QueryRejection>,
) -> Result<Json<BTreeMap<String, i64>>, ApiError> {
    let Query(query) = query.map_err(library::query_error)?;
    let (filter, _, _) = query.page()?;
    lookup(&app, &id).await?;
    let scope = if filter == Default::default() {
        None
    } else {
        Some((app.inventory_root_key().map_err(internal)?, &filter))
    };
    Ok(Json(
        app.store
            .job_reason_counts(&id, scope)
            .await
            .map_err(internal)?,
    ))
}

#[utoipa::path(get, path="/api/jobs/{id}/events", params(("id"=String, Path)), responses(
    (status=200, description="Named job events contain durable JSON job snapshots. The stream ends at a terminal state.", content_type="text/event-stream", body=String),
    (status=404, body=ErrorBody)))]
async fn events(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let first = lookup(&app, &id).await?;
    let stop = app.clone();
    let stream = async_stream::stream! {
        let mut current = first;
        let mut last = None;
        loop {
            if Some(&current) != last.as_ref() {
                let Ok(event) = Event::default().event("job").json_data(&current) else { break };
                yield Ok::<_, Infallible>(event);
                if current.run_status.state.is_terminal() { break; }
                last = Some(current);
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
            match lookup(&app, &id).await {
                Ok(job) => current = job,
                Err(_) => break,
            }
        }
    }
    .take_until(async move { stop.stopping().await });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

#[utoipa::path(get, path="/api/jobs/{id}/stats", params(("id"=String, Path)), responses(
    (status=200,body=crate::domain::stats::JobStatistics), (status=404,body=ErrorBody)))]
async fn stats(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<Json<crate::domain::stats::JobStatistics>, ApiError> {
    app.job_statistics(&id)
        .await
        .map_err(internal)?
        .map(Json)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "job_not_found"))
}

#[utoipa::path(get, path="/api/jobs/{id}/workflow", params(("id"=String, Path)), responses(
    (status=200, body=WorkflowSummary), (status=404, body=ErrorBody)))]
async fn workflow(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<Json<WorkflowSummary>, ApiError> {
    if lookup(&app, &id).await?.kind != JobKind::Workflow {
        return Err(ApiError(StatusCode::NOT_FOUND, "job_not_found"));
    }
    Ok(Json(app.workflow_summary(&id).await.map_err(internal)?))
}

#[utoipa::path(get, path="/api/jobs/{id}/attempts", params(("id"=String, Path)), responses(
    (status=200, body=Vec<JobAttempt>), (status=404, body=ErrorBody)))]
async fn attempts(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<Json<Vec<JobAttempt>>, ApiError> {
    lookup(&app, &id).await?;
    Ok(Json(app.store.job_attempts(&id).await.map_err(internal)?))
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct CancelQuery {
    #[serde(default)]
    scope: CancelScope,
}

#[utoipa::path(get, path="/api/jobs/{id}/cancel-preview", params(("id"=String, Path), CancelQuery), responses(
    (status=200, body=CancelPreview), (status=400, body=ErrorBody), (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
async fn cancel_preview(
    State(app): State<Application>,
    Path(id): Path<String>,
    query: Result<Query<CancelQuery>, QueryRejection>,
) -> Result<Json<CancelPreview>, ApiError> {
    lookup(&app, &id).await?;
    let Query(query) = query.map_err(library::query_error)?;
    app.store
        .cancel_preview(&id, query.scope)
        .await
        .map_err(internal)?
        .map(Json)
        .ok_or(ApiError(StatusCode::CONFLICT, "job_already_finished"))
}

#[utoipa::path(post, path="/api/jobs/{id}/cancel", params(("id"=String, Path)), request_body=Option<CancelJob>, responses(
    (status=202,body=Job),(status=404,body=ErrorBody),(status=409,body=ErrorBody)))]
async fn cancel(
    State(app): State<Application>,
    Path(id): Path<String>,
    input: Option<Json<Option<CancelJob>>>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    lookup(&app, &id).await?;
    let input = input.and_then(|Json(input)| input).unwrap_or_default();
    let target = app
        .store
        .cancel_confirmed(&id, &input)
        .await
        .map_err(internal)?
        .ok_or(ApiError(StatusCode::CONFLICT, "cancel_preview_changed"))?;
    app.signal_cancellation(&target);
    Ok((StatusCode::ACCEPTED, Json(lookup(&app, &id).await?)))
}

#[utoipa::path(post, path="/api/jobs/{id}/resume", params(("id"=String, Path)), responses(
    (status=202, body=Job), (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
async fn resume(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    lookup(&app, &id).await?;
    let mut job = app
        .resume_job(&id)
        .await
        .map_err(internal)?
        .ok_or(ApiError(StatusCode::CONFLICT, "job_cannot_resume"))?;
    app.decorate_job(&mut job).await.map_err(internal)?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

#[derive(OpenApi)]
#[openapi(
    paths(
        directories,
        library::files,
        library::missing_counts,
        library::selection,
        library::records,
        library::scan_file,
        library::events,
        library::album,
        library_delete::preview,
        library_delete::confirm,
        library_delete::items,
        job_preferences,
        rules::list,
        rules::detail,
        rules::references,
        rules::create,
        rules::update,
        rules::delete,
        create_job,
        queue,
        cancel_deletion,
        jobs,
        job,
        items,
        job_item_details,
        inspect_archive,
        confirm_archive,
        job_diagnostics::job_diagnostics,
        job_diagnostics::job_retry_selection,
        job_records,
        select_items,
        job_outcomes,
        reason_counts,
        events,
        cleanup::candidates,
        cleanup::selection,
        cleanup::members,
        cleanup::preview,
        cleanup::operations,
        cleanup::operation_items,
        cleanup::start_operation,
        cleanup::cancel_operation,
        cleanup::inspect_operation,
        cleanup::review_operation,
        cleanup::recovery_source,
        duplicates::list,
        duplicates::preview,
        duplicates::delete,
        duplicates::keep,
        refinement::file,
        refinement::locks,
        refinement::release_cover,
        refinement::release_lyrics,
        refinement::search_lyrics,
        refinement::create_lyrics_job,
        refinement::cover,
        refinement::catalogs,
        refinement::search_releases,
        refinement::release_detail,
        refinement::preview,
        refinement::create_job,
        listeners::list,
        listeners::batches,
        sources::list,
        sources::create,
        sources::update,
        sources::delete,
        sources::preview,
        sources::run,
        viewer::file,
        viewer::audio,
        viewer::audio_head,
        viewer::cover,
        stats,
        workflow,
        attempts,
        cancel_preview,
        cancel,
        resume
    ),
    components(schemas(
        CreateJob,
        JobPreferenceKind,
        JobPreferenceScope,
        JobPreferenceResponse,
        ManualJobConfig,
        Directories,
        ErrorBody,
        Job,
        JobFile,
        Media,
        JobKind,
        JobStatus,
        MusicArchiveOptions,
        ArchiveMode,
        AlbumRule,
        TrackRule,
        DuplicateOptions,
        DuplicateFile,
        DuplicateEvidence,
        DuplicatePair,
        DuplicateGroup,
        DuplicateState,
        DuplicatePreview,
        duplicates::MatchLevel,
        duplicates::PreviewSelection,
        duplicates::DeleteSelection,
        crate::domain::refinement::SearchKind,
        JobSelection,
        TaggingOptions,
        MatchMode,
        Source,
        SourceConfig,
        crate::domain::tagging::TagField,
        Trigger,
        JobOrigin
    )),
    info(title = "MusicDrawer", version = "0.1.0")
)]
pub struct ApiDoc;

pub fn router(app: Application, assets: PathBuf) -> Router {
    let api = Router::new()
        .merge(cleanup::routes())
        .merge(duplicates::routes())
        .merge(job_diagnostics::routes())
        .merge(library::routes())
        .merge(library_delete::routes())
        .merge(refinement::routes())
        .merge(rules::routes())
        .merge(listeners::routes())
        .merge(sources::routes())
        .merge(viewer::routes())
        .route("/jobs/{id}/stats", get(stats))
        .route("/jobs/{id}/workflow", get(workflow))
        .route("/jobs/{id}/attempts", get(attempts))
        .route("/jobs/{id}/cancel-preview", get(cancel_preview))
        .route("/jobs/{id}/cancel", axum::routing::post(cancel))
        .route("/jobs/{id}/resume", axum::routing::post(resume))
        .route("/directories", get(directories))
        .route(
            "/jobs/preferences",
            axum::routing::post(job_preferences).layer(SELECTION_BODY_LIMIT),
        )
        .route("/queue", get(queue))
        .route("/queue/{id}/cancel", axum::routing::post(cancel_deletion))
        .route(
            "/jobs",
            get(jobs).post(create_job).layer(SELECTION_BODY_LIMIT),
        )
        .route("/jobs/{id}", get(job))
        .route("/jobs/{id}/items", get(items))
        .route("/jobs/{id}/items/{row_id}/details", get(job_item_details))
        .route(
            "/jobs/{id}/items/{row_id}/archive-review",
            get(inspect_archive).post(confirm_archive),
        )
        .route(
            "/jobs/{id}/records",
            axum::routing::post(job_records).layer(SELECTION_BODY_LIMIT),
        )
        .route(
            "/jobs/{id}/selection",
            axum::routing::post(select_items).layer(SELECTION_BODY_LIMIT),
        )
        .route("/jobs/{id}/outcomes", get(job_outcomes))
        .route("/jobs/{id}/reason-counts", get(reason_counts))
        .route("/jobs/{id}/events", get(events))
        .fallback(|| async { ApiError(StatusCode::NOT_FOUND, "not_found") });
    Router::new()
        .nest("/api", api)
        .fallback_service(
            ServeDir::new(&assets).fallback(ServeFile::new(assets.join("index.html"))),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(app)
}
