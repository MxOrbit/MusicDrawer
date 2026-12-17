use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use utoipa::ToSchema;

use super::{
    ApiError, Application, ErrorBody, SELECTION_BODY_LIMIT, internal,
    library::{self, BrowseQuery},
};
use crate::domain::{diagnostics::JobDiagnostic, inventory::RetrySelectionError};

#[cfg(test)]
#[path = "job_diagnostics_tests.rs"]
mod tests;

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RetrySelection {
    /// The exact, nonempty set of selected inventory file IDs.
    ids: Vec<String>,
}

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/jobs/{id}/diagnostics", get(job_diagnostics))
        .route(
            "/jobs/{id}/retry-selection",
            post(job_retry_selection).layer(SELECTION_BODY_LIMIT),
        )
}

pub(super) fn validate_ids(ids: &[String]) -> Result<(), ApiError> {
    let mut seen = HashSet::with_capacity(ids.len());
    if ids.is_empty()
        || ids
            .iter()
            .any(|id| uuid::Uuid::parse_str(id).is_err() || !seen.insert(id))
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_selection"));
    }
    Ok(())
}

pub(super) fn selection_error(error: anyhow::Error) -> ApiError {
    match error.downcast_ref::<RetrySelectionError>() {
        Some(RetrySelectionError::JobNotFound) => ApiError(StatusCode::NOT_FOUND, "job_not_found"),
        Some(RetrySelectionError::SelectionChanged) => {
            ApiError(StatusCode::CONFLICT, "selection_changed")
        }
        None => internal(error),
    }
}

/// Read a page of result rows and their recorded file diagnostics from the same snapshot.
#[utoipa::path(get, path="/api/jobs/{id}/diagnostics", params(("id"=String, Path), BrowseQuery),
    responses((status=200, body=Vec<JobDiagnostic>, headers(
        ("X-Diagnostics-Snapshot" = String, description="Opaque revision for comparing pages of the same job export")
    )), (status=400, body=ErrorBody),
        (status=404, body=ErrorBody)))]
pub(super) async fn job_diagnostics(
    State(app): State<Application>,
    Path(id): Path<String>,
    query: Result<Query<BrowseQuery>, QueryRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Query(query) = query.map_err(library::query_error)?;
    let (filter, offset, limit) = query.page()?;
    let root = app.inventory_root_key().map_err(internal)?;
    let page = app
        .store
        .job_diagnostics(root, &id, &filter, offset, limit)
        .await
        .map_err(internal)?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "job_not_found"))?;
    Ok((
        [
            (header::CACHE_CONTROL.as_str(), "no-store".to_string()),
            ("x-diagnostics-snapshot", page.snapshot),
        ],
        Json(page.rows),
    ))
}

/// Check the complete selection before opening a new task form.
#[utoipa::path(post, path="/api/jobs/{id}/retry-selection", params(("id"=String, Path)),
    request_body=RetrySelection,
    responses((status=200, body=RetrySelection), (status=400, body=ErrorBody),
        (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn job_retry_selection(
    State(app): State<Application>,
    Path(id): Path<String>,
    input: Result<Json<RetrySelection>, JsonRejection>,
) -> Result<Json<RetrySelection>, ApiError> {
    let Json(selection) = input.map_err(library::selection_error)?;
    validate_ids(&selection.ids)?;
    let root = app.inventory_root_key().map_err(internal)?;
    app.store
        .review_job_retry_selection(root, &id, &selection.ids)
        .await
        .map_err(selection_error)?;
    Ok(Json(selection))
}
