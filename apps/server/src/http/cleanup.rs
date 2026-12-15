use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use super::{ApiError, ErrorBody, internal, lookup};
use crate::{
    application::{Application, cleanup::PreviewError},
    domain::{
        cleanup::{CleanupFilter, CleanupMemberPage, CleanupPage, CleanupPreview},
        jobs::{Job, JobKind},
    },
};

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct Paging {
    offset: Option<u32>,
    limit: Option<u32>,
}

impl Paging {
    fn bounds(&self) -> Result<(i64, i64), ApiError> {
        let limit = self.limit.unwrap_or(100);
        if limit == 0 || limit > 500 {
            return Err(invalid_query());
        }
        Ok((self.offset.unwrap_or_default().into(), limit.into()))
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct ListQuery {
    offset: Option<u32>,
    limit: Option<u32>,
    search: Option<String>,
    category: Option<crate::domain::cleanup::CleanupCategory>,
    status: Option<crate::domain::cleanup::CleanupStatus>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct PreviewQuery {
    member_id: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct CleanupSelection {
    ids: Vec<String>,
}

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/jobs/{id}/cleanup/candidates", get(candidates))
        .route("/jobs/{id}/cleanup/selection", get(selection))
        .route(
            "/jobs/{id}/cleanup/candidates/{candidate}/members",
            get(members),
        )
        .route(
            "/jobs/{id}/cleanup/candidates/{candidate}/preview",
            get(preview),
        )
}

fn invalid_query() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_cleanup_query")
}

fn check_id(id: &str) -> Result<(), ApiError> {
    blake3::Hash::from_hex(id)
        .map(|_| ())
        .map_err(|_| invalid_query())
}

fn check_filter(filter: &CleanupFilter) -> Result<(), ApiError> {
    if filter
        .search
        .as_ref()
        .is_some_and(|text| text.len() > 4096 || text.contains('\0'))
    {
        return Err(invalid_query());
    }
    Ok(())
}

async fn cleanup_job(app: &Application, id: &str) -> Result<Job, ApiError> {
    let job = lookup(app, id).await?;
    if job.kind != JobKind::CleanupScan {
        return Err(ApiError(StatusCode::NOT_FOUND, "job_not_found"));
    }
    Ok(job)
}

#[utoipa::path(get, path="/api/jobs/{id}/cleanup/candidates", operation_id="list_cleanup_candidates",
    params(("id"=String, Path), ListQuery), responses(
    (status=200, body=CleanupPage), (status=400, body=ErrorBody), (status=404, body=ErrorBody)))]
pub(super) async fn candidates(
    State(app): State<Application>,
    Path(id): Path<String>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<CleanupPage>, ApiError> {
    let Query(query) = query.map_err(|_| invalid_query())?;
    let (offset, limit) = Paging {
        offset: query.offset,
        limit: query.limit,
    }
    .bounds()?;
    let filter = CleanupFilter {
        search: query.search,
        category: query.category,
        status: query.status,
    };
    check_filter(&filter)?;
    cleanup_job(&app, &id).await?;
    app.store
        .cleanup_candidates(&id, &filter, offset, limit)
        .await
        .map(Json)
        .map_err(internal)
}

/// Select candidates across all matching pages. Scan issues are never selectable.
#[utoipa::path(get, path="/api/jobs/{id}/cleanup/selection", operation_id="select_cleanup_candidates",
    params(("id"=String, Path), CleanupFilter), responses(
    (status=200, body=CleanupSelection), (status=400, body=ErrorBody), (status=404, body=ErrorBody)))]
pub(super) async fn selection(
    State(app): State<Application>,
    Path(id): Path<String>,
    query: Result<Query<CleanupFilter>, QueryRejection>,
) -> Result<Json<CleanupSelection>, ApiError> {
    let Query(filter) = query.map_err(|_| invalid_query())?;
    check_filter(&filter)?;
    cleanup_job(&app, &id).await?;
    let ids = app
        .store
        .cleanup_selection(&id, &filter)
        .await
        .map_err(internal)?;
    Ok(Json(CleanupSelection { ids }))
}

#[utoipa::path(get, path="/api/jobs/{id}/cleanup/candidates/{candidate}/members", operation_id="list_cleanup_members",
    params(("id"=String, Path), ("candidate"=String, Path), Paging), responses(
    (status=200, body=CleanupMemberPage), (status=400, body=ErrorBody), (status=404, body=ErrorBody)))]
pub(super) async fn members(
    State(app): State<Application>,
    Path((id, candidate)): Path<(String, String)>,
    query: Result<Query<Paging>, QueryRejection>,
) -> Result<Json<CleanupMemberPage>, ApiError> {
    let Query(query) = query.map_err(|_| invalid_query())?;
    let (offset, limit) = query.bounds()?;
    check_id(&candidate)?;
    cleanup_job(&app, &id).await?;
    app.store
        .cleanup_entry(&id, &candidate, None)
        .await
        .map_err(internal)?
        .ok_or(ApiError(
            StatusCode::NOT_FOUND,
            "cleanup_candidate_not_found",
        ))?;
    app.store
        .cleanup_members(&id, &candidate, offset, limit)
        .await
        .map(Json)
        .map_err(internal)
}

#[utoipa::path(get, path="/api/jobs/{id}/cleanup/candidates/{candidate}/preview", operation_id="get_cleanup_preview",
    params(("id"=String, Path), ("candidate"=String, Path), PreviewQuery), responses(
    (status=200, body=CleanupPreview), (status=400, body=ErrorBody),
    (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn preview(
    State(app): State<Application>,
    Path((id, candidate)): Path<(String, String)>,
    query: Result<Query<PreviewQuery>, QueryRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Query(query) = query.map_err(|_| invalid_query())?;
    check_id(&candidate)?;
    if let Some(member) = &query.member_id {
        check_id(member)?;
    }
    let job = cleanup_job(&app, &id).await?;
    let preview = app
        .cleanup_preview(&job, &candidate, query.member_id.as_deref())
        .await
        .map_err(|error| match error.downcast_ref::<PreviewError>() {
            Some(PreviewError::Unavailable) => {
                ApiError(StatusCode::NOT_FOUND, "cleanup_preview_unavailable")
            }
            Some(PreviewError::Changed) => {
                ApiError(StatusCode::CONFLICT, "cleanup_candidate_changed")
            }
            None => internal(error),
        })?;
    Ok((
        [
            (header::CACHE_CONTROL, "private, no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Json(preview),
    ))
}
