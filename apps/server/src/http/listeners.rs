use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::header,
    response::IntoResponse,
    routing::get,
};

use super::{ApiError, ErrorBody, JobsQuery, internal, library};
use crate::{
    application::{Application, listeners::ListenerView},
    infrastructure::storage::listeners::ListenerBatch,
};

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/listeners", get(list))
        .route("/listeners/{id}/batches", get(batches))
}

#[utoipa::path(get, operation_id="list_listeners", path="/api/listeners", responses(
    (status=200, body=Vec<ListenerView>)))]
pub(super) async fn list(State(app): State<Application>) -> Result<impl IntoResponse, ApiError> {
    let listeners = app.listeners().await.map_err(internal)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(listeners)))
}

#[utoipa::path(get, operation_id="list_listener_batches", path="/api/listeners/{id}/batches",
    params(("id"=String, Path), JobsQuery),
    responses((status=200, body=Vec<ListenerBatch>), (status=400, body=ErrorBody)))]
pub(super) async fn batches(
    State(app): State<Application>,
    Path(id): Path<String>,
    query: Result<Query<JobsQuery>, QueryRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Query(query) = query.map_err(library::query_error)?;
    let limit = library::page_size(query.limit)?;
    let batches = app
        .listener_batches(&id, query.offset.unwrap_or_default(), limit)
        .await
        .map_err(internal)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(batches)))
}
