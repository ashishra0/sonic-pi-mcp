//! Domain errors with stable, machine-readable codes.
//!
//! The `code` strings are part of the public contract: agents and scripts may match on them,
//! so never rename an existing variant's serialized form.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    /// The request itself is invalid (empty code, too large, NUL byte, ...).
    InvalidInput,
    /// The code uses host-access APIs blocked by the default guard rail.
    PolicyViolation,
    /// No Sonic Pi runtime process or credentials could be found.
    SonicPiNotRunning,
    /// Sonic Pi was found but did not answer the handshake probe.
    HandshakeFailed,
    /// Sonic Pi rejected our token (it restarted since we discovered it).
    StaleCredentials,
    /// The OSC packet could not be sent.
    TransportError,
    /// Too many requests are waiting for acknowledgements.
    Busy,
    /// Sonic Pi could not compile the code.
    RubySyntaxError,
    /// Sonic Pi raised an error while evaluating the code.
    RubyRuntimeError,
    /// Sonic Pi's log directory or files could not be read.
    LogUnavailable,
    /// The Ruby syntax checker (Sonic Pi's bundled Ruby) is not available.
    ValidatorUnavailable,
    /// Invalid command-line or environment configuration.
    ConfigInvalid,
    /// The Sonic Pi installation's metadata could not be read.
    KnowledgeUnavailable,
    /// No synth, effect, sample, function or example with that name.
    NotFound,
    /// A bug in this server (e.g. a task panicked). Please report it.
    Internal,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "INVALID_INPUT",
            Self::PolicyViolation => "POLICY_VIOLATION",
            Self::SonicPiNotRunning => "SONIC_PI_NOT_RUNNING",
            Self::HandshakeFailed => "HANDSHAKE_FAILED",
            Self::StaleCredentials => "STALE_CREDENTIALS",
            Self::TransportError => "TRANSPORT_ERROR",
            Self::Busy => "BUSY",
            Self::RubySyntaxError => "RUBY_SYNTAX_ERROR",
            Self::RubyRuntimeError => "RUBY_RUNTIME_ERROR",
            Self::LogUnavailable => "LOG_UNAVAILABLE",
            Self::ValidatorUnavailable => "VALIDATOR_UNAVAILABLE",
            Self::ConfigInvalid => "CONFIG_INVALID",
            Self::KnowledgeUnavailable => "KNOWLEDGE_UNAVAILABLE",
            Self::NotFound => "NOT_FOUND",
            Self::Internal => "INTERNAL",
        }
    }
}

/// An error that is safe to show to users and agents: no secrets, always actionable.
#[derive(Debug, Clone, PartialEq, thiserror::Error, Serialize)]
#[error("{}: {message}", code.as_str())]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialized_code_matches_as_str() {
        for code in [
            ErrorCode::InvalidInput,
            ErrorCode::PolicyViolation,
            ErrorCode::SonicPiNotRunning,
            ErrorCode::HandshakeFailed,
            ErrorCode::StaleCredentials,
            ErrorCode::TransportError,
            ErrorCode::Busy,
            ErrorCode::RubySyntaxError,
            ErrorCode::RubyRuntimeError,
            ErrorCode::LogUnavailable,
            ErrorCode::ValidatorUnavailable,
            ErrorCode::ConfigInvalid,
            ErrorCode::KnowledgeUnavailable,
            ErrorCode::NotFound,
        ] {
            assert_eq!(serde_json::to_value(code).unwrap(), code.as_str());
        }
    }
}
