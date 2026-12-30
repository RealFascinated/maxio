use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};

use crate::error::{S3Error, S3ErrorCode};
use crate::storage::StorageError;

/// Builds the `{"error": message}` body every console endpoint uses for failures.
pub(crate) fn error_response(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (
        status,
        Json(serde_json::json!({"error": message.to_string()})),
    )
        .into_response()
}

#[derive(Debug)]
pub enum ConsoleError {
    Storage(StorageError),
    BadRequest(String),
    Unauthorized(String),
    S3(S3Error),
}

impl IntoResponse for ConsoleError {
    fn into_response(self) -> Response {
        match self {
            Self::BadRequest(msg) => error_response(StatusCode::BAD_REQUEST, msg),
            Self::Unauthorized(msg) => error_response(StatusCode::UNAUTHORIZED, msg),
            Self::Storage(err) => storage_error_response(err),
            Self::S3(err) => s3_error_to_response(err),
        }
    }
}

pub(crate) fn storage_error_response(err: StorageError) -> Response {
    match &err {
        StorageError::NotFound(_) => error_response(StatusCode::NOT_FOUND, "Bucket not found"),
        StorageError::InvalidKey(_) => error_response(StatusCode::BAD_REQUEST, err),
        _ => error_response(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

/// Maps a storage error to the status the job and compression endpoints report:
/// missing is 404, an invalid key is 409, anything else is 500.
pub(crate) fn storage_status_error_response(err: StorageError) -> Response {
    let status = match err {
        StorageError::NotFound(_) => StatusCode::NOT_FOUND,
        StorageError::InvalidKey(_) => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_response(status, err)
}

pub(crate) fn s3_error_to_response(err: S3Error) -> Response {
    match err.code {
        S3ErrorCode::NoSuchBucket => error_response(StatusCode::NOT_FOUND, "Bucket not found"),
        S3ErrorCode::AccessDenied => error_response(StatusCode::FORBIDDEN, "Access Denied"),
        _ => error_response(err.code.status_code(), err.message),
    }
}
