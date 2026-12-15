mod duplicates;
mod library;
mod refinement;
mod sources;
mod viewer;

use crate::{
    application::{Application, queued},
    domain::{
        admission::QueueNode,
        diagnostics::JobFileDetails,
        duplicates::{
            DuplicateEvidence, DuplicateFile, DuplicateGroup, DuplicateOptions, DuplicatePair,
            DuplicatePreview, DuplicateState,
        },
        inventory::{FileFilter, JobFile, JobOutcomeCount},
        jobs::{
            ArchivePreferences, Job, JobKind, JobStatus, PreferenceUpdate, RenameOptions,
            TaggingPreferences,
        },
        media::Media,
        organization::{
            AlbumRule, ArchiveAlbumsOptions, ArchiveOptions, GroupAlbumsOptions,
            MusicArchiveOptions, TrackRule, valid_archive_albums_options, valid_archive_options,
            valid_group_albums_options, valid_music_archive_options, valid_template,
        },
        refinement::Catalog,
        sources::{DailySchedule, JobOrigin, Source, SourceAction, SourceConfig, Trigger},
        tagging::{MatchMode, TaggingOptions},
    },
    infrastructure::{discovery, storage::InventorySelectionChanged},
};
use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{StatusCode, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::get,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
    path::PathBuf,
    time::Duration,
};
use tokio::task::spawn_blocking;
use tower_http::{
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};
use utoipa::{IntoParams, OpenApi, ToSchema};

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct CreateJob {
    kind: JobKind,
    #[serde(default)]
    directory: String,
    #[serde(default)]
    options: RenameOptions,
    #[serde(default)]
    tagging: Option<TaggingOptions>,
    /// For `tag` jobs and archive jobs with online album information enabled for the template.
    /// True remembers the chosen source order, false clears it and omission keeps it.
    /// The change takes effect when the job is accepted.
    remember_sources: Option<bool>,
    remember_directory_template: Option<bool>,
    remember_filename_template: Option<bool>,
    remember_album_directory_template: Option<bool>,
    remember_album_filename_template: Option<bool>,
    remember_track_directory_template: Option<bool>,
    remember_track_filename_template: Option<bool>,
    archive: Option<ArchiveOptions>,
    archive_music: Option<MusicArchiveOptions>,
    /// Required for `group_albums` jobs.
    group_albums: Option<GroupAlbumsOptions>,
    /// Required for `archive_albums` jobs.
    archive_albums: Option<ArchiveAlbumsOptions>,
    /// Optional for `find_duplicates` jobs. Defaults to strict matching.
    duplicates: Option<DuplicateOptions>,
    selection: Option<JobSelection>,
}

#[derive(Deserialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum JobSelection {
    Files { ids: Vec<String> },
    MissingTags { job_id: String },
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
    app.store
        .snapshot(id)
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

/// Read the manual tagging mode and shared source order.
#[utoipa::path(get, path="/api/tagging/preferences", responses(
    (status=200, body=TaggingPreferences), (status=500, body=ErrorBody)))]
async fn tagging_preferences(
    State(app): State<Application>,
) -> Result<impl IntoResponse, ApiError> {
    let preferences = app.store.tagging_preferences().await.map_err(internal)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(preferences)))
}

#[utoipa::path(get, path="/api/archive/preferences", responses(
    (status=200, body=ArchivePreferences), (status=500, body=ErrorBody)))]
async fn archive_preferences(
    State(app): State<Application>,
) -> Result<impl IntoResponse, ApiError> {
    let preferences = app.store.archive_preferences().await.map_err(internal)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(preferences)))
}

/// Submit a batch job. Manual refinement uses `POST /api/refinement/jobs`.
#[utoipa::path(post, path="/api/jobs", request_body=CreateJob, responses(
    (status=202, body=Job), (status=400, body=ErrorBody), (status=409, body=ErrorBody),
    (status=503, body=ErrorBody)))]
async fn create_job(
    State(app): State<Application>,
    input: Result<Json<CreateJob>, JsonRejection>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let Json(mut input) = input.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_job"))?;
    if let Some(options) = &mut input.archive_music {
        options.normalize();
    }
    let albums = input
        .archive_music
        .as_ref()
        .and_then(|options| options.albums.as_ref());
    let tracks = input
        .archive_music
        .as_ref()
        .and_then(|options| options.tracks.as_ref());
    let uses_matching = match input.kind {
        JobKind::Tag => true,
        JobKind::ArchiveAlbums => input
            .archive_albums
            .as_ref()
            .is_some_and(ArchiveAlbumsOptions::lookup_enabled),
        JobKind::ArchiveMusic => albums.is_some_and(AlbumRule::lookup_enabled),
        _ => false,
    };
    if input.kind == JobKind::Refine
        || input.kind != JobKind::Tag && input.tagging.is_some()
        || input.remember_sources.is_some() && !uses_matching
        || !matches!(input.kind, JobKind::ArchiveTracks | JobKind::ArchiveAlbums)
            && input.remember_directory_template.is_some()
        || input.kind != JobKind::ArchiveTracks && input.remember_filename_template.is_some()
        || (input.kind == JobKind::ArchiveTracks) != input.archive.is_some()
        || (input.kind == JobKind::GroupAlbums) != input.group_albums.is_some()
        || (input.kind == JobKind::ArchiveAlbums) != input.archive_albums.is_some()
        || (input.kind == JobKind::ArchiveMusic) != input.archive_music.is_some()
        || input.kind == JobKind::ArchiveMusic && input.options != RenameOptions::default()
        || albums.is_none()
            && (input.remember_album_directory_template.is_some()
                || input.remember_album_filename_template.is_some())
        || tracks.is_none()
            && (input.remember_track_directory_template.is_some()
                || input.remember_track_filename_template.is_some())
        || input.kind != JobKind::FindDuplicates && input.duplicates.is_some()
        || !matches!(
            input.kind,
            JobKind::ArchiveTracks
                | JobKind::GroupAlbums
                | JobKind::ArchiveAlbums
                | JobKind::ArchiveMusic
                | JobKind::Rename
                | JobKind::Tag
                | JobKind::FindDuplicates
        ) && input.selection.is_some()
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_job"));
    }
    let selected = match input.selection {
        Some(selection) => {
            Some(resolve_selection(&app, input.kind, &mut input.directory, selection).await?)
        }
        None => None,
    };
    if input.kind == JobKind::Tag && input.tagging.is_none() {
        input.tagging = Some(TaggingOptions::defaults_for(&app.catalogs()));
    }
    if let Some(tagging) = &input.tagging {
        validate_catalog(&app, tagging)?;
    }
    if input.kind == JobKind::Rename {
        validate_rename_options(&input.options)?;
    }
    if let Some(archive) = &input.archive {
        if input.remember_directory_template == Some(true) && archive.directory_template.is_empty()
            || input.remember_filename_template == Some(true) && archive.filename_template.is_none()
        {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_template"));
        }
        validate_archive(&app, archive).await?;
    }
    if let Some(group_albums) = &input.group_albums {
        validate_group_albums(&app, group_albums).await?;
    }
    if let Some(archive_albums) = &input.archive_albums {
        validate_archive_albums(&app, archive_albums).await?;
    }
    if let Some(options) = &input.archive_music {
        if albums.is_some_and(|rule| {
            input.remember_album_directory_template == Some(true)
                && (rule.destination.is_none() || rule.directory_template.is_empty())
                || input.remember_album_filename_template == Some(true)
                    && rule.filename_template.is_none()
        }) || tracks.is_some_and(|rule| {
            input.remember_track_directory_template == Some(true)
                && (rule.destination.is_none() || rule.directory_template.is_empty())
                || input.remember_track_filename_template == Some(true)
                    && rule.filename_template.is_none()
        }) {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_template"));
        }
        validate_music_archive(&app, options).await?;
    }
    if selected.is_none() || !input.directory.is_empty() {
        require_directory(&app, &input.directory).await?;
    }
    let duplicates =
        (input.kind == JobKind::FindDuplicates).then(|| input.duplicates.unwrap_or_default());
    let job = Job {
        selected_count: selected.as_ref().map(|ids| ids.len() as i64),
        options: input.options,
        tagging: input.tagging.unwrap_or_default(),
        archive: input.archive,
        group_albums: input.group_albums,
        archive_albums: input.archive_albums,
        archive_music: input.archive_music,
        duplicates,
        ..queued(input.kind, input.directory).map_err(internal)?
    };
    let preferences = PreferenceUpdate {
        sources: input.remember_sources,
        directory_template: input.remember_directory_template,
        filename_template: input.remember_filename_template,
        album_directory_template: input.remember_album_directory_template,
        album_filename_template: input.remember_album_filename_template,
        track_directory_template: input.remember_track_directory_template,
        track_filename_template: input.remember_track_filename_template,
        remember_match_mode: uses_matching,
    };
    let job = app
        .submit_manual(job, selected.as_deref(), preferences)
        .await
        .map_err(|error| {
            if error.is::<InventorySelectionChanged>() {
                return ApiError(StatusCode::CONFLICT, "selection_changed");
            }
            duplicates::error(error)
        })?;
    Ok((StatusCode::ACCEPTED, Json(job)))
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

fn validate_rename_options(options: &RenameOptions) -> Result<(), ApiError> {
    if !valid_template(&options.album_template) || !valid_template(&options.loose_template) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_template"));
    }
    Ok(())
}

async fn validate_archive(app: &Application, options: &ArchiveOptions) -> Result<(), ApiError> {
    if !valid_archive_options(options) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_template"));
    }
    require_directory(app, &options.destination).await
}

async fn validate_group_albums(
    app: &Application,
    options: &GroupAlbumsOptions,
) -> Result<(), ApiError> {
    if !valid_group_albums_options(options) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_group_albums"));
    }
    require_directory(app, &options.destination).await?;
    if let Some(directory) = &options.additional_directory {
        require_directory(app, directory).await?;
    }
    Ok(())
}

async fn validate_archive_albums(
    app: &Application,
    options: &ArchiveAlbumsOptions,
) -> Result<(), ApiError> {
    if !valid_archive_albums_options(options) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_template"));
    }
    if options.lookup_enabled() {
        validate_archive_catalogs(app, &options.catalogs)?;
    }
    require_directory(app, &options.destination).await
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
) -> Result<(), ApiError> {
    if !valid_music_archive_options(options) {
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
) -> Result<Vec<String>, ApiError> {
    let invalid = || ApiError(StatusCode::BAD_REQUEST, "invalid_selection");
    match selection {
        JobSelection::Files { ids } => {
            let mut seen = HashSet::with_capacity(ids.len());
            if ids.is_empty()
                || ids
                    .iter()
                    .any(|id| uuid::Uuid::parse_str(id).is_err() || !seen.insert(id))
            {
                return Err(invalid());
            }
            Ok(ids)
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
            if !matches!(
                source.kind,
                JobKind::Rename
                    | JobKind::ArchiveTracks
                    | JobKind::GroupAlbums
                    | JobKind::ArchiveAlbums
                    | JobKind::ArchiveMusic
            ) || source.status != JobStatus::Completed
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
            Ok(files)
        }
    }
}

#[utoipa::path(get, path="/api/queue", responses((status=200, body=Vec<QueueNode>)))]
async fn queue(State(app): State<Application>) -> Result<Json<Vec<QueueNode>>, ApiError> {
    app.queue_snapshot().await.map(Json).map_err(internal)
}

#[utoipa::path(post, path="/api/queue/{id}/cancel", params(("id"=String, Path)), responses(
    (status=204, description="Cancelled a queued duplicate deletion"),
    (status=409, body=ErrorBody)))]
async fn cancel_deletion(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    if app.cancel_deletion(&id).await.map_err(internal)? {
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
    Ok(Json(
        app.store
            .list_job_page(query.offset.unwrap_or_default(), limit)
            .await
            .map_err(internal)?,
    ))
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

#[utoipa::path(get, path="/api/jobs/{id}/reason-counts", params(("id"=String, Path)), responses(
    (status=200, body=BTreeMap<String, i64>), (status=404, body=ErrorBody)))]
async fn reason_counts(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<Json<BTreeMap<String, i64>>, ApiError> {
    lookup(&app, &id).await?;
    Ok(Json(app.store.reason_counts(&id).await.map_err(internal)?))
}

#[utoipa::path(get, path="/api/jobs/{id}/events", params(("id"=String, Path)), responses(
    (status=200, description="Named job events contain durable JSON job snapshots. The stream ends at a terminal state.", content_type="text/event-stream", body=String),
    (status=404, body=ErrorBody)))]
async fn events(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let first = lookup(&app, &id).await?;
    let stream = async_stream::stream! {
        let mut current = first;
        let mut last = None;
        loop {
            if Some(&current) != last.as_ref() {
                let Ok(event) = Event::default().event("job").json_data(&current) else { break };
                yield Ok::<_, Infallible>(event);
                if current.status.is_terminal() { break; }
                last = Some(current);
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
            match lookup(&app, &id).await {
                Ok(job) => current = job,
                Err(_) => break,
            }
        }
    };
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

#[utoipa::path(post, path="/api/jobs/{id}/cancel", params(("id"=String, Path)), responses(
    (status=202,body=Job),(status=404,body=ErrorBody),(status=409,body=ErrorBody)))]
async fn cancel(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    lookup(&app, &id).await?;
    if !app.cancel_job(&id).await.map_err(internal)? {
        return Err(ApiError(StatusCode::CONFLICT, "job_already_finished"));
    }
    Ok((StatusCode::ACCEPTED, Json(lookup(&app, &id).await?)))
}

#[utoipa::path(post, path="/api/jobs/{id}/resume", params(("id"=String, Path)), responses(
    (status=202, body=Job), (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
async fn resume(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    lookup(&app, &id).await?;
    let job = app
        .resume_job(&id)
        .await
        .map_err(internal)?
        .ok_or(ApiError(StatusCode::CONFLICT, "job_cannot_resume"))?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

#[derive(OpenApi)]
#[openapi(
    paths(
        directories,
        library::files,
        library::selection,
        library::records,
        library::scan_file,
        library::events,
        tagging_preferences,
        archive_preferences,
        create_job,
        queue,
        cancel_deletion,
        jobs,
        job,
        items,
        job_item_details,
        job_records,
        select_items,
        job_outcomes,
        reason_counts,
        events,
        duplicates::list,
        duplicates::preview,
        duplicates::delete,
        duplicates::keep,
        refinement::file,
        refinement::cover,
        refinement::catalogs,
        refinement::search_releases,
        refinement::release_detail,
        refinement::preview,
        refinement::create_job,
        sources::list,
        sources::create,
        sources::update,
        sources::delete,
        sources::scan,
        sources::backfill,
        sources::run,
        viewer::file,
        viewer::audio,
        viewer::audio_head,
        viewer::cover,
        stats,
        cancel,
        resume
    ),
    components(schemas(
        CreateJob,
        TaggingPreferences,
        ArchivePreferences,
        Directories,
        ErrorBody,
        Job,
        JobFile,
        Media,
        JobKind,
        JobStatus,
        RenameOptions,
        ArchiveOptions,
        GroupAlbumsOptions,
        ArchiveAlbumsOptions,
        MusicArchiveOptions,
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
        DailySchedule,
        SourceAction,
        crate::domain::sources::SourceRule,
        crate::domain::sources::SourceScope,
        crate::domain::tagging::TagField,
        Trigger,
        JobOrigin
    )),
    info(title = "MusicDrawer", version = "0.1.0")
)]
pub struct ApiDoc;

pub fn router(app: Application, assets: PathBuf) -> Router {
    let api = Router::new()
        .merge(duplicates::routes())
        .merge(library::routes())
        .merge(refinement::routes())
        .merge(sources::routes())
        .merge(viewer::routes())
        .route("/jobs/{id}/stats", get(stats))
        .route("/jobs/{id}/cancel", axum::routing::post(cancel))
        .route("/jobs/{id}/resume", axum::routing::post(resume))
        .route("/directories", get(directories))
        .route("/tagging/preferences", get(tagging_preferences))
        .route("/archive/preferences", get(archive_preferences))
        .route("/queue", get(queue))
        .route("/queue/{id}/cancel", axum::routing::post(cancel_deletion))
        .route("/jobs", get(jobs).post(create_job))
        .route("/jobs/{id}", get(job))
        .route("/jobs/{id}/items", get(items))
        .route("/jobs/{id}/items/{row_id}/details", get(job_item_details))
        .route("/jobs/{id}/records", axum::routing::post(job_records))
        .route("/jobs/{id}/selection", axum::routing::post(select_items))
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
