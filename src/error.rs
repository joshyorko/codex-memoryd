//! Stable error model for the provider (SPEC §14).
//!
//! Every fallible provider operation returns [`Error`], which carries a stable
//! machine-readable [`ErrorCode`] plus a human-readable message. The HTTP layer
//! maps these onto the response envelope and an appropriate status code.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Stable error codes. These are part of the provider contract and MUST remain
/// stable across minor versions (SPEC §14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    MissingProfile,
    MissingWorkspace,
    UnknownProfile,
    UnknownWorkspace,
    StorageUnavailable,
    PolicyDenied,
    SecretDetected,
    AuthMissing,
    OperationConflict,
    ProfileBoundaryDenied,
    SyncSourceInvalid,
    NotFound,
    UnsupportedVersion,
    BundleIntegrityFailed,
    BundleSchemaUnsupported,
    BundleRequiredFeatureUnsupported,
    BundleUnsafeMember,
    BundleDuplicateIdentity,
    BundleMissingDependency,
    BundleLimitExceeded,
    BundlePolicyDenied,
    BundlePlanStale,
    BundleLocalOnly,
    InternalError,
}

impl ErrorCode {
    /// The string form used on the wire and in logs.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::InvalidRequest => "invalid_request",
            ErrorCode::MissingProfile => "missing_profile",
            ErrorCode::MissingWorkspace => "missing_workspace",
            ErrorCode::UnknownProfile => "unknown_profile",
            ErrorCode::UnknownWorkspace => "unknown_workspace",
            ErrorCode::StorageUnavailable => "storage_unavailable",
            ErrorCode::PolicyDenied => "policy_denied",
            ErrorCode::SecretDetected => "secret_detected",
            ErrorCode::AuthMissing => "auth_missing",
            ErrorCode::OperationConflict => "operation_conflict",
            ErrorCode::ProfileBoundaryDenied => "profile_boundary_denied",
            ErrorCode::SyncSourceInvalid => "sync_source_invalid",
            ErrorCode::NotFound => "not_found",
            ErrorCode::UnsupportedVersion => "unsupported_version",
            ErrorCode::BundleIntegrityFailed => "bundle_integrity_failed",
            ErrorCode::BundleSchemaUnsupported => "bundle_schema_unsupported",
            ErrorCode::BundleRequiredFeatureUnsupported => "bundle_required_feature_unsupported",
            ErrorCode::BundleUnsafeMember => "bundle_unsafe_member",
            ErrorCode::BundleDuplicateIdentity => "bundle_duplicate_identity",
            ErrorCode::BundleMissingDependency => "bundle_missing_dependency",
            ErrorCode::BundleLimitExceeded => "bundle_limit_exceeded",
            ErrorCode::BundlePolicyDenied => "bundle_policy_denied",
            ErrorCode::BundlePlanStale => "bundle_plan_stale",
            ErrorCode::BundleLocalOnly => "bundle_local_only",
            ErrorCode::InternalError => "internal_error",
        }
    }

    /// Recommended HTTP status for this error code.
    pub fn http_status(self) -> u16 {
        match self {
            ErrorCode::InvalidRequest | ErrorCode::MissingProfile | ErrorCode::MissingWorkspace => {
                400
            }
            ErrorCode::UnknownProfile | ErrorCode::UnknownWorkspace | ErrorCode::NotFound => 404,
            ErrorCode::AuthMissing => 401,
            ErrorCode::OperationConflict => 409,
            ErrorCode::PolicyDenied
            | ErrorCode::SecretDetected
            | ErrorCode::ProfileBoundaryDenied => 422,
            ErrorCode::SyncSourceInvalid => 400,
            ErrorCode::UnsupportedVersion => 400,
            ErrorCode::BundleIntegrityFailed
            | ErrorCode::BundleSchemaUnsupported
            | ErrorCode::BundleRequiredFeatureUnsupported
            | ErrorCode::BundleUnsafeMember
            | ErrorCode::BundleDuplicateIdentity
            | ErrorCode::BundleMissingDependency
            | ErrorCode::BundleLimitExceeded
            | ErrorCode::BundlePolicyDenied
            | ErrorCode::BundlePlanStale
            | ErrorCode::BundleLocalOnly => 422,
            ErrorCode::StorageUnavailable => 503,
            ErrorCode::InternalError => 500,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The provider error type. Carries a stable code and a message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn storage(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::StorageUnavailable, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InternalError, message)
    }

    pub fn policy(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::PolicyDenied, message)
    }

    pub fn secret(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::SecretDetected, message)
    }

    pub fn profile_boundary(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ProfileBoundaryDenied, message)
    }

    pub fn auth_missing(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::AuthMissing, message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}

/// SQLite errors collapse to `storage_unavailable` unless they are an explicit
/// "not found", which is mapped at the call site.
impl From<rusqlite::Error> for Error {
    fn from(err: rusqlite::Error) -> Self {
        Error::storage(format!("sqlite: {err}"))
    }
}

impl From<r2d2::Error> for Error {
    fn from(err: r2d2::Error) -> Self {
        Error::storage(format!("connection pool: {err}"))
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Error::invalid_request(format!("json: {err}"))
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Error::new(ErrorCode::SyncSourceInvalid, format!("io: {err}"))
    }
}

/// Convenience alias used across the crate.
pub type Result<T> = std::result::Result<T, Error>;
