//! This distribution only serves the local HTTP API and a discovery document.
use crate::error::{ApiError, Result};
use axum::{
    Json,
    http::{HeaderMap, Method},
    response::{IntoResponse, Response},
};

pub const HAS_UI: bool = false;
pub async fn serve(path: &str, method: &Method, _headers: &HeaderMap) -> Result<Response> {
    if path == "/" && matches!(*method, Method::GET | Method::HEAD) {
        return Ok(Json(serde_json::json!({"service":"music","api":"/api/v1","version":env!("CARGO_PKG_VERSION")})).into_response());
    }
    Err(ApiError::missing())
}
