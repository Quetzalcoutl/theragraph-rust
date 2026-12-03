use super::*;
    use super::*;
    use anyhow::Result as AnyhowResult;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // ── Shared-state mock transport ───────────────────────────────────────────

    /// Pre-queued responses with an externally observable call counter.
    ///
    /// `Arc` internals allow the test to inspect counts after `GraphSync` takes
    /// ownership of the transport.
    #[derive(Clone)]
    pub(super) struct MockTransport {
        responses: Arc<Mutex<VecDeque<AnyhowResult<String>>>>,
        call_count: Arc<AtomicUsize>,
    }

    impl MockTransport {
        /// Queue `ok_count` successes.
        pub(super) fn always_ok(ok_count: usize) -> Self {
            Self {
                responses: Arc::new(Mutex::new(
                    (0..ok_count).map(|_| Ok(String::new())).collect(),
                )),
                call_count: Arc::new(AtomicUsize::new(0)),
            }
        }

        /// Queue `fail_count` "connection refused" errors followed by one success.
        pub(super) fn fail_then_ok(fail_count: usize) -> Self {
            let mut q: VecDeque<AnyhowResult<String>> = (0..fail_count)
                .map(|_| Err(anyhow::anyhow!("connection refused (mock)")))
                .collect();
            q.push_back(Ok(String::new()));
            Self {
                responses: Arc::new(Mutex::new(q)),
                call_count: Arc::new(AtomicUsize::new(0)),
            }
        }

        pub(super) fn call_count(&self) -> usize {
            self.call_count.load(Ordering::Relaxed)
        }
    }

    impl GraphTransport for MockTransport {
        fn execute(&self, _query: &Stmt) -> impl std::future::Future<Output = AnyhowResult<String>> + Send {
            self.call_count.fetch_add(1, Ordering::Relaxed);
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("MockTransport: no more queued responses — add more to the queue");
            async move { response }
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    const FOLLOWER: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TARGET:   &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const TX:       &str = "abc123tx";

    fn make_sync(transport: MockTransport) -> GraphSync<MockTransport> {
        GraphSync::with_client(GraphClient::with_transport(transport))
    }

    // ── Test 1: succeeds on first try — single transport call ─────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn sync_follow_succeeds_on_first_try() {
        let transport = MockTransport::always_ok(1);
        let call_count = transport.call_count.clone();

        let sync = make_sync(transport);
        let result = sync.sync_follow(FOLLOWER, TARGET, TX).await;

        assert!(result.is_ok(), "expected Ok on first try, got: {:?}", result);
        assert_eq!(
            call_count.load(Ordering::Relaxed),
            1,
            "expected exactly 1 transport call on first-try success"
        );
    }

    // ── Test 2: follows are retried — inner_sync_follow propagates Nebula errors ─

    #[tokio::test(flavor = "current_thread")]
    async fn sync_follow_retries_transient_errors() {
        let transport = MockTransport::fail_then_ok(2);
        let call_count = transport.call_count.clone();

        let sync = make_sync(transport);
        let result = sync.sync_follow(FOLLOWER, TARGET, TX).await;

        assert!(result.is_ok(), "expected Ok after retries succeeded: {:?}", result);
        assert_eq!(
            call_count.load(Ordering::Relaxed),
            3,
            "sync_follow should retry transient failures (expected 3 transport calls)"
        );
    }

    // ── Test 3: invalid input is rejected immediately, no transport calls ─────

    #[tokio::test(flavor = "current_thread")]
    async fn sync_follow_invalid_input_not_retried() {
        let transport = MockTransport::always_ok(10);
        let call_count = transport.call_count.clone();

        let sync = make_sync(transport);
        let result = sync.sync_follow("not-an-address", TARGET, TX).await;

        assert!(
            matches!(result, Err(GraphSyncError::InvalidInput { .. })),
            "expected InvalidInput error, got: {:?}",
            result
        );
        assert_eq!(
            call_count.load(Ordering::Relaxed),
            0,
            "transport must not be called for InvalidInput"
        );
    }

    // ── Test 4: is_transient classification ──────────────────────────────────

    #[test]
    fn connection_refused_is_transient() {
        let e = GraphSyncError::ConnectionError {
            operation: "test",
            source: anyhow::anyhow!("connection refused"),
        };
        assert!(e.is_transient());
    }

    #[test]
    fn timeout_is_transient() {
        let e = GraphSyncError::ConnectionError {
            operation: "test",
            source: anyhow::anyhow!("nebula-console query timed out (30s)"),
        };
        assert!(e.is_transient());
    }

    #[test]
    fn circuit_open_is_transient() {
        let e = GraphSyncError::ConnectionError {
            operation: "test",
            source: anyhow::anyhow!("Nebula circuit open — consecutive failures exceeded threshold"),
        };
        assert!(e.is_transient());
    }

    #[test]
    fn invalid_input_is_not_transient() {
        let e = GraphSyncError::InvalidInput {
            operation: "test",
            detail: "bad address".to_string(),
        };
        assert!(!e.is_transient());
    }

    // ── content_ops: sync_content_minted / sync_listing_updated (migration 26) ─

    // Postgres-UUID-shaped, matching the real VID-FIX convention (nfts.id, not
    // the raw on-chain token id) every graph_sync caller actually passes.
    const POST_UUID: &str = "550e8400-e29b-41d4-a716-446655440000";

    #[tokio::test(flavor = "current_thread")]
    async fn sync_content_minted_succeeds_on_first_try() {
        let transport = MockTransport::always_ok(1);
        let call_count = transport.call_count.clone();

        let sync = make_sync(transport);
        let result = sync.sync_content_minted(POST_UUID, 2.5).await;

        assert!(result.is_ok(), "expected Ok on first try, got: {:?}", result);
        assert_eq!(call_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_content_minted_invalid_token_id_not_retried() {
        let transport = MockTransport::always_ok(10);
        let call_count = transport.call_count.clone();

        let sync = make_sync(transport);
        // ':' is rejected by is_safe_post_vid_id (VID separator character).
        let result = sync.sync_content_minted("post:550e8400", 2.5).await;

        assert!(matches!(result, Err(GraphSyncError::InvalidInput { .. })));
        assert_eq!(
            call_count.load(Ordering::Relaxed),
            0,
            "transport must not be called for InvalidInput"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_listing_updated_succeeds_on_first_try() {
        let transport = MockTransport::always_ok(1);
        let call_count = transport.call_count.clone();

        let sync = make_sync(transport);
        let result = sync.sync_listing_updated(POST_UUID, 5.0, 100).await;

        assert!(result.is_ok(), "expected Ok on first try, got: {:?}", result);
        assert_eq!(call_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sync_listing_updated_retries_transient_errors() {
        let transport = MockTransport::fail_then_ok(2);
        let call_count = transport.call_count.clone();

        let sync = make_sync(transport);
        let result = sync.sync_listing_updated(POST_UUID, 5.0, 0).await;

        assert!(result.is_ok(), "expected Ok after retries succeeded: {:?}", result);
        assert_eq!(call_count.load(Ordering::Relaxed), 3);
    }


    // ── Stage-1 nGQL safety net: exact statement text of every graph_sync op ──
    // Literal text on purpose; these must stay byte-identical across the
    // typed-builder migration.

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<String>>>);

    impl Capture {
        fn only(&self) -> String {
            let q = self.0.lock().unwrap();
            assert_eq!(q.len(), 1, "expected exactly one statement, got {q:?}");
            q[0].clone()
        }
    }

    impl GraphTransport for Capture {
        fn execute(&self, query: &Stmt) -> impl std::future::Future<Output = AnyhowResult<String>> + Send {
            self.0.lock().unwrap().push(query.to_string());
            async { Ok(String::new()) }
        }
    }

    fn capture_sync() -> (GraphSync<Capture>, Capture) {
        let c = Capture::default();
        (GraphSync::with_client(GraphClient::with_transport(c.clone())), c)
    }

    fn g_uv(addr: &str) -> String {
        format!(
            "INSERT VERTEX IF NOT EXISTS user(id, username, followers_count, following_count, total_likes_given, total_posts) VALUES \"user:{addr}\":(\"{addr}\", \"\", 0, 0, 0, 0);"
        )
    }

    fn g_pv(id: &str) -> String {
        format!(
            "INSERT VERTEX IF NOT EXISTS post(id, content, author_id, views, likes, hashtags, content_type) VALUES \"post:{id}\":(\"{id}\", \"\", \"\", 0, 0, \"\", \"\");"
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_follow() {
        let (s, c) = capture_sync();
        s.sync_follow(FOLLOWER, TARGET, TX).await.unwrap();
        assert_eq!(c.only(), format!(
            "USE theragraph;\n{}\n{}\nINSERT EDGE IF NOT EXISTS follows(event_id, followed_at, weight) VALUES \"user:{FOLLOWER}\" -> \"user:{TARGET}\":(\"{TX}\", now(), 1.0);",
            g_uv(FOLLOWER), g_uv(TARGET)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_unfollow() {
        let (s, c) = capture_sync();
        s.sync_unfollow(FOLLOWER, TARGET).await.unwrap();
        assert_eq!(c.only(), format!("USE theragraph;\nDELETE EDGE follows \"user:{FOLLOWER}\" -> \"user:{TARGET}\";"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_like() {
        let (s, c) = capture_sync();
        s.sync_like("0xc0ffee", POST_UUID, FOLLOWER, TX).await.unwrap();
        assert_eq!(c.only(), format!(
            "USE theragraph;\n{}\n{}\nINSERT EDGE IF NOT EXISTS likes(event_id, liked_at, reaction_type, weight) VALUES \"user:{FOLLOWER}\" -> \"post:{POST_UUID}\":(\"{TX}\", now(), \"like\", 1);",
            g_uv(FOLLOWER), g_pv(POST_UUID)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_unlike() {
        let (s, c) = capture_sync();
        s.sync_unlike("0xc0ffee", POST_UUID, FOLLOWER).await.unwrap();
        assert_eq!(c.only(), format!("USE theragraph;\nDELETE EDGE likes \"user:{FOLLOWER}\" -> \"post:{POST_UUID}\";"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_comment() {
        let (s, c) = capture_sync();
        s.sync_comment(POST_UUID, FOLLOWER, "0xdeadbeefcafe1234567", "nice post!").await.unwrap();
        // rank = comment_rank = first 15 hex digits "deadbeefcafe123" = 1002855686531440931; "!" is stripped from the preview.
        assert_eq!(c.only(), format!(
            "USE theragraph;\n{}\n{}\nINSERT EDGE IF NOT EXISTS comments_on(event_id, comment_text, commented_at) VALUES \"user:{FOLLOWER}\" -> \"post:{POST_UUID}\"@1002855686531440931:(\"0xdeadbeefcafe1234567\", \"nice post\", now());",
            g_uv(FOLLOWER), g_pv(POST_UUID)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_purchase() {
        let (s, c) = capture_sync();
        s.sync_purchase("0xc0ffee", POST_UUID, FOLLOWER, TX).await.unwrap();
        assert_eq!(c.only(), format!(
            "USE theragraph;\n{}\n{}\nINSERT EDGE IF NOT EXISTS likes(event_id, liked_at, reaction_type, weight) VALUES \"user:{FOLLOWER}\" -> \"post:{POST_UUID}\":(\"{TX}\", now(), \"purchase\", 2);\nINSERT EDGE IF NOT EXISTS purchases(event_id, purchased_at, weight) VALUES \"user:{FOLLOWER}\" -> \"post:{POST_UUID}\":(\"{TX}\", now(), 2);\nUPDATE VERTEX ON post \"post:{POST_UUID}\" SET copies_minted = copies_minted + 1;",
            g_uv(FOLLOWER), g_pv(POST_UUID)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_bookmark() {
        let (s, c) = capture_sync();
        s.sync_bookmark(POST_UUID, FOLLOWER, TX).await.unwrap();
        assert_eq!(c.only(), format!(
            "USE theragraph;\n{}\n{}\nINSERT EDGE IF NOT EXISTS bookmarked(event_id, bookmarked_at) VALUES \"user:{FOLLOWER}\" -> \"post:{POST_UUID}\":(\"{TX}\", now());",
            g_uv(FOLLOWER), g_pv(POST_UUID)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_unbookmark() {
        let (s, c) = capture_sync();
        s.sync_unbookmark(POST_UUID, FOLLOWER).await.unwrap();
        assert_eq!(c.only(), format!("USE theragraph;\nDELETE EDGE bookmarked \"user:{FOLLOWER}\" -> \"post:{POST_UUID}\";"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_share() {
        let (s, c) = capture_sync();
        s.sync_share(POST_UUID, FOLLOWER, TX).await.unwrap();
        assert_eq!(c.only(), format!(
            "USE theragraph;\n{}\n{}\nINSERT EDGE IF NOT EXISTS shared(event_id, shared_at, weight) VALUES \"user:{FOLLOWER}\" -> \"post:{POST_UUID}\":(\"{TX}\", now(), 1.5);",
            g_uv(FOLLOWER), g_pv(POST_UUID)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_music_listen() {
        let (s, c) = capture_sync();
        s.sync_music_listen(POST_UUID, FOLLOWER, TX, 45, 0.5).await.unwrap();
        assert_eq!(c.only(), format!(
            "USE theragraph;\n{}\n{}\nUPSERT EDGE ON music_listen \"user:{FOLLOWER}\" -> \"post:{POST_UUID}\"\nSET event_id = \"{TX}\",\n    listened_at = now(),\n    duration_seconds = duration_seconds + 45,\n    pct_played = sqrt(pct_played * 0.5000),\n    weight = 1.0;",
            g_uv(FOLLOWER), g_pv(POST_UUID)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_sync_content_minted_and_listing_updated() {
        let (s, c) = capture_sync();
        s.sync_content_minted(POST_UUID, 2.5).await.unwrap();
        assert_eq!(c.only(), format!(
            "USE theragraph;\n{}\nUPDATE VERTEX ON post \"post:{POST_UUID}\" SET price = 2.5;", g_pv(POST_UUID)));
        let (s, c) = capture_sync();
        s.sync_listing_updated(POST_UUID, 5.0, 100).await.unwrap();
        assert_eq!(c.only(), format!(
            "USE theragraph;\n{}\nUPDATE VERTEX ON post \"post:{POST_UUID}\" SET price = 5, max_copies = 100;", g_pv(POST_UUID)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn golden_hostile_inputs_reach_no_transport() {
        let (s, c) = capture_sync();
        let bad_post = "p\"; DROP SPACE theragraph; --";
        let bad_addr = "0xAAAA\"; DROP";
        assert!(s.sync_follow(bad_addr, TARGET, TX).await.is_err());
        assert!(s.sync_follow(FOLLOWER, TARGET, bad_post).await.is_err());
        assert!(s.sync_unfollow(FOLLOWER, bad_addr).await.is_err());
        assert!(s.sync_like("c", bad_post, FOLLOWER, TX).await.is_err());
        assert!(s.sync_unlike("c", POST_UUID, bad_addr).await.is_err());
        assert!(s.sync_comment(bad_post, FOLLOWER, TX, "x").await.is_err());
        assert!(s.sync_purchase("c", POST_UUID, FOLLOWER, bad_post).await.is_err());
        assert!(s.sync_bookmark(bad_post, FOLLOWER, TX).await.is_err());
        assert!(s.sync_unbookmark(POST_UUID, bad_addr).await.is_err());
        assert!(s.sync_share(POST_UUID, FOLLOWER, bad_post).await.is_err());
        assert!(s.sync_music_listen(bad_post, FOLLOWER, TX, 5, 0.5).await.is_err());
        assert!(s.sync_content_minted(bad_post, 1.0).await.is_err());
        assert!(s.sync_listing_updated(bad_post, 1.0, 1).await.is_err());
        assert!(c.0.lock().unwrap().is_empty());
    }
