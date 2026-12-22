//! What a handler answers when it does not answer 2xx.
//!
//! Two kinds of "no", and the routes have always told them apart:
//!
//! * `Refused(status)`: the handler decided (a bad address, a body that fails validation, a graph that cannot be read). A bare status, no body.
//! * `Failed(error)`: something under the handler failed (the database, the cache, the engine). The crate's `Error` type answers: its status, a stable `code`, a generic
//!   message (never the internal detail) and, for a 429, `Retry-After`. A pool that is out of connections is a 503, a timeout a 504, anything else a 500.
//!
//! Handlers return `Result<_, ApiError>`: `?` on a `StatusCode` refuses, `.map_err(|e| ApiError::failed("record interaction", e))` fails, and the failure is logged once, by
//! this type, with the operation's name.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::error::Error;

#[derive(Debug)]
pub(super) enum ApiError {
    Refused(StatusCode),
    Failed { during: &'static str, error: Error },
}

impl ApiError {
    /// A failure under the handler while it was doing `during` ("record interaction"). Takes any error a callee returns (`anyhow`, `sqlx`, the crate's `Error`).
    pub(super) fn failed(during: &'static str, source: impl Into<anyhow::Error>) -> Self {
        ApiError::Failed { during, error: classify(source.into()) }
    }
}

impl From<StatusCode> for ApiError {
    fn from(status: StatusCode) -> Self {
        ApiError::Refused(status)
    }
}

/// Which `Error` a failure is. Only what the `Error` type answers better than a bare 500 is promoted: an exhausted pool (503), and an `Error` already carried in the chain
/// whose status is a server error or a 429. Anything else stays a 500, as it always was (a `RowNotFound` deep in a callee is not a 404 for the caller).
fn classify(e: anyhow::Error) -> Error {
    let pool_timed_out = e.chain().any(|cause| matches!(cause.downcast_ref::<sqlx::Error>(), Some(sqlx::Error::PoolTimedOut)));
    if pool_timed_out {
        return Error::PoolExhausted;
    }
    match e.downcast::<Error>() {
        Ok(error) if error.status_code().is_server_error() || error.status_code() == StatusCode::TOO_MANY_REQUESTS => error,
        Ok(error) => Error::Other(anyhow::Error::new(error)),
        Err(e) => Error::Other(e),
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            ApiError::Refused(status) => status.into_response(),
            ApiError::Failed { during, error } => {
                error.log_if_server_error(Some(during));
                error.client_response()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn answer(e: ApiError) -> (StatusCode, String) {
        let res = e.into_response();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn a_refusal_is_a_bare_status() {
        assert_eq!(answer(StatusCode::BAD_REQUEST.into()).await, (StatusCode::BAD_REQUEST, String::new()));
        assert_eq!(answer(StatusCode::SERVICE_UNAVAILABLE.into()).await, (StatusCode::SERVICE_UNAVAILABLE, String::new()));
    }

    #[tokio::test]
    async fn an_ordinary_failure_is_a_500_with_a_generic_body() {
        let (status, body) = answer(ApiError::failed("do a thing", anyhow::anyhow!("password=hunter2 at db.internal"))).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!body.contains("hunter2") && !body.contains("db.internal"), "{body}");
        assert!(body.contains("An internal error occurred") && body.contains("INTERNAL_ERROR"), "{body}");
    }

    #[tokio::test]
    async fn an_exhausted_pool_is_a_503_even_under_context() {
        use anyhow::Context;
        let wrapped: anyhow::Result<()> = Err(sqlx::Error::PoolTimedOut).context("loading preferences");
        let (status, body) = answer(ApiError::failed("get preferences", wrapped.unwrap_err())).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("Service temporarily unavailable") && body.contains("DATABASE_ERROR"), "{body}");
        let (status, _) = answer(ApiError::failed("get preferences", sqlx::Error::PoolTimedOut)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn a_timeout_or_a_429_carried_in_the_chain_keeps_its_status() {
        let (status, body) = answer(ApiError::failed("x", Error::QueryTimeout { timeout_ms: 8000 })).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(!body.contains("8000"), "{body}");
        let res = ApiError::failed("x", Error::TooManyRequests { retry_after_secs: 7 }).into_response();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(res.headers().get("retry-after").unwrap(), "7");
    }

    /// A 4xx `Error` deep in a callee is still a server failure for THIS caller: it never leaks as a 404 or a 400 the caller did not earn.
    #[tokio::test]
    async fn a_client_error_from_below_stays_a_500() {
        for deep in [Error::not_found("post", "1"), Error::bad_request("nope"), Error::Unauthorized { message: "x".into() }] {
            let (status, body) = answer(ApiError::failed("x", deep)).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        }
        let (status, _) = answer(ApiError::failed("x", sqlx::Error::RowNotFound)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
