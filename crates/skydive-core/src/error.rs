use crate::model::ConfirmationRequest;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, SkydiveError>;

/// Structured domain error shared across kernel, adapters, daemon, and MCP.
#[derive(Debug, Error, Clone, Serialize, Deserialize)]
#[serde(tag = "code", content = "details", rename_all = "snake_case")]
pub enum SkydiveError {
    #[error("emergency stop is active; completed {completed_steps} step(s) before abort")]
    EmergencyStopped { completed_steps: usize },

    #[error("confirmation required: {0:?}")]
    ConfirmationRequired(ConfirmationRequest),

    #[error("invalid or expired approval token: {0}")]
    InvalidApprovalToken(String),

    #[error("blocked by safety policy: {0}")]
    PolicyBlocked(String),

    #[error("element not found: {0}")]
    ElementNotFound(String),

    #[error("backend unavailable: {0}")]
    BackendUnavailable(String),

    #[error("operation timed out: {0}")]
    Timeout(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("I/O or transport error: {0}")]
    Io(String),
}
