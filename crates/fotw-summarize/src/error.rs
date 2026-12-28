//! The summarization error taxonomy.
//!
//! Mirrors the shape of `fotw_stt::SttError`: the layer above reacts to the
//! class, never to a provider's status code. The one variant worth reading
//! twice is [`SummarizeError::CitationsWithStructuredOutput`] — that
//! combination is a **400 from the Anthropic API** (spec 8.4), so we refuse it
//! locally rather than spend a round trip discovering it.

use thiserror::Error;

/// Everything that can go wrong between a transcript and a summary.
#[derive(Debug, Error)]
pub enum SummarizeError {
    /// Citations and `output_config.format` were requested on the same call.
    ///
    /// Server-side this is an HTTP 400. It is a *programming* error, not a
    /// runtime condition: the two-call pipeline (spec 8.4) exists precisely
    /// because the two features are mutually exclusive, so reaching this means
    /// a caller collapsed Call A and Call B into one.
    #[error(
        "citations and structured output are mutually exclusive on this provider (HTTP 400); \
         use the two-call pipeline (spec 8.4)"
    )]
    CitationsWithStructuredOutput,

    /// A capability the request needs is not offered by the adapter.
    ///
    /// Carries the flag name so the message names the *capability*, never the
    /// provider — the spec 8.2 rule that downstream code branches on
    /// capabilities applies to error messages too.
    #[error("adapter does not support the required capability `{capability}`")]
    UnsupportedCapability {
        /// The capability flag that was required but absent.
        capability: &'static str,
    },

    /// The transcript does not fit even the chunked path.
    #[error("transcript needs {needed} tokens but the adapter's usable context is {usable}")]
    ContextOverflow {
        /// Tokens the transcript is estimated to need.
        needed: usize,
        /// Tokens the adapter can actually use.
        usable: usize,
    },

    /// The transport failed before an HTTP status existed: DNS, TLS, reset.
    #[error("transport failure: {0}")]
    Transport(String),

    /// The provider answered with a non-2xx status.
    #[error("provider returned HTTP {status}: {body}")]
    Http {
        /// The HTTP status code.
        status: u16,
        /// The response body, truncated by the transport if it was large.
        body: String,
    },

    /// The provider's response did not have the shape the adapter expects.
    #[error("could not decode provider response: {0}")]
    Decode(String),

    /// The model emitted something that is not valid against the schema we
    /// sent. Distinct from [`SummarizeError::Decode`] because it is the
    /// *model's* failure rather than the adapter's: a decode failure is a bug
    /// in this crate, this one is a bad answer to a well-formed request.
    ///
    /// Not retried. Since #75 `pipeline::extract_all` collects the detail as a
    /// warning and finishes without that chunk's structured half, because a
    /// chunked meeting where one chunk answered badly is still a summary the
    /// user wants.
    #[error("model output did not match the extraction schema: {0}")]
    SchemaViolation(String),

    /// The response stopped for a reason that means the content is incomplete.
    ///
    /// SUM-10: check `stop_reason` before reading `content`. A `max_tokens`
    /// stop leaves a truncated markdown document that would otherwise be
    /// rendered as if it were finished.
    #[error("generation stopped early: {0}")]
    Truncated(String),

    /// The answer reached the output length limit, and the engine is ready for
    /// another call. Apart from [`Self::Truncated`] because asking about less
    /// of the meeting can succeed. The cut answer itself is never used.
    #[error("generation stopped early: {0}")]
    OutputLimit(String),

    /// The model finished normally but wrote no prose — the reply was empty or
    /// whitespace (#334).
    ///
    /// An error rather than an empty summary: a blank document stored as a new
    /// version would bury the previous good one and be reported as success,
    /// while saying nothing at all about the meeting. Coverage cannot catch it
    /// either, because zero claims measures as fully grounded.
    #[error(
        "the summary engine returned an empty reply, so no summary was saved; \
         the transcript is unchanged and can be summarised again"
    )]
    EmptyResponse,
}

impl SummarizeError {
    /// Whether retrying the identical request could plausibly succeed.
    ///
    /// **Nothing calls this yet** (#89). It was written for a daemon-side retry
    /// wrapper that was never built, and the one variant it would have caught
    /// most often — [`SchemaViolation`](Self::SchemaViolation) — is handled
    /// softly by the pipeline instead since #75. It is kept because it is the
    /// half of the taxonomy that says *what a class means*, the same shape
    /// `fotw_stt::SttErrorClass::is_retryable` has and does have callers, and
    /// the tests below are the contract a future caller inherits.
    ///
    /// Deliberately conservative: a mutually-exclusive-features error is never
    /// retryable, because the request is wrong and will be wrong again.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            // A blank reply to a well-formed request is the model's bad
            // answer, like a schema violation: the same request can come back
            // with prose.
            Self::Transport(_) | Self::SchemaViolation(_) | Self::EmptyResponse => true,
            Self::Http { status, .. } => *status == 429 || *status >= 500,
            Self::CitationsWithStructuredOutput
            | Self::UnsupportedCapability { .. }
            | Self::ContextOverflow { .. }
            | Self::Decode(_)
            | Self::Truncated(_)
            | Self::OutputLimit(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutually_exclusive_features_are_never_retryable() {
        assert!(!SummarizeError::CitationsWithStructuredOutput.is_retryable());
    }

    #[test]
    fn an_empty_reply_is_retryable() {
        assert!(SummarizeError::EmptyResponse.is_retryable());
    }

    #[test]
    fn rate_limit_and_server_errors_are_retryable_but_bad_request_is_not() {
        assert!(
            SummarizeError::Http {
                status: 429,
                body: String::new()
            }
            .is_retryable()
        );
        assert!(
            SummarizeError::Http {
                status: 503,
                body: String::new()
            }
            .is_retryable()
        );
        assert!(
            !SummarizeError::Http {
                status: 400,
                body: String::new()
            }
            .is_retryable()
        );
    }
}
