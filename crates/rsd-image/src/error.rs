use rsd_api::ApiError;

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("invalid reference {0:?}: {1}")]
    InvalidReference(String, &'static str),
    #[error("invalid digest {0:?}")]
    InvalidDigest(String),
    #[error("digest mismatch: expected {expected}, got {actual}")]
    DigestMismatch { expected: String, actual: String },
    #[error("no such image: {0}")]
    NotFound(String),
    #[error("ambiguous image reference {0:?}")]
    Ambiguous(String),
    #[error("no manifest for platform {0}")]
    NoMatchingPlatform(String),
    #[error("unsupported manifest media type {0:?}")]
    UnsupportedMediaType(String),
    #[error("image store {} is locked by another process", .0.display())]
    StoreLocked(std::path::PathBuf),
    #[error("registry error: {0}")]
    Registry(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = ImageError> = std::result::Result<T, E>;

impl From<ImageError> for ApiError {
    fn from(e: ImageError) -> Self {
        let msg = e.to_string();
        match e {
            ImageError::NotFound(_) => ApiError::not_found(msg),
            ImageError::Ambiguous(_) => ApiError::conflict(msg),
            ImageError::StoreLocked(_) => ApiError::conflict(msg),
            ImageError::InvalidReference(..)
            | ImageError::InvalidDigest(_)
            | ImageError::NoMatchingPlatform(_)
            | ImageError::UnsupportedMediaType(_) => ApiError::invalid(msg),
            _ => ApiError::internal(msg),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsd_api::ErrorCode;

    #[test]
    fn maps_to_api_error_codes() {
        assert_eq!(ApiError::from(ImageError::NotFound("x".into())).code, ErrorCode::NotFound);
        assert_eq!(ApiError::from(ImageError::Ambiguous("ab".into())).code, ErrorCode::Conflict);
        assert_eq!(ApiError::from(ImageError::InvalidDigest("z".into())).code, ErrorCode::Invalid);
        assert_eq!(ApiError::from(ImageError::InvalidReference("A".into(), "uppercase")).code, ErrorCode::Invalid);
        assert_eq!(ApiError::from(ImageError::Registry("boom".into())).code, ErrorCode::Internal);
    }

    #[test]
    fn platform_and_media_type_errors_are_invalid() {
        assert_eq!(ApiError::from(ImageError::NoMatchingPlatform("linux/s390x".into())).code, ErrorCode::Invalid);
        assert_eq!(ApiError::from(ImageError::UnsupportedMediaType("x".into())).code, ErrorCode::Invalid);
        assert_eq!(ApiError::from(ImageError::StoreLocked("/var/lib/rsd/lock".into())).code, ErrorCode::Conflict);
    }
}
