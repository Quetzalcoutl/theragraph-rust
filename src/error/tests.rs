use super::*;

    #[test]
    fn test_error_retryable() {
        assert!(Error::PoolExhausted.is_retryable());
        assert!(Error::RateLimited {
            retry_after_ms: 1000
        }
        .is_retryable());
        assert!(!Error::NotFound {
            entity_type: "nft",
            id: "123".to_string()
        }
        .is_retryable());
    }

    #[test]
    fn test_error_status_codes() {
        assert_eq!(
            Error::NotFound {
                entity_type: "nft",
                id: "123".to_string()
            }
            .status_code(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            Error::BadRequest {
                message: "invalid".into()
            }
            .status_code(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            Error::Internal { source: None }.status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    // ---- Constructor tests --------------------------------------------------

    #[test]
    fn config_error_has_correct_code() {
        let err = Error::config("bad");
        assert_eq!(err.error_code(), "CONFIG_ERROR");
    }

    #[test]
    fn not_found_error_includes_entity_and_id() {
        let err = Error::not_found("user", "0x123");
        assert_eq!(err.status_code(), StatusCode::NOT_FOUND);
        let msg = err.to_string();
        assert!(msg.contains("user"), "message should contain entity type");
        assert!(msg.contains("0x123"), "message should contain id");
    }

    #[test]
    fn bad_request_error_status_400() {
        let err = Error::bad_request("invalid");
        assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn database_error_status_500() {
        let err = Error::database("conn failed");
        assert_eq!(err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    // ---- Retryability tests -------------------------------------------------

    #[test]
    fn database_error_is_retryable() {
        assert!(Error::database("conn failed").is_retryable());
    }

    #[test]
    fn kafka_error_is_retryable() {
        assert!(Error::kafka("broker unreachable").is_retryable());
    }

    #[test]
    fn config_error_not_retryable() {
        assert!(!Error::config("missing key").is_retryable());
    }

    #[test]
    fn bad_request_not_retryable() {
        assert!(!Error::bad_request("invalid input").is_retryable());
    }

    #[test]
    fn not_found_not_retryable() {
        assert!(!Error::not_found("user", "0xabc").is_retryable());
    }

    // ---- Log-level tests ----------------------------------------------------

    #[test]
    fn config_and_db_are_error_level() {
        // Config is NOT in is_error_level — only Database, Blockchain, Kafka,
        // Internal, and Migration are. Verify the real contract rather than
        // assume config is error-level.
        assert!(Error::database("oops").is_error_level());
        assert!(Error::kafka("oops").is_error_level());
        assert!(Error::blockchain("oops").is_error_level());
        assert!(Error::Internal { source: None }.is_error_level());
        // Config is intentionally NOT error-level per the match arms above.
        assert!(!Error::config("bad key").is_error_level());
    }

    #[test]
    fn bad_request_is_warn_level() {
        // Client errors (4xx) are not logged at error level.
        assert!(!Error::bad_request("invalid").is_error_level());
    }

    // ---- Status-code survey -------------------------------------------------

    #[test]
    fn status_code_mapping_survey() {
        // Spot-check four distinct variants to guard against accidental
        // catch-all regressions in the match arms.
        assert_eq!(
            Error::config("x").status_code(),
            StatusCode::INTERNAL_SERVER_ERROR,
        );
        assert_eq!(
            Error::bad_request("x").status_code(),
            StatusCode::BAD_REQUEST,
        );
        assert_eq!(
            Error::not_found("post", "42").status_code(),
            StatusCode::NOT_FOUND,
        );
        assert_eq!(
            Error::Unauthorized {
                message: "token expired".into()
            }
            .status_code(),
            StatusCode::UNAUTHORIZED,
        );
    }


    // ---- Client bodies: every 5xx hides internal detail -----------------------

    const SECRET: &str = "SECRET-rpc.internal:8545/db-password";

    /// One value of every `Error` variant, each carrying `SECRET` where the variant
    /// carries text. The no-wildcard match below stops compiling when a variant is
    /// added, so the new variant gets a status and a body check here.
    fn one_of_each() -> Vec<Error> {
        fn _every_variant_is_listed(e: &Error) {
            match e {
                Error::Config { .. } | Error::MissingEnvVar { .. } | Error::InvalidConfig { .. }
                | Error::Database { .. } | Error::PoolExhausted | Error::QueryTimeout { .. }
                | Error::NotFound { .. } | Error::ConstraintViolation { .. } | Error::Migration(_)
                | Error::Blockchain { .. } | Error::ContractCall { .. } | Error::InvalidAddress { .. }
                | Error::EventDecode { .. } | Error::BlockNotFound { .. } | Error::RateLimited { .. }
                | Error::Kafka { .. } | Error::KafkaProducerFailed { .. } | Error::KafkaConsumer { .. }
                | Error::BadRequest { .. } | Error::Unauthorized { .. } | Error::Forbidden { .. }
                | Error::TooManyRequests { .. } | Error::Internal { .. } | Error::Recommendation { .. }
                | Error::FeatureExtraction { .. } | Error::PreferencesNotFound { .. } | Error::Json(_)
                | Error::InvalidFormat { .. } | Error::Bundler(_) | Error::Timeout { .. }
                | Error::ServiceUnavailable { .. } | Error::Other(_) => {}
            }
        }
        vec![
            Error::config(SECRET),
            Error::MissingEnvVar { var: "NEBULA_PASSWORD" },
            Error::InvalidConfig { key: "K", message: SECRET.into() },
            Error::database(SECRET),
            Error::PoolExhausted,
            Error::QueryTimeout { timeout_ms: 5000 },
            Error::not_found("post", SECRET),
            Error::ConstraintViolation { message: SECRET.into() },
            Error::Migration(SECRET.to_string()),
            Error::blockchain(SECRET),
            Error::ContractCall { contract: SECRET.into(), message: SECRET.into() },
            Error::InvalidAddress { address: SECRET.to_string() },
            Error::EventDecode { event: "Transfer", message: SECRET.into() },
            Error::BlockNotFound { block_number: 7 },
            Error::RateLimited { retry_after_ms: 3000 },
            Error::kafka(SECRET),
            Error::KafkaProducerFailed { retries: 3 },
            Error::KafkaConsumer { message: SECRET.into() },
            Error::bad_request("bad field"),
            Error::Unauthorized { message: "token expired".into() },
            Error::Forbidden { message: "not yours".into() },
            Error::TooManyRequests { retry_after_secs: 9 },
            Error::Internal { source: Some(Box::new(std::io::Error::other(SECRET))) },
            Error::Recommendation { message: SECRET.into() },
            Error::FeatureExtraction { nft_id: SECRET.to_string(), message: SECRET.into() },
            Error::PreferencesNotFound { user_address: "0xabc".to_string() },
            Error::Json(serde_json::from_str::<u8>(SECRET).unwrap_err()),
            Error::InvalidFormat { message: SECRET.into() },
            Error::Bundler(BundlerError::Config(SECRET.to_string())),
            Error::Bundler(BundlerError::Rpc(SECRET.to_string())),
            Error::Bundler(BundlerError::Simulation(SECRET.to_string())),
            Error::Bundler(BundlerError::Submission(SECRET.to_string())),
            Error::Bundler(BundlerError::NotInitialized),
            Error::Timeout { timeout_ms: 1000 },
            Error::ServiceUnavailable { service: "kafka" },
            Error::Other(anyhow::anyhow!(SECRET)),
        ]
    }

    async fn body_of(e: Error) -> (StatusCode, serde_json::Value) {
        let resp = e.into_response();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// The latent hazard: only an exact 500 used to be sanitised, so a 503/504 variant
    /// (Blockchain-adjacent, Bundler Rpc, pool, timeouts) leaked its `Display`.
    #[tokio::test]
    async fn every_5xx_body_is_generic_and_never_carries_the_internal_text() {
        let mut seen_5xx = 0;
        for e in one_of_each() {
            let display = e.to_string();
            let code = e.error_code();
            let (status, body) = body_of(e).await;
            if !status.is_server_error() {
                continue;
            }
            seen_5xx += 1;
            let text = body.to_string();
            assert!(!text.contains("SECRET"), "{status} leaked internal text: {text}");
            assert!(!text.contains(&display) || display == "Internal server error", "{status} echoed Display: {text}");
            assert_eq!(body["error"]["code"], code, "code stays stable for {display}");
            let expected = match status {
                StatusCode::SERVICE_UNAVAILABLE => "Service temporarily unavailable",
                StatusCode::GATEWAY_TIMEOUT => "The request timed out",
                _ => "An internal error occurred",
            };
            assert_eq!(body["error"]["message"], expected, "{display}");
        }
        assert!(seen_5xx >= 20, "the survey must actually reach the 5xx variants, saw {seen_5xx}");
    }

    #[tokio::test]
    async fn infrastructure_variants_answer_503_and_504_with_a_generic_body() {
        for (e, status, code, msg) in [
            (Error::PoolExhausted, StatusCode::SERVICE_UNAVAILABLE, "DATABASE_ERROR", "Service temporarily unavailable"),
            (Error::QueryTimeout { timeout_ms: 5000 }, StatusCode::GATEWAY_TIMEOUT, "DATABASE_ERROR", "The request timed out"),
            (Error::Timeout { timeout_ms: 1 }, StatusCode::GATEWAY_TIMEOUT, "TIMEOUT", "The request timed out"),
            (Error::ServiceUnavailable { service: "kafka" }, StatusCode::SERVICE_UNAVAILABLE, "SERVICE_UNAVAILABLE", "Service temporarily unavailable"),
            (Error::Bundler(BundlerError::Rpc(SECRET.into())), StatusCode::SERVICE_UNAVAILABLE, "BUNDLER_ERROR", "Service temporarily unavailable"),
            (Error::Bundler(BundlerError::NotInitialized), StatusCode::SERVICE_UNAVAILABLE, "BUNDLER_ERROR", "Service temporarily unavailable"),
            (Error::blockchain(SECRET), StatusCode::INTERNAL_SERVER_ERROR, "BLOCKCHAIN_ERROR", "An internal error occurred"),
            (Error::kafka(SECRET), StatusCode::INTERNAL_SERVER_ERROR, "KAFKA_ERROR", "An internal error occurred"),
        ] {
            let (got, body) = body_of(e).await;
            assert_eq!(got, status);
            assert_eq!(body["error"]["code"], code);
            assert_eq!(body["error"]["message"], msg);
        }
    }

    /// 4xx messages are written for the caller and stay; Retry-After style hints stay in the body.
    #[tokio::test]
    async fn client_errors_keep_their_message_and_retry_hint() {
        let (s, b) = body_of(Error::bad_request("bad field")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(b["error"]["message"], "Bad request: bad field");
        let (s, b) = body_of(Error::Unauthorized { message: "token expired".into() }).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert_eq!(b["error"]["message"], "Unauthorized: token expired");
        let (s, b) = body_of(Error::TooManyRequests { retry_after_secs: 9 }).await;
        assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(b["error"]["retry_after"], 9);
        let (s, b) = body_of(Error::RateLimited { retry_after_ms: 3000 }).await;
        assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(b["error"]["retry_after"], 3);
    }

    #[tokio::test]
    async fn a_429_carries_a_retry_after_header_of_at_least_one_second() {
        let res = Error::TooManyRequests { retry_after_secs: 9 }.into_response();
        assert_eq!(res.headers().get("retry-after").unwrap(), "9");
        let res = Error::RateLimited { retry_after_ms: 300 }.into_response();
        assert_eq!(res.headers().get("retry-after").unwrap(), "1");
        assert!(Error::PoolExhausted.into_response().headers().get("retry-after").is_none());
    }
