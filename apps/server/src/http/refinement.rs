use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use serde::Deserialize;
use utoipa::{IntoParams, ToSchema};

use crate::{
    application::{Application, RefinementError},
    domain::{
        jobs::Job,
        lyrics::search::{LyricCandidate, LyricSearch},
        refinement::{
            Catalog, CatalogAccessError, RefinementFileView, RefinementPreview, RefinementRequest,
            ReleaseSummary, SearchKind, VersionedRelease, prefer_cache_default,
        },
        tagging::TagField,
    },
};

use super::{ApiError, ErrorBody, SELECTION_BODY_LIMIT, internal};

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct FileQuery {
    /// Stable inventory file ID.
    file_id: String,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct CoverQuery {
    /// Stable inventory file ID.
    file_id: String,
    /// Opaque revision returned by the file endpoint.
    revision: String,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct SearchQuery {
    source: Catalog,
    q: String,
    kind: SearchKind,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct ReleaseQuery {
    /// Use a valid cached release detail before requesting a fresh copy. Defaults to true.
    #[serde(default = "prefer_cache_default")]
    #[param(required = false)]
    prefer_cache: bool,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateRefinementJob {
    confirmation_id: String,
    /// Remember the release's cache preference on first acceptance. Defaults to false.
    remember_configuration: Option<bool>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateRefinementLyricsJob {
    file_id: String,
    revision: String,
    title: String,
    artist: String,
    /// ISO 639-2/T language (e.g. zho or eng). Omit for all languages.
    language: Option<String>,
}

#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
struct CoverImage(Vec<u8>);

impl IntoResponse for CoverImage {
    fn into_response(self) -> axum::response::Response {
        self.0.into_response()
    }
}

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/refinement/files", get(file))
        .route("/refinement/cover", get(cover))
        .route("/refinement/locks", post(locks))
        .route("/refinement/lyrics", get(search_lyrics))
        .route("/refinement/lyrics/jobs", post(create_lyrics_job))
        .route(
            "/refinement/releases/{source}/{id}/cover",
            get(release_cover),
        )
        .route(
            "/refinement/releases/{source}/{id}/lyrics",
            get(release_lyrics),
        )
        .route("/refinement/catalogs", get(catalogs))
        .route("/refinement/releases", get(search_releases))
        .route("/refinement/releases/{source}/{id}", get(release_detail))
        .route(
            "/refinement/preview",
            post(preview).layer(SELECTION_BODY_LIMIT),
        )
        .route("/refinement/jobs", post(create_job))
}

#[utoipa::path(get, path="/api/refinement/files", operation_id="get_refinement_file",
    params(FileQuery), responses(
    (status=200, body=RefinementFileView), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn file(
    State(app): State<Application>,
    query: Result<Query<FileQuery>, QueryRejection>,
) -> Result<Json<RefinementFileView>, ApiError> {
    let Query(query) = query.map_err(|_| invalid())?;
    app.refinement_file(&query.file_id)
        .await
        .map(Json)
        .map_err(error)
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct TagLocks {
    file_id: String,
    revision: String,
    /// Locks observed before editing. Reject a concurrent change.
    expected: Vec<TagField>,
    locked_fields: Vec<TagField>,
}

#[utoipa::path(post, path="/api/refinement/locks", operation_id="update_refinement_locks",
    request_body=TagLocks, responses(
    (status=200, body=Vec<TagField>), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn locks(
    State(app): State<Application>,
    input: Result<Json<TagLocks>, JsonRejection>,
) -> Result<Json<Vec<TagField>>, ApiError> {
    let Json(input) = input.map_err(|_| invalid())?;
    app.update_tag_locks(
        &input.file_id,
        &input.revision,
        &input.expected,
        &input.locked_fields,
    )
    .await
    .map(Json)
    .map_err(error)
}

#[utoipa::path(get, path="/api/refinement/releases/{source}/{id}/cover", operation_id="get_refinement_release_cover",
    params(("source"=Catalog, Path), ("id"=String, Path)), responses(
    (status=200, description="Release cover", body=inline(CoverImage), content_type="image/*"),
    (status=400, body=ErrorBody), (status=404, body=ErrorBody),
    (status=429, body=ErrorBody), (status=502, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn release_cover(
    State(app): State<Application>,
    path: Result<Path<(Catalog, String)>, PathRejection>,
) -> impl IntoResponse {
    cover_response(
        async {
            let Path((source, id)) = path.map_err(|_| invalid())?;
            app.release_cover(source, &id).await.map_err(error)
        }
        .await,
    )
}

#[utoipa::path(get, path="/api/refinement/cover", operation_id="get_refinement_cover",
    params(CoverQuery), responses(
    (status=200, description="Embedded cover image bytes", body=inline(CoverImage),
        content_type="image/*", headers(("Cache-Control" = String), ("X-Content-Type-Options" = String))),
    (status=400, body=ErrorBody), (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn cover(
    State(app): State<Application>,
    query: Result<Query<CoverQuery>, QueryRejection>,
) -> impl IntoResponse {
    cover_response(
        async {
            let Query(query) = query.map_err(|_| invalid())?;
            app.refinement_cover(&query.file_id, &query.revision)
                .await
                .map_err(error)
        }
        .await,
    )
}

fn cover_response(result: Result<crate::domain::tagging::Artwork, ApiError>) -> impl IntoResponse {
    let response =
        result.map(|cover| ([(header::CONTENT_TYPE, cover.mime)], CoverImage(cover.data)));
    (
        [
            (header::CACHE_CONTROL, "private, no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        response,
    )
}

#[utoipa::path(get, path="/api/refinement/catalogs", operation_id="list_refinement_catalogs",
    responses((status=200, body=Vec<Catalog>)))]
pub(super) async fn catalogs(State(app): State<Application>) -> Json<Vec<Catalog>> {
    Json(app.catalogs())
}

#[utoipa::path(get, path="/api/refinement/releases", operation_id="search_refinement_releases",
    params(SearchQuery), responses(
    (status=200, body=Vec<ReleaseSummary>), (status=400, body=ErrorBody),
    (status=429, body=ErrorBody), (status=502, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn search_releases(
    State(app): State<Application>,
    query: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Json<Vec<ReleaseSummary>>, axum::response::Response> {
    let Query(query) = query.map_err(|_| invalid().into_response())?;
    app.search_releases(query.source, query.kind, &query.q)
        .await
        .map(Json)
        .map_err(search_error)
}

fn search_error(err: anyhow::Error) -> axum::response::Response {
    let Some(RefinementError::CatalogPaused(at)) = err.downcast_ref::<RefinementError>() else {
        return error(err).into_response();
    };
    let remaining = at
        .saturating_sub(crate::application::telemetry::now_ms())
        .max(0) as u64;
    let mut response = error(err).into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, remaining.div_ceil(1000).into());
    response
}

#[utoipa::path(get, path="/api/refinement/releases/{source}/{id}", operation_id="get_refinement_release",
    params(("source"=Catalog, Path), ("id"=String, Path), ReleaseQuery), responses(
    (status=200, body=VersionedRelease), (status=400, body=ErrorBody), (status=404, body=ErrorBody),
    (status=429, body=ErrorBody), (status=502, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn release_detail(
    State(app): State<Application>,
    path: Result<Path<(Catalog, String)>, PathRejection>,
    query: Result<Query<ReleaseQuery>, QueryRejection>,
) -> Result<Json<VersionedRelease>, ApiError> {
    let Path((source, id)) = path.map_err(|_| invalid())?;
    let Query(query) = query.map_err(|_| invalid())?;
    app.release_detail(source, &id, query.prefer_cache)
        .await
        .map(Json)
        .map_err(error)
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct LyricsQuery {
    file_id: String,
    revision: String,
    track_index: usize,
}

#[utoipa::path(get, path="/api/refinement/releases/{source}/{id}/lyrics", operation_id="get_refinement_release_lyrics",
    params(("source"=Catalog, Path), ("id"=String, Path), LyricsQuery), responses(
    (status=200, body=Option<String>), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody),
    (status=429, body=ErrorBody), (status=502, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn release_lyrics(
    State(app): State<Application>,
    path: Result<Path<(Catalog, String)>, PathRejection>,
    query: Result<Query<LyricsQuery>, QueryRejection>,
) -> Result<Json<Option<String>>, ApiError> {
    let Path((source, id)) = path.map_err(|_| invalid())?;
    let Query(query) = query.map_err(|_| invalid())?;
    app.release_lyrics(
        source,
        &id,
        &query.revision,
        query.track_index,
        &query.file_id,
    )
    .await
    .map(Json)
    .map_err(error)
}

/// Search by song title and optional artist. Each result includes the complete lyric.
#[utoipa::path(get, path="/api/refinement/lyrics", operation_id="search_refinement_lyrics",
    params(LyricSearch), responses(
    (status=200, body=Vec<LyricCandidate>), (status=400, body=ErrorBody),
    (status=429, body=ErrorBody), (status=502, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn search_lyrics(
    State(app): State<Application>,
    query: Result<Query<LyricSearch>, QueryRejection>,
) -> Result<Json<Vec<LyricCandidate>>, axum::response::Response> {
    let Query(query) = query.map_err(|_| invalid().into_response())?;
    app.search_lyrics(&query)
        .await
        .map(Json)
        .map_err(search_error)
}

/// Queue a lookup and append a matching embedded lyric to the inspected file.
#[utoipa::path(post, path="/api/refinement/lyrics/jobs", operation_id="create_refinement_lyrics_job",
    request_body=CreateRefinementLyricsJob, responses(
    (status=202, body=Job), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn create_lyrics_job(
    State(app): State<Application>,
    input: Result<Json<CreateRefinementLyricsJob>, JsonRejection>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let Json(input) = input.map_err(|_| invalid())?;
    let search = LyricSearch {
        title: input.title,
        artist: Some(input.artist),
        language: input.language,
    };
    let mut job = app
        .submit_lyrics(&input.file_id, input.revision, search)
        .await
        .map_err(error)?;
    app.decorate_job(&mut job).await.map_err(internal)?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

/// Freeze the selected files, selected fields, and current values for review.
#[utoipa::path(post, path="/api/refinement/preview", operation_id="preview_refinement",
    request_body=RefinementRequest, responses(
    (status=200, body=RefinementPreview), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody),
    (status=429, body=ErrorBody), (status=502, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn preview(
    State(app): State<Application>,
    input: Result<Json<RefinementRequest>, JsonRejection>,
) -> Result<Json<RefinementPreview>, ApiError> {
    let Json(input) = input.map_err(|_| invalid())?;
    app.preview_refinement(input).await.map(Json).map_err(error)
}

/// Queue a reviewed change. Repeated submission returns the job created for this confirmation.
#[utoipa::path(post, path="/api/refinement/jobs", operation_id="create_refinement_job",
    request_body=CreateRefinementJob, responses(
    (status=202, body=Job), (status=400, body=ErrorBody), (status=404, body=ErrorBody)))]
pub(super) async fn create_job(
    State(app): State<Application>,
    input: Result<Json<CreateRefinementJob>, JsonRejection>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let Json(input) = input.map_err(|_| invalid())?;
    let mut job = app
        .submit_refinement(
            &input.confirmation_id,
            input.remember_configuration.unwrap_or(false),
        )
        .await
        .map_err(error)?;
    app.decorate_job(&mut job).await.map_err(internal)?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

fn invalid() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_refinement")
}

fn error(err: anyhow::Error) -> ApiError {
    match err.downcast_ref::<RefinementError>() {
        Some(RefinementError::Invalid) => invalid(),
        Some(RefinementError::FileUnavailable) => {
            ApiError(StatusCode::NOT_FOUND, "refinement_file_unavailable")
        }
        Some(RefinementError::Changed) => ApiError(StatusCode::CONFLICT, "refinement_changed"),
        Some(RefinementError::LyricsLocked) => ApiError(StatusCode::CONFLICT, "lyrics_locked"),
        Some(RefinementError::ConfirmationUnavailable) => {
            ApiError(StatusCode::NOT_FOUND, "refinement_confirmation_unavailable")
        }
        Some(RefinementError::ReleaseChanged) => {
            ApiError(StatusCode::CONFLICT, "refinement_release_changed")
        }
        Some(RefinementError::CatalogUnavailable) => {
            ApiError(StatusCode::SERVICE_UNAVAILABLE, "catalog_unavailable")
        }
        Some(RefinementError::CatalogFailed) => ApiError(StatusCode::BAD_GATEWAY, "catalog_failed"),
        Some(RefinementError::CatalogPaused(_)) => {
            ApiError(StatusCode::SERVICE_UNAVAILABLE, "catalog_paused")
        }
        Some(RefinementError::CatalogAccess(error)) => ApiError(
            match error {
                CatalogAccessError::VerificationRequired => StatusCode::SERVICE_UNAVAILABLE,
                CatalogAccessError::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            },
            error.code(),
        ),
        Some(RefinementError::ReleaseNotFound) => {
            ApiError(StatusCode::NOT_FOUND, "release_not_found")
        }
        Some(RefinementError::CoverNotFound) => ApiError(StatusCode::NOT_FOUND, "cover_not_found"),
        None => internal(err),
    }
}
