//! Typed error surface for the SDK, mirroring the JS/Python/C# SDKs' error taxonomy.

use std::fmt;

/// Convenience alias used throughout the SDK.
pub type Result<T> = std::result::Result<T, CamundaError>;

/// Errors returned by the Camunda SDK.
///
/// Non-exhaustive: match with a wildcard arm. New variants are added as the SDK grows and
/// are not a breaking change.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum CamundaError {
    /// Configuration was invalid or incomplete (e.g. missing OAuth credentials).
    #[error("configuration error: {0}")]
    Config(String),

    /// Failed to obtain or refresh an authentication token.
    #[error("authentication error: {0}")]
    Auth(String),

    /// A network-level failure occurred (connection, TLS, timeout).
    #[error("network error: {0}")]
    Network(#[source] reqwest::Error),

    /// An I/O failure occurred (e.g. while streaming a multipart upload).
    #[error("I/O error: {0}")]
    Io(#[source] std::io::Error),

    /// The server returned a non-success HTTP status.
    #[error("API error: HTTP {status}{}", .body.as_ref().map(|b| format!(" — {b}")).unwrap_or_default())]
    Api {
        /// HTTP status code.
        status: u16,
        /// Response body, if any (often an RFC 7807 problem detail).
        body: Option<String>,
    },

    /// A **non-idempotent** call (`createProcessInstance`) failed after the request was
    /// sent, so it may or may not have been applied: HTTP 500/502/504, or a timeout or
    /// connection reset after sending. The SDK does not resend it (unless
    /// `retry_unknown_outcome` is on), because a resend could apply it twice. Reconcile
    /// before trying again, e.g. by searching for the process instance.
    #[error("outcome unknown: the request may have been applied: {source}")]
    OutcomeUnknown {
        /// The underlying failure (an [`CamundaError::Api`] or [`CamundaError::Network`]).
        #[source]
        source: Box<CamundaError>,
    },

    /// The server rejected an **initiating call** (`createProcessInstance`,
    /// `deployResource`, `publishMessage`, `broadcastSignal`) with backpressure: HTTP 429
    /// or 503. The call was not applied. By default the SDK sends it once and does not
    /// retry, so it keeps no hidden queue on the producer path: back off and try again,
    /// or shed the load. With `retry_initiation_backpressure` on, this is returned once the
    /// retry budget is spent.
    #[error("server backpressure: the initiating call was not applied: {source}")]
    ServerBackpressure {
        /// The server's answer (a [`CamundaError::Api`] with status 429 or 503).
        #[source]
        source: Box<CamundaError>,
    },

    /// A response payload could not be (de)serialized.
    #[error("serialization error: {0}")]
    Serialization(#[source] serde_json::Error),

    /// A domain-type or input constraint was violated before sending the request.
    #[error("validation error: {0}")]
    Validation(String),

    /// The client-side backpressure controller rejected the request to avoid
    /// unbounded memory growth (waiter queue at capacity).
    #[error("backpressure error: {0}")]
    Backpressure(String),

    /// An eventual-consistency polling helper timed out before its predicate was met.
    #[error("eventual consistency timeout: condition not met after {elapsed_ms}ms")]
    EventualConsistencyTimeout {
        /// How long polling ran before giving up, in milliseconds.
        elapsed_ms: u64,
    },

    /// A worker activated jobs with a lease but the server returned a job carrying no
    /// lease token.
    ///
    /// The specification declares the token present exactly when the activation sets the
    /// lease flag (see `present_when.rs`). A server that predates job leases, or one that
    /// ignores the flag, breaks that quietly: the worker would go on to complete, fail, or
    /// throw an error for the job with no token, so the engine could not fence the command
    /// against a superseded activation. The caller asked for fencing and would not be
    /// getting it, which is worth failing over rather than proceeding.
    #[error("lease not honored: activation for job {job_key} set `{request_flag}` but the server returned no lease token")]
    LeaseNotHonored {
        /// The key of the job that arrived without a lease token.
        job_key: String,
        /// The activation flag the specification couples the token to (`withLease`), read
        /// from the generated coupling table rather than hardcoded.
        request_flag: &'static str,
    },
}

impl CamundaError {
    pub(crate) fn config(msg: impl Into<String>) -> Self {
        CamundaError::Config(msg.into())
    }

    pub(crate) fn auth(msg: impl Into<String>) -> Self {
        CamundaError::Auth(msg.into())
    }

    /// The HTTP status code, if this is a [`CamundaError::Api`] error.
    pub fn status(&self) -> Option<u16> {
        match self {
            CamundaError::Api { status, .. } => Some(*status),
            CamundaError::OutcomeUnknown { source }
            | CamundaError::ServerBackpressure { source } => source.status(),
            _ => None,
        }
    }

    /// Whether this is a [`CamundaError::OutcomeUnknown`] error.
    pub fn is_outcome_unknown(&self) -> bool {
        matches!(self, CamundaError::OutcomeUnknown { .. })
    }

    /// Whether this is a [`CamundaError::ServerBackpressure`] error.
    pub fn is_server_backpressure(&self) -> bool {
        matches!(self, CamundaError::ServerBackpressure { .. })
    }
}

/// Convert a generated-client error into a [`CamundaError`].
///
/// The generated operations return `Error<T>` where `T` is the operation-specific
/// error enum. We collapse that into the SDK's typed taxonomy.
impl<T: fmt::Debug> From<camunda_orchestration_api_client::apis::Error<T>> for CamundaError {
    fn from(err: camunda_orchestration_api_client::apis::Error<T>) -> Self {
        use camunda_orchestration_api_client::apis::Error as GenError;
        match err {
            GenError::Reqwest(e) => CamundaError::Network(e),
            GenError::Serde(e) => CamundaError::Serialization(e),
            GenError::Io(e) => CamundaError::Io(e),
            GenError::ResponseError(content) => CamundaError::Api {
                status: content.status.as_u16(),
                body: Some(content.content),
            },
        }
    }
}

impl From<reqwest::Error> for CamundaError {
    fn from(e: reqwest::Error) -> Self {
        CamundaError::Network(e)
    }
}

impl From<serde_json::Error> for CamundaError {
    fn from(e: serde_json::Error) -> Self {
        CamundaError::Serialization(e)
    }
}
