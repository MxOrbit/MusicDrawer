mod duplicates;
mod library;
mod refinement;
mod sources;
mod viewer;

use crate::{
    application::{Application, queued, root_key},
    domain::{
        duplicates::{
            DuplicateEvidence, DuplicateFile, DuplicateGroup, DuplicateOptions, DuplicatePair,
            DuplicatePreview, DuplicateState,
        },
        jobs::{ItemStatus, Job, JobItem, JobKind, JobStatus, RenameOptions, TagSelection},
        media::Media,
        organization::{
            ArchiveAlbumsOptions, ArchiveOptions, GroupAlbumsOptions, valid_archive_albums_options,
            valid_archive_options, valid_group_albums_options, valid_template,
        },
        sources::{DailySchedule, JobOrigin, Source, SourceAction, SourceConfig, Trigger},
        tagging::{MatchMode, TaggingOptions},
    },
    infrastructure::{audio, discovery},
};
use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::StatusCode,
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
    archive: Option<ArchiveOptions>,
    /// Required for `group_albums` jobs.
    group_albums: Option<GroupAlbumsOptions>,
    /// Required for `archive_albums` jobs.
    archive_albums: Option<ArchiveAlbumsOptions>,
    /// Optional for `find_duplicates` jobs. Defaults to strict matching.
    duplicates: Option<DuplicateOptions>,
    selection: Option<TagSelection>,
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
struct ItemsQuery {
    offset: Option<u32>,
    limit: Option<u32>,
    reason: Option<String>,
    /// Literal substring of the original or current path, title, artist, or album.
    q: Option<String>,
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

/// Submit a batch job. Manual refinement uses `POST /api/refinement/jobs`.
#[utoipa::path(post, path="/api/jobs", request_body=CreateJob, responses(
    (status=202, body=Job), (status=400, body=ErrorBody), (status=503, body=ErrorBody)))]
async fn create_job(
    State(app): State<Application>,
    input: Result<Json<CreateJob>, JsonRejection>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let Json(mut input) = input.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_job"))?;
    if input.kind == JobKind::Refine
        || input.kind != JobKind::Tag && input.tagging.is_some()
        || (input.kind == JobKind::ArchiveTracks) != input.archive.is_some()
        || (input.kind == JobKind::GroupAlbums) != input.group_albums.is_some()
        || (input.kind == JobKind::ArchiveAlbums) != input.archive_albums.is_some()
        || input.kind != JobKind::FindDuplicates && input.duplicates.is_some()
        || !matches!(
            input.kind,
            JobKind::ArchiveTracks
                | JobKind::GroupAlbums
                | JobKind::ArchiveAlbums
                | JobKind::Tag
                | JobKind::FindDuplicates
        ) && input.selection.is_some()
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_job"));
    }
    if let Some(selection) = &mut input.selection {
        validate_selection(&app, input.kind, &mut input.directory, selection).await?;
    }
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
        validate_archive(&app, archive).await?;
    }
    if let Some(group_albums) = &input.group_albums {
        validate_group_albums(&app, group_albums).await?;
    }
    if let Some(archive_albums) = &input.archive_albums {
        validate_archive_albums(&app, archive_albums).await?;
    }
    require_directory(&app, &input.directory).await?;
    let duplicates =
        (input.kind == JobKind::FindDuplicates).then(|| input.duplicates.unwrap_or_default());
    if duplicates
        .as_ref()
        .is_some_and(|options| options.include_weak)
        && !spawn_blocking(audio::duplicates::weak_available)
            .await
            .map_err(internal)?
    {
        return Err(duplicates::error(
            crate::application::DuplicateError::WeakUnavailable.into(),
        ));
    }
    let job = app
        .submit(Job {
            options: input.options,
            tagging: input.tagging.unwrap_or_default(),
            archive: input.archive,
            group_albums: input.group_albums,
            archive_albums: input.archive_albums,
            duplicates,
            selection: input.selection,
            ..queued(input.kind, input.directory).map_err(internal)?
        })
        .await
        .map_err(duplicates::error)?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

fn validate_catalog(app: &Application, options: &TaggingOptions) -> Result<(), ApiError> {
    let available = app.catalogs();
    if options
        .catalogs
        .iter()
        .any(|catalog| !available.contains(catalog))
    {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
        ));
    }
    if !options.valid_for(&available) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_tagging_options"));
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
    require_directory(app, &options.destination).await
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

async fn validate_selection(
    app: &Application,
    kind: JobKind,
    directory: &mut String,
    selection: &mut TagSelection,
) -> Result<(), ApiError> {
    let invalid = || ApiError(StatusCode::BAD_REQUEST, "invalid_selection");
    match selection {
        TagSelection::Paths { paths } => {
            if paths.is_empty() {
                return Err(invalid());
            }
            let scope = std::path::Path::new(directory);
            let mut seen = HashSet::new();
            for path in paths {
                let relative = std::path::Path::new(path);
                if path
                    .split('/')
                    .any(|name| matches!(name, "" | "." | "..") || name.contains(['\\', '\0']))
                    || !relative.starts_with(scope)
                    || !audio::is_music(relative)
                    || !seen.insert(path.as_str())
                {
                    return Err(invalid());
                }
            }
        }
        TagSelection::MissingTags { job_id } => {
            if kind != JobKind::Tag {
                return Err(invalid());
            }
            let source = app
                .store
                .snapshot(job_id)
                .await
                .map_err(internal)?
                .ok_or_else(invalid)?;
            let key = root_key(&app.root).map_err(internal)?;
            if !matches!(
                source.kind,
                JobKind::Rename
                    | JobKind::ArchiveTracks
                    | JobKind::GroupAlbums
                    | JobKind::ArchiveAlbums
            ) || source.status != JobStatus::Completed
                || source.missing_tags == 0
                || (!directory.is_empty() && *directory != source.directory)
                || app.store.root_key(job_id).await.map_err(internal)?.as_ref() != Some(&key)
            {
                return Err(invalid());
            }
            *directory = source.directory;
        }
    }
    Ok(())
}

#[utoipa::path(get, path="/api/jobs", responses((status=200, body=Vec<Job>)))]
async fn jobs(State(app): State<Application>) -> Result<Json<Vec<Job>>, ApiError> {
    Ok(Json(app.store.list().await.map_err(internal)?))
}

#[utoipa::path(get, path="/api/jobs/{id}", params(("id"=String, Path)), responses(
    (status=200, body=Job), (status=404, body=ErrorBody)))]
async fn job(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<Json<Job>, ApiError> {
    Ok(Json(lookup(&app, &id).await?))
}

#[utoipa::path(get, path="/api/jobs/{id}/items", params(("id"=String, Path), ItemsQuery), responses(
    (status=200, body=Vec<JobItem>), (status=400, body=ErrorBody), (status=404, body=ErrorBody)))]
async fn items(
    State(app): State<Application>,
    Path(id): Path<String>,
    query: Result<Query<ItemsQuery>, QueryRejection>,
) -> Result<Json<Vec<JobItem>>, ApiError> {
    let Query(query) = query.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_query"))?;
    let search = query.q.as_deref().unwrap_or_default();
    if search.contains('\0') {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_query"));
    }
    let limit = query.limit.unwrap_or(100);
    if !(1..=500).contains(&limit) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_page_size"));
    }
    lookup(&app, &id).await?;
    Ok(Json(
        app.store
            .search_items(
                &id,
                query.offset.unwrap_or_default(),
                limit,
                query.reason.as_deref(),
                search,
            )
            .await
            .map_err(internal)?,
    ))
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
    app.telemetry
        .snapshot(&id)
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

#[derive(OpenApi)]
#[openapi(
    paths(
        directories,
        library::files,
        create_job,
        jobs,
        job,
        items,
        reason_counts,
        events,
        duplicates::list,
        duplicates::preview,
        duplicates::delete,
        duplicates::keep,
        refinement::folder,
        refinement::file,
        refinement::cover,
        refinement::catalogs,
        refinement::search_releases,
        refinement::release_detail,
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
        cancel
    ),
    components(schemas(
        CreateJob,
        Directories,
        ErrorBody,
        Job,
        JobItem,
        Media,
        JobKind,
        JobStatus,
        ItemStatus,
        RenameOptions,
        ArchiveOptions,
        GroupAlbumsOptions,
        ArchiveAlbumsOptions,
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
        TagSelection,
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
        .route("/directories", get(directories))
        .route("/jobs", get(jobs).post(create_job))
        .route("/jobs/{id}", get(job))
        .route("/jobs/{id}/items", get(items))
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
