//! Errors from a provider, sorted by what the caller should do about them.

use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Too many requests. Retry after a wait.
    RateLimited,
    /// The provider is busy or failed on its side. Retry.
    Unavailable,
    /// The connection failed or dropped. Retry.
    Network,
    /// The conversation no longer fits the model's context window. Compact, then retry.
    ContextOverflow,
    /// The key was rejected.
    Auth,
    /// The request itself was refused. Retrying the same request cannot help.
    Invalid,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LlmError {
    pub kind: ErrorKind,
    /// A sentence fit to show the user. Never contains the key.
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl LlmError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), retry_after: None }
    }

    pub fn retryable(&self) -> bool {
        matches!(self.kind, ErrorKind::RateLimited | ErrorKind::Unavailable | ErrorKind::Network)
    }

    /// Sorts an HTTP failure. `detail` is the provider's own message, when it sent one.
    pub fn from_status(status: u16, detail: &str, retry_after: Option<Duration>) -> Self {
        Self::from_status_with_code(status, None, detail, retry_after)
    }

    /// Sorts an HTTP failure when the provider also sent a structured error `code` or `type`
    /// (for example OpenAI's HTTP 429 `insufficient_quota`, which is non-retryable).
    pub fn from_status_with_code(
        status: u16,
        code: Option<&str>,
        detail: &str,
        retry_after: Option<Duration>,
    ) -> Self {
        let detail = detail.trim();
        let kind = if is_context_overflow(status, detail) {
            ErrorKind::ContextOverflow
        } else if is_quota_exhausted(code, detail) {
            ErrorKind::Invalid
        } else {
            match status {
                401 | 403 => ErrorKind::Auth,
                408 | 409 | 429 => ErrorKind::RateLimited,
                500..=599 => ErrorKind::Unavailable,
                _ => ErrorKind::Invalid,
            }
        };
        let message = match (kind, status, detail.is_empty()) {
            (ErrorKind::ContextOverflow, 413, _) => {
                "This chat is too large for this endpoint, so the provider rejected the request (HTTP 413). Start a new chat, or compact this one, then send again. Removing large attachments also helps.".to_string()
            }
            (ErrorKind::Auth, _, true) => "The provider rejected the API key.".to_string(),
            (ErrorKind::Auth, _, false) => format!("The provider rejected the API key: {detail}"),
            (_, _, true) => format!("The provider answered with HTTP {status}."),
            (_, _, false) => format!("The provider answered with HTTP {status}: {detail}"),
        };
        Self { kind, message, retry_after }
    }

    /// Sorts an error reported inside an otherwise successful stream.
    pub fn from_stream(error_type: &str, detail: &str) -> Self {
        let rate_limited = matches!(error_type.to_ascii_lowercase().as_str(), "rate_limit_error" | "rate_limit_exceeded" | "resource_exhausted");
        let kind = if is_context_overflow(if rate_limited { 429 } else { 400 }, detail) {
            ErrorKind::ContextOverflow
        } else if is_quota_exhausted(Some(error_type), detail) {
            ErrorKind::Invalid
        } else {
            match error_type.to_ascii_lowercase().as_str() {
                "rate_limit_error" | "rate_limit_exceeded" | "resource_exhausted" => ErrorKind::RateLimited,
                "overloaded_error" | "api_error" | "server_error" | "unavailable" | "internal" | "deadline_exceeded" => {
                    ErrorKind::Unavailable
                }
                "authentication_error" | "permission_error" | "unauthenticated" | "permission_denied" => ErrorKind::Auth,
                _ => ErrorKind::Invalid,
            }
        };
        let message =
            if detail.is_empty() { "The provider reported an error.".to_string() } else { detail.to_string() };
        Self { kind, message, retry_after: None }
    }
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Billing or credit exhaustion that retrying cannot fix (distinct from temporary RPM/TPM rate
/// limits such as Google's `RESOURCE_EXHAUSTED`).
fn is_quota_exhausted(code: Option<&str>, detail: &str) -> bool {
    if code.is_some_and(|code| code.eq_ignore_ascii_case("insufficient_quota")) {
        return true;
    }
    let detail = detail.to_ascii_lowercase();
    [
        "insufficient_quota",
        "exceeded your current quota",
        "credit balance is too low",
        "out of credits",
        "insufficient balance",
        "insufficient credits",
        "billing hard limit",
    ]
    .iter()
    .any(|needle| detail.contains(needle))
}

/// Whether the provider refused the request as too long for the model, which compaction fixes.
/// A rate limit is never one, whatever it says: "too many tokens per minute" is retried with
/// backoff, not answered by summarising the chat away.
fn is_context_overflow(status: u16, detail: &str) -> bool {
    if status == 413 {
        return true;
    }
    let detail = detail.to_ascii_lowercase();
    if status == 429 || is_rate_limit_wording(&detail) {
        return false;
    }
    [
        "prompt is too long",
        "context length",
        "context window",
        "context_length_exceeded",
        "maximum context",
        "too many tokens",
        "input is too long",
        "exceeds the model's maximum",
        "exceeds the maximum number of tokens",
        "token count exceeds",
        "input token count",
        "reduce the length of the messages",
        "request entity too large",
        "payload too large",
        "request_too_large",
        // llama.cpp, and servers that name their own context size.
        "available context size",
        "configured context size",
        // OpenRouter, xAI, z.ai, Kimi, DashScope.
        "maximum allowed input length",
        "maximum prompt length",
        "prompt exceeds max length",
        "model token limit",
        "context_window_exceeded",
        "range of input length",
        "token limit exceeded",
    ]
    .iter()
    .any(|needle| detail.contains(needle))
}

/// Words a rate limit or a busy server uses, which an overflow never does. `detail` is lowercase.
fn is_rate_limit_wording(detail: &str) -> bool {
    [
        "rate limit",
        "rate_limit",
        "ratelimit",
        "too many requests",
        "per minute",
        "tokens per min",
        "(tpm)",
        "throttl",
        "try again in",
        "overloaded",
    ]
    .iter()
    .any(|needle| detail.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_http_failures() {
        assert_eq!(LlmError::from_status(429, "slow down", None).kind, ErrorKind::RateLimited);
        assert_eq!(LlmError::from_status(529, "", None).kind, ErrorKind::Unavailable);
        assert_eq!(LlmError::from_status(401, "", None).kind, ErrorKind::Auth);
        assert_eq!(LlmError::from_status(400, "bad field", None).kind, ErrorKind::Invalid);
        assert_eq!(
            LlmError::from_status(400, "prompt is too long: 250000 tokens > 200000", None).kind,
            ErrorKind::ContextOverflow
        );
        assert_eq!(
            LlmError::from_status(400, "This model's maximum context length is 128000 tokens", None).kind,
            ErrorKind::ContextOverflow
        );
        assert_eq!(
            LlmError::from_status(400, "The input token count (1200000) exceeds the maximum number of tokens allowed", None).kind,
            ErrorKind::ContextOverflow
        );
        let too_large = LlmError::from_status(413, "<html>413 Request Entity Too Large</html>", None);
        assert_eq!(too_large.kind, ErrorKind::ContextOverflow);
        assert!(too_large.message.contains("HTTP 413"));
        assert!(!too_large.message.contains("<html>"));
    }

    #[test]
    fn a_rate_limit_is_never_an_overflow_and_more_servers_overflows_are_known() {
        let overflow = |status, detail| LlmError::from_status(status, detail, None).kind == ErrorKind::ContextOverflow;
        // Rate limits that talk about tokens are retried, not compacted.
        assert_eq!(LlmError::from_status(429, "Tokens per minute limit exceeded - too many tokens processed.", None).kind, ErrorKind::RateLimited);
        assert!(!overflow(400, "Rate limit reached: too many tokens per minute. Please try again in 20s."));
        assert_eq!(LlmError::from_stream("rate_limit_error", "too many tokens").kind, ErrorKind::RateLimited);
        assert_eq!(LlmError::from_stream("error", "prompt is too long: 9 > 8").kind, ErrorKind::ContextOverflow);
        for detail in [
            "the request exceeds the available context size, try increasing it",
            "This endpoint's maximum allowed input length of 131072 tokens was exceeded",
            "This model's maximum prompt length is 131072 but the request contains 140000 tokens.",
            "Prompt exceeds max length",
            "exceeded model token limit: 262144",
            "model_context_window_exceeded",
            "Range of input length should be [1, 98304]",
        ] {
            assert!(overflow(400, detail), "{detail}");
        }
    }

    #[test]
    fn sorts_google_and_quota_stream_errors() {
        assert_eq!(LlmError::from_stream("RESOURCE_EXHAUSTED", "quota").kind, ErrorKind::RateLimited);
        assert_eq!(LlmError::from_stream("UNAVAILABLE", "busy").kind, ErrorKind::Unavailable);
        assert_eq!(LlmError::from_stream("UNAUTHENTICATED", "bad key").kind, ErrorKind::Auth);
        assert_eq!(LlmError::from_stream("insufficient_quota", "out of credits").kind, ErrorKind::Invalid);
    }

    #[test]
    fn quota_exhaustion_429_is_not_retried_while_rate_limits_still_retry() {
        let openai_quota = LlmError::from_status_with_code(
            429,
            Some("insufficient_quota"),
            "You exceeded your current quota, please check your plan and billing details.",
            None,
        );
        assert_eq!(openai_quota.kind, ErrorKind::Invalid);
        assert!(!openai_quota.retryable());

        let credits = LlmError::from_status(429, "Your credit balance is too low to access the API.", None);
        assert_eq!(credits.kind, ErrorKind::Invalid);
        assert!(!credits.retryable());

        // Temporary per-minute quota limits (Google RESOURCE_EXHAUSTED) remain retryable.
        let gemini_rpm = LlmError::from_status_with_code(
            429,
            Some("RESOURCE_EXHAUSTED"),
            "Quota exceeded for quota metric 'Generate Content API requests per minute'",
            None,
        );
        assert_eq!(gemini_rpm.kind, ErrorKind::RateLimited);
        assert!(gemini_rpm.retryable());
    }

    #[test]
    fn only_transient_failures_retry() {
        assert!(LlmError::new(ErrorKind::Network, "").retryable());
        assert!(!LlmError::new(ErrorKind::ContextOverflow, "").retryable());
        assert!(!LlmError::new(ErrorKind::Invalid, "").retryable());
    }
}
