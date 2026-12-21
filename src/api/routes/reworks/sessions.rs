use axum::{
    extract::{Extension, Path},
    http::{HeaderMap, StatusCode},
    routing::{delete, post},
    Json, Router,
};
use std::net::IpAddr;
use std::sync::Arc;

use crate::context::Context;
use crate::{
    api::error::{AppError, AppResult},
    usecases,
};

pub fn router() -> Router {
    Router::new()
        .route("/api/v1/reworks/sessions", post(create_session))
        .route("/api/v1/reworks/sessions/:session", delete(delete_session))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CreateSessionRequest {
    pub username: String,
    pub password_md5: String,
}

async fn create_session(
    Extension(ctx): Extension<Arc<Context>>,
    Json(request): Json<CreateSessionRequest>,
    // After Json, which needs the headers too: this extractor takes them.
    headers: HeaderMap,
) -> AppResult<Json<usecases::sessions::CreateSessionResponse>> {
    // nginx sets it to the visitor's address, and rework-frontend passes its visitor's on.
    let ip_addr: IpAddr = headers
        .get("x-real-ip")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .ok_or(AppError(StatusCode::BAD_REQUEST))?;
    let response =
        usecases::sessions::create(request.username, request.password_md5, ip_addr, ctx.clone())
            .await?;

    Ok(Json(response))
}

async fn delete_session(
    Extension(ctx): Extension<Arc<Context>>,
    Path(session): Path<String>,
) -> AppResult<()> {
    let _ = usecases::sessions::delete(session, ctx.clone()).await?;
    Ok(())
}
