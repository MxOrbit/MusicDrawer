use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::StatusCode,
    routing::{get, post},
};
use futures_util::FutureExt;
use serde::Deserialize;
use utoipa::IntoParams;

use crate::{
    application::{
        Application,
        cleanup::library_delete::{
            DeleteError, LibraryDeleteConfirmation, LibraryDeletePreview, LibraryDeleteScope,
        },
    },
    domain::{
        cleanup::CleanupOperationItemPage,
        jobs::{Job, JobKind},
    },
};

use super::{ApiError, ErrorBody, SELECTION_BODY_BYTES, SELECTION_BODY_LIMIT, internal, library};

// Confirmation resends the reviewed scope with its ID and fingerprint.
const CONFIRMATION_BODY_LIMIT: DefaultBodyLimit =
    DefaultBodyLimit::max(SELECTION_BODY_BYTES + 1024);

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route(
            "/library/deletions/preview",
            post(preview).layer(SELECTION_BODY_LIMIT),
        )
        .route(
            "/library/deletions",
            post(confirm).layer(CONFIRMATION_BODY_LIMIT),
        )
        .route("/library/deletions/{job_id}/items", get(items))
}

fn unavailable() -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "library_delete_unavailable")
}

fn invalid(_: JsonRejection) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_selection")
}

fn deletion_error(error: anyhow::Error) -> ApiError {
    match error.downcast_ref::<DeleteError>() {
        Some(DeleteError::Invalid) => ApiError(StatusCode::BAD_REQUEST, "invalid_selection"),
        Some(DeleteError::Unavailable) => unavailable(),
        Some(DeleteError::Changed) => ApiError(StatusCode::CONFLICT, "library_delete_changed"),
        None => internal(error),
    }
}

/// Review every path the selected tracks or album can permanently delete.
#[utoipa::path(post, path="/api/library/deletions/preview", request_body=LibraryDeleteScope, responses(
    (status=200, body=LibraryDeletePreview), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn preview(
    State(app): State<Application>,
    request: Result<Json<LibraryDeleteScope>, JsonRejection>,
) -> Result<Json<LibraryDeletePreview>, ApiError> {
    let Json(scope) = request.map_err(invalid)?;
    app.preview_library_delete(scope)
        .boxed()
        .await
        .map(Json)
        .map_err(deletion_error)
}

/// Queue the confirmed, unchanged preview. Retrying the confirmation returns the same job.
#[utoipa::path(post, path="/api/library/deletions", request_body=LibraryDeleteConfirmation, responses(
    (status=202, body=Job), (status=400, body=ErrorBody), (status=404, body=ErrorBody),
    (status=409, body=ErrorBody)))]
pub(super) async fn confirm(
    State(app): State<Application>,
    request: Result<Json<LibraryDeleteConfirmation>, JsonRejection>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let Json(request) = request.map_err(invalid)?;
    let mut job = app
        .confirm_library_delete(request)
        .boxed()
        .await
        .map_err(deletion_error)?;
    app.decorate_job(&mut job).await.map_err(internal)?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct DeleteItemsQuery {
    offset: Option<u32>,
    limit: Option<u32>,
}

/// Read the result for each confirmed path, including any pending work.
#[utoipa::path(get, path="/api/library/deletions/{job_id}/items", operation_id="library_delete_items",
    params(("job_id" = String, Path), DeleteItemsQuery), responses(
    (status=200, body=CleanupOperationItemPage), (status=400, body=ErrorBody), (status=404, body=ErrorBody)))]
pub(super) async fn items(
    State(app): State<Application>,
    Path(job_id): Path<String>,
    query: Result<Query<DeleteItemsQuery>, QueryRejection>,
) -> Result<Json<CleanupOperationItemPage>, ApiError> {
    let Query(query) = query.map_err(library::query_error)?;
    let limit = library::page_size(query.limit)?;
    let key = app.inventory_root_key().map_err(internal)?;
    if app
        .store
        .get(&job_id)
        .await
        .map_err(internal)?
        .is_none_or(|job| job.kind != JobKind::LibraryDelete)
        || app
            .store
            .root_key(&job_id)
            .await
            .map_err(internal)?
            .as_deref()
            != Some(key)
    {
        return Err(unavailable());
    }
    app.store
        .cleanup_operation_items(
            &job_id,
            &job_id,
            i64::from(query.offset.unwrap_or_default()),
            i64::from(limit),
        )
        .await
        .map(Json)
        .map_err(internal)
}
