pub mod app_info;
pub mod app_service;
pub mod core;
pub mod extract;
pub mod platform;
pub mod ui;

/// Unified error type across extraction, platform I/O, and installation orchestration.
#[derive(Debug, thiserror::Error)]
pub enum LooseleafError {
    /// Operation was cancelled by the user.
    #[error("operation was cancelled")]
    Cancelled,
    /// Underlying filesystem or stream I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Archive path or symlink violated containment rules.
    #[error("unsafe package path: {0}")]
    UnsafePath(#[from] crate::core::safety::PathSafetyError),
    /// Package format, parsing, manifest, CLI conflict, Trash, or validation failure.
    #[error("{0}")]
    Message(String),
}
