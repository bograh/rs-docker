use serde::{Deserialize, Serialize};

/// Machine-readable error category; each maps to one HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotFound,
    Conflict,
    Invalid,
    Internal,
}

impl ErrorCode {
    pub fn http_status(self) -> u16 {
        match self {
            ErrorCode::NotFound => 404,
            ErrorCode::Conflict => 409,
            ErrorCode::Invalid => 400,
            ErrorCode::Internal => 500,
        }
    }
}

/// The JSON body of every non-2xx API response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    /// Process exit code the CLI should use (126/127 when a command can't be executed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), exit_code: None }
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Invalid, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }
    pub fn with_exit_code(mut self, code: i32) -> Self {
        self.exit_code = Some(code);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_snake_case_code() {
        let e = ApiError::not_found("no such container: x");
        assert_eq!(serde_json::to_string(&e).unwrap(), r#"{"code":"not_found","message":"no such container: x"}"#);
    }

    #[test]
    fn maps_codes_to_http_status() {
        assert_eq!(ErrorCode::NotFound.http_status(), 404);
        assert_eq!(ErrorCode::Conflict.http_status(), 409);
        assert_eq!(ErrorCode::Invalid.http_status(), 400);
        assert_eq!(ErrorCode::Internal.http_status(), 500);
    }

    #[test]
    fn exit_code_is_omitted_when_none_and_roundtrips() {
        let plain = ApiError::invalid("bad");
        assert!(!serde_json::to_string(&plain).unwrap().contains("exit_code"));
        let e = ApiError::invalid("not found in PATH").with_exit_code(127);
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(json, r#"{"code":"invalid","message":"not found in PATH","exit_code":127}"#);
        assert_eq!(serde_json::from_str::<ApiError>(&json).unwrap(), e);
        let old: ApiError = serde_json::from_str(r#"{"code":"internal","message":"x"}"#).unwrap();
        assert_eq!(old.exit_code, None);
    }

    #[test]
    fn displays_message() {
        assert_eq!(ApiError::conflict("name in use").to_string(), "name in use");
    }
}
