use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

#[derive(Debug, Clone, Copy)]
pub struct Error(pub StatusCode, pub &'static str);
pub type Result<T> = std::result::Result<T, Error>;

pub fn bad(msg: &'static str) -> Error {
    Error(StatusCode::BAD_REQUEST, msg)
}
pub const AUTH: Error = Error(StatusCode::UNAUTHORIZED, "Invalid or missing credentials");
pub const FORBIDDEN: Error = Error(StatusCode::FORBIDDEN, "Access denied");
pub const MISSING: Error = Error(StatusCode::NOT_FOUND, "Resource not found");
pub const BUSY: Error = Error(
    StatusCode::TOO_MANY_REQUESTS,
    "Rate or concurrency limit reached",
);
pub const INTERNAL: Error = Error(StatusCode::INTERNAL_SERVER_ERROR, "Internal error");
pub const UPSTREAM: Error = Error(StatusCode::BAD_GATEWAY, "Upstream request failed");
impl From<sqlx::Error> for Error {
    fn from(err: sqlx::Error) -> Self {
        if matches!(err, sqlx::Error::RowNotFound) {
            return MISSING;
        }
        match &err {
            sqlx::Error::Database(e) => eprintln!("storage failure: {:?}", e.code()),
            sqlx::Error::ColumnDecode { index, .. } => {
                eprintln!("storage column decoding failed at {index}")
            }
            _ => eprintln!("storage failure: {:?}", std::mem::discriminant(&err)),
        }
        INTERNAL
    }
}
impl Error {
    pub fn render(self, google: bool) -> Response {
        let code = self.0.as_u16();
        let (kind, status) = match code {
            400 | 413 | 415 => ("invalid_request_error", "INVALID_ARGUMENT"),
            401 => ("authentication_error", "UNAUTHENTICATED"),
            403 => ("permission_error", "PERMISSION_DENIED"),
            404 => ("not_found_error", "NOT_FOUND"),
            429 => ("rate_limit_error", "RESOURCE_EXHAUSTED"),
            503 => ("overloaded_error", "UNAVAILABLE"),
            _ => ("api_error", "INTERNAL"),
        };
        let body = if google {
            json!({"error":{"code":code,"status":status,"message":self.1}})
        } else {
            json!({"type":"error","code":code,"message":self.1,"error":{"type":kind,"message":self.1}})
        };
        (self.0, Json(body)).into_response()
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        self.render(false)
    }
}
