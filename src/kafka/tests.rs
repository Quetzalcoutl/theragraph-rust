use super::*;

    /// Test double: pre-queued responses, records calls for assertion.
    pub struct MockTransport {
        /// Each call pops the front response. Panics if empty (misconfigured test).
        pub responses: std::sync::Mutex<std::collections::VecDeque<crate::error::Result<(i32, i64)>>>,
        pub calls: std::sync::Mutex<Vec<(String, String, String)>>,
    }

    impl SendTransport for MockTransport {
        fn deliver<'a>(
            &'a self,
            topic: &'a str,
            key: &'a str,
            payload: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = crate::error::Result<(i32, i64)>> + Send + 'a>> {
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockTransport: no more queued responses");
            self.calls.lock().unwrap().push((
                topic.to_string(),
                key.to_string(),
                payload.to_string(),
            ));
            Box::pin(async move { response })
        }
    }

    #[test]
    fn test_blockchain_event() {
        let event = BlockchainEvent::new(
            "SnapMinted",
            "0x1234567890123456789012345678901234567890",
            "snap",
            12345,
            "0xabcdef",
        )
        .with_log_index(0)
        .with_data(serde_json::json!({"token_id": 1}));

        assert_eq!(event.event_type, "SnapMinted");
        assert_eq!(event.block_number, 12345);
        assert!(event.data.is_some());
    }

    #[test]
    fn test_producer_stats() {
        let metrics = KafkaProducerMetrics::new();
        metrics.messages_sent.fetch_add(10, Ordering::Relaxed);
        metrics.messages_failed.fetch_add(1, Ordering::Relaxed);

        assert_eq!(metrics.messages_sent.load(Ordering::Relaxed), 10);
        assert_eq!(metrics.messages_failed.load(Ordering::Relaxed), 1);
    }

    // ── send_event through the transport seam (MockTransport is the second adapter) ──────────────────────────────

    use std::collections::VecDeque;

    fn boom() -> crate::error::Result<(i32, i64)> {
        Err(crate::error::Error::Internal { source: Some(anyhow::anyhow!("broker down").into()) })
    }

    /// A producer over a scripted transport, kept as a concrete Arc so the test can read the recorded calls back.
    fn scripted(script: Vec<crate::error::Result<(i32, i64)>>, attempts: u32) -> (KafkaProducer, Arc<MockTransport>) {
        let mock = Arc::new(MockTransport {
            responses: std::sync::Mutex::new(VecDeque::from(script)),
            calls: std::sync::Mutex::new(Vec::new()),
        });
        // 1ms backoff: the retry loop really sleeps, so keep the suite fast.
        (KafkaProducer::with_transport(mock.clone(), attempts, 1), mock)
    }

    fn counts(p: &KafkaProducer) -> (u64, u64, u64) {
        (
            p.config.messages_sent.load(Ordering::Relaxed),
            p.config.messages_failed.load(Ordering::Relaxed),
            p.config.bytes_sent.load(Ordering::Relaxed),
        )
    }

    #[tokio::test]
    async fn first_try_delivery_counts_one_message_and_its_bytes() {
        let (p, mock) = scripted(vec![Ok((0, 7))], 5);
        p.send_event("topic.a", "key-1", &serde_json::json!({"n": 1})).await.unwrap();
        let calls = mock.calls.lock().unwrap().clone();
        assert_eq!(calls, vec![("topic.a".to_string(), "key-1".to_string(), r#"{"n":1}"#.to_string())]);
        assert_eq!(counts(&p), (1, 0, 7));
    }

    #[tokio::test]
    async fn retries_until_it_succeeds_and_counts_every_failed_attempt() {
        let (p, mock) = scripted(vec![boom(), boom(), Ok((1, 9))], 5);
        p.send_event("t", "k", &serde_json::json!({})).await.unwrap();
        assert_eq!(mock.calls.lock().unwrap().len(), 3, "same message re-sent on each attempt");
        let (sent, failed, _) = counts(&p);
        assert_eq!((sent, failed), (1, 2), "messages_failed counts attempts, messages_sent counts messages");
    }

    #[tokio::test]
    async fn gives_up_after_max_attempts_and_returns_the_last_error() {
        let (p, mock) = scripted(vec![boom(), boom(), boom(), Ok((0, 0))], 3);
        let err = p.send_event("t", "k", &serde_json::json!({})).await.unwrap_err();
        assert!(matches!(err, crate::error::Error::Internal { .. }), "the transport's own error comes back, not KafkaProducerFailed: {err:?}");
        assert_eq!(mock.calls.lock().unwrap().len(), 3, "exactly max_attempts deliveries, the queued success is never reached");
        assert_eq!(counts(&p), (0, 3, 0));
    }

    #[tokio::test]
    async fn zero_attempts_is_an_error_not_a_panic_and_sends_nothing() {
        let (p, mock) = scripted(vec![Ok((0, 0))], 0);
        let err = p.send_event("t", "k", &serde_json::json!({})).await.unwrap_err();
        assert!(matches!(err, crate::error::Error::KafkaProducerFailed { retries: 0 }), "{err:?}");
        assert!(mock.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_disabled_producer_skips_the_transport_entirely() {
        let p = KafkaProducer::noop();
        p.send_event("t", "k", &serde_json::json!({})).await.unwrap();
        assert_eq!(counts(&p), (0, 0, 0));
    }
