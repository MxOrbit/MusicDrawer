use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use utoipa::{IntoParams, ToSchema};

use crate::{
    application::{Application, DuplicateError, diagnostics::error_message},
    domain::duplicates::{DuplicateGroup, DuplicatePreview},
};

use super::{ApiError, ErrorBody, internal, lookup};

#[derive(Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum MatchLevel {
    All,
    Strict,
    Weak,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct GroupsQuery {
    /// Select groups that contain evidence at this level. Defaults to `all`.
    #[param(default = "all")]
    match_level: Option<MatchLevel>,
    /// Only groups whose last removal timed out and can be retried.
    timed_out: Option<bool>,
    #[param(default = 0)]
    offset: Option<u32>,
    #[param(default = 100, minimum = 1, maximum = 500)]
    limit: Option<u32>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PreviewSelection {
    paths: Vec<String>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DeleteSelection {
    paths: Vec<String>,
    token: String,
}

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/jobs/{id}/duplicates", get(list))
        .route("/jobs/{id}/duplicates/{group_id}/preview", post(preview))
        .route("/jobs/{id}/duplicates/{group_id}/delete", post(delete))
        .route("/jobs/{id}/duplicates/{group_id}/keep", post(keep))
}

#[utoipa::path(get, path="/api/jobs/{id}/duplicates", operation_id="list_duplicates",
    params(("id"=String, Path), GroupsQuery), responses(
    (status=200, body=Vec<DuplicateGroup>), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn list(
    State(app): State<Application>,
    Path(id): Path<String>,
    query: Result<Query<GroupsQuery>, QueryRejection>,
) -> Result<Json<Vec<DuplicateGroup>>, ApiError> {
    let Query(query) = query.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_query"))?;
    let limit = query.limit.unwrap_or(100);
    if !(1..=500).contains(&limit) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_page_size"));
    }
    let weak = match query.match_level {
        None | Some(MatchLevel::All) => None,
        Some(MatchLevel::Strict) => Some(false),
        Some(MatchLevel::Weak) => Some(true),
    };
    let job = lookup(&app, &id).await?;
    app.duplicate_groups(
        &job,
        weak,
        query.timed_out.unwrap_or(false),
        query.offset.unwrap_or_default(),
        limit,
    )
    .await
    .map(Json)
    .map_err(error)
}

#[utoipa::path(post, path="/api/jobs/{id}/duplicates/{group_id}/preview", operation_id="preview_duplicates",
    params(("id"=String, Path), ("group_id"=String, Path)), request_body=PreviewSelection, responses(
    (status=200, body=DuplicatePreview), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn preview(
    State(app): State<Application>,
    Path((id, group_id)): Path<(String, String)>,
    input: Result<Json<PreviewSelection>, JsonRejection>,
) -> Result<Json<DuplicatePreview>, ApiError> {
    let Json(input) = input.map_err(|_| invalid_selection())?;
    let job = lookup(&app, &id).await?;
    app.preview_duplicates(&job, &group_id, input.paths)
        .await
        .map(Json)
        .map_err(error)
}

#[utoipa::path(post, path="/api/jobs/{id}/duplicates/{group_id}/delete", operation_id="delete_duplicates",
    params(("id"=String, Path), ("group_id"=String, Path)), request_body=DeleteSelection, responses(
    (status=200, body=DuplicateGroup), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn delete(
    State(app): State<Application>,
    Path((id, group_id)): Path<(String, String)>,
    input: Result<Json<DeleteSelection>, JsonRejection>,
) -> Result<Json<DuplicateGroup>, ApiError> {
    let Json(input) = input.map_err(|_| invalid_selection())?;
    let job = lookup(&app, &id).await?;
    app.delete_duplicates(&job, &group_id, input.paths, input.token)
        .await
        .map(Json)
        .map_err(error)
}

#[utoipa::path(post, path="/api/jobs/{id}/duplicates/{group_id}/keep", operation_id="keep_duplicates",
    params(("id"=String, Path), ("group_id"=String, Path)), responses(
    (status=200, body=DuplicateGroup), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn keep(
    State(app): State<Application>,
    Path((id, group_id)): Path<(String, String)>,
) -> Result<Json<DuplicateGroup>, ApiError> {
    let job = lookup(&app, &id).await?;
    app.keep_duplicates(&job, &group_id)
        .await
        .map(Json)
        .map_err(error)
}

fn invalid_selection() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_selection")
}

pub(super) fn error(err: anyhow::Error) -> ApiError {
    match err.downcast_ref::<DuplicateError>() {
        Some(DuplicateError::Cancelled) => ApiError(StatusCode::CONFLICT, "duplicate_cancelled"),
        Some(DuplicateError::BusyTimeout) => ApiError(StatusCode::CONFLICT, "file_busy_timeout"),
        Some(DuplicateError::InvalidSelection) => invalid_selection(),
        Some(DuplicateError::Conflict) => ApiError(StatusCode::CONFLICT, "duplicate_conflict"),
        Some(DuplicateError::NotFound) => {
            ApiError(StatusCode::NOT_FOUND, "duplicate_group_not_found")
        }
        Some(DuplicateError::WrongJob) => ApiError(StatusCode::BAD_REQUEST, "invalid_job"),
        Some(DuplicateError::WeakUnavailable) => {
            ApiError(StatusCode::BAD_REQUEST, "fingerprint_unavailable")
        }
        None => internal(error_message(&err)),
    }
}
