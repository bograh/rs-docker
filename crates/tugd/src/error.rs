//! Mapping engine errors to `ApiError` responses.
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use tug_api::ApiError;
use tug_image::ImageError;
use tug_runtime::RuntimeError;

/// An `ApiError` as an axum response: status from its code, JSON body.
#[derive(Debug)]
pub struct ApiErr(pub ApiError);

impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.0.code.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self.0)).into_response()
    }
}

impl From<ApiError> for ApiErr {
    fn from(e: ApiError) -> Self {
        Self(e)
    }
}

impl From<ImageError> for ApiErr {
    fn from(e: ImageError) -> Self {
        Self(e.into())
    }
}

impl From<RuntimeError> for ApiErr {
    fn from(e: RuntimeError) -> Self {
        Self(runtime_error(&e))
    }
}

impl From<std::io::Error> for ApiErr {
    fn from(e: std::io::Error) -> Self {
        Self(ApiError::internal(e.to_string()))
    }
}

pub fn runtime_error(e: &RuntimeError) -> ApiError {
    match e {
        RuntimeError::NotRunning => ApiError::conflict("container is not running"),
        RuntimeError::InvalidSpec(_) | RuntimeError::InvalidRequest(_) => ApiError::invalid(e.to_string()),
        RuntimeError::Setup(s) => ApiError::invalid(e.to_string()).with_exit_code(s.exit_code()),
        _ => ApiError::internal(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tug_api::ErrorCode;
    use tug_runtime::SetupError;

    #[test]
    fn runtime_errors_map_to_codes() {
        let e = runtime_error(&RuntimeError::NotRunning);
        assert_eq!((e.code, e.code.http_status()), (ErrorCode::Conflict, 409));
        assert_eq!(e.message, "container is not running");

        let e = runtime_error(&RuntimeError::Setup(SetupError::not_found("nope")));
        assert_eq!((e.code, e.code.http_status(), e.exit_code), (ErrorCode::Invalid, 400, Some(127)));

        let e = runtime_error(&RuntimeError::InvalidSpec("bad".into()));
        assert_eq!(e.code, ErrorCode::Invalid);
        let e = runtime_error(&RuntimeError::Protocol("eof".into()));
        assert_eq!(e.code, ErrorCode::Internal);
    }

    #[test]
    fn api_err_response_has_status() {
        let r = ApiErr(ApiError::not_found("x")).into_response();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
}
