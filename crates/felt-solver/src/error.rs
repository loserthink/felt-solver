//! Shared HTTP error body shape. Not part of the mirrored OpenAPI contract's
//! named schemas (the contract only documents response codes for 422), but
//! kept in one place so every 422 response has the same JSON shape: the
//! offending field name plus a human-readable message.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde::Serialize;

use crate::spot::ValidationError;

#[derive(Debug, Serialize)]
pub struct ErrorBody {
    pub field: String,
    pub message: String,
}

impl From<ValidationError> for ErrorBody {
    fn from(e: ValidationError) -> Self {
        Self {
            field: e.field,
            message: e.message,
        }
    }
}

pub struct ApiError {
    pub status: StatusCode,
    pub body: ErrorBody,
}

impl ApiError {
    pub fn validation(e: ValidationError) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: e.into(),
        }
    }

    pub fn not_found(key: &str) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            body: ErrorBody {
                field: "key".to_string(),
                message: format!("unknown key: {key}"),
            },
        }
    }

    pub fn over_budget(field: &str, message: String) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: ErrorBody {
                field: field.to_string(),
                message,
            },
        }
    }

    pub fn internal(message: String) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: ErrorBody {
                field: "internal".to_string(),
                message,
            },
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}
