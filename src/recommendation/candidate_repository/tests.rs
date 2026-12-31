use super::*;

    // ── Helpers ───────────────────────────────────────────────────────────────

    /// Mirrors the validation gate inside `list_candidates` without touching
    /// the database.  If this returns `Err`, `list_candidates` would also
    /// return `Err` immediately, before any SQL is executed.
    fn validate_contract_type(ct: Option<&str>) -> Result<()> {
        if let Some(s) = ct {
            if ContentType::from_str(s).is_none() {
                return Err(anyhow::anyhow!("Invalid contract_type: {}", s));
            }
        }
        Ok(())
    }

    // ── Valid inputs ──────────────────────────────────────────────────────────

    #[test]
    fn valid_known_types_pass() {
        for ct in &["snap", "art", "music", "vid"] {
            assert!(
                validate_contract_type(Some(ct)).is_ok(),
                "expected Ok for known type {ct:?}"
            );
        }
    }

    #[test]
    fn valid_known_types_are_case_insensitive() {
        // `list_candidates` passes the raw string to SQL as `$1` but the
        // ContentType guard uses `.to_lowercase()`, so mixed-case strings
        // accepted by the guard will reach the DB with their original casing.
        // This test ensures the guard itself does not reject them.
        for ct in &["SNAP", "Art", "MUSIC", "VId"] {
            assert!(
                validate_contract_type(Some(ct)).is_ok(),
                "expected Ok for mixed-case type {ct:?}"
            );
        }
    }

    #[test]
    fn none_filter_is_always_valid() {
        assert!(
            validate_contract_type(None).is_ok(),
            "None filter (fetch all) must not be rejected"
        );
    }

    // ── Invalid inputs ────────────────────────────────────────────────────────

    #[test]
    fn unknown_type_returns_err() {
        let err = validate_contract_type(Some("video"))
            .expect_err("'video' is not a known ContentType and must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("Invalid contract_type"),
            "error message should mention 'Invalid contract_type', got: {msg:?}"
        );
        assert!(
            msg.contains("video"),
            "error message should echo the bad value, got: {msg:?}"
        );
    }

    #[test]
    fn empty_string_is_rejected() {
        let err = validate_contract_type(Some(""))
            .expect_err("empty string must be rejected as an invalid ContentType");
        let msg = err.to_string();
        assert!(
            msg.contains("Invalid contract_type"),
            "error message should mention 'Invalid contract_type', got: {msg:?}"
        );
    }

    #[test]
    fn whitespace_string_is_rejected() {
        let err = validate_contract_type(Some("  "))
            .expect_err("whitespace-only string must be rejected as an invalid ContentType");
        let msg = err.to_string();
        assert!(
            msg.contains("Invalid contract_type"),
            "error message should mention 'Invalid contract_type', got: {msg:?}"
        );
    }

    #[test]
    fn close_misspelling_is_rejected() {
        // Guard against fuzzy-matching: "snapp", "artt", etc. must not slip through.
        for bad in &["snapp", "artt", "musics", "vid2", "NFT", "image"] {
            assert!(
                validate_contract_type(Some(bad)).is_err(),
                "close misspelling {bad:?} must be rejected by the validation gate"
            );
        }
    }

    // ── genre_pool_fetch_size (GENRE-03) ──────────────────────────────────────

    #[test]
    fn genre_pool_fetch_size_rounds_small_needs_up_to_pool_size() {
        // A small on-demand request (e.g. a single "radio" slug page) should
        // still trigger a generously-sized fetch so the cached pool is worth
        // sharing with the next caller, not sized to just this one request.
        assert_eq!(genre_pool_fetch_size(20), GENRE_POOL_SIZE);
        assert_eq!(genre_pool_fetch_size(50), GENRE_POOL_SIZE);
    }

    #[test]
    fn genre_pool_fetch_size_never_undersizes_a_large_request() {
        // A request larger than GENRE_POOL_SIZE (e.g. MAX_LIMIT=200 with the
        // 4x fetch multiplier) must get exactly what it needs, never less —
        // undersizing here would silently return fewer genre-matching
        // candidates than a caller asked for.
        let big = GENRE_POOL_SIZE + 500;
        assert_eq!(genre_pool_fetch_size(big), big);
    }

    #[test]
    fn genre_pool_fetch_size_at_exact_boundary_is_pool_size() {
        assert_eq!(genre_pool_fetch_size(GENRE_POOL_SIZE), GENRE_POOL_SIZE);
    }

    #[test]
    fn genre_pool_fetch_size_zero_is_pool_size() {
        assert_eq!(genre_pool_fetch_size(0), GENRE_POOL_SIZE);
    }

// Live (runs only with DATABASE_URL, read-only): the date the query returns must be one the ranker
// can use, so works of different ages get different newness scores.
#[tokio::test]
async fn candidate_dates_give_real_newness_scores() {
    use crate::recommendation::scoring::compute_recency_score;
    let Ok(url) = std::env::var("DATABASE_URL") else { return };
    let pool = sqlx::PgPool::connect(&url).await.expect("connect");
    let rows = super::list_candidates(&pool, None, 200, 0).await.expect("candidates");
    let now = chrono::Utc::now().timestamp();
    for r in &rows {
        let made = r.created_at.expect("every work has a date");
        // the query keeps the last 30 days (a day of slack for the session's time zone)
        assert!(made > now - 31 * 86_400 && made < now + 86_400, "{made} vs {now}");
        let expected = (-((now - made).max(0) as f32) / 3600.0 / 168.0).exp();
        assert!((compute_recency_score(r.created_at, now) - expected).abs() < 1e-4);
    }
    println!("{} works checked", rows.len());
}

// Live (runs only with DATABASE_URL).
#[tokio::test]
async fn a_work_turned_away_or_hidden_is_left_out_for_that_person_only() {
    let Ok(url) = std::env::var("DATABASE_URL") else { return };
    let pool = sqlx::PgPool::connect(&url).await.expect("connect");
    let me = format!("0x{}", &uuid::Uuid::new_v4().simple().to_string());
    let maker = "0xdddddddddddddddddddddddddddddddddddddddd";
    let mut works = Vec::new();
    for _ in 0..3 {
        works.push(crate::recommendation::test_works::insert(&pool, "art", maker, "moss", 0).await);
    }
    sqlx::query("INSERT INTO hidden_works (id, viewer_address, nft_id, inserted_at) VALUES (gen_random_uuid(), $1, $2, NOW())")
        .bind(&me)
        .bind(works[0])
        .execute(&pool)
        .await
        .expect("hide");
    sqlx::query(
        "INSERT INTO user_interactions (event_id, user_address, nft_id, interaction_type) \
         VALUES (gen_random_uuid()::text, $1, $2, 'not_interested')",
    )
    .bind(&me)
    .bind(works[1])
    .execute(&pool)
    .await
    .expect("turn away");
    let candidates: Vec<_> = works
        .iter()
        .map(|id| {
            let work = CandidateNft {
                id: Some(id.to_string()),
                token_id: None,
                contract_address: String::new(),
                contract_type: None,
                creator_address: maker.to_string(),
                created_at: None,
                ai_factor: 1.0,
            };
            (work, None)
        })
        .collect();

    let mine = super::get_not_interested_nft_ids(&pool, &me.to_uppercase().replace("0X", "0x"), &candidates).await.expect("mine");
    let theirs = super::get_not_interested_nft_ids(&pool, maker, &candidates).await.expect("theirs");

    // `hidden_works` and `user_interactions` rows go with the works.
    crate::recommendation::test_works::remove(&pool, &works).await;
    let expected: std::collections::HashSet<Box<str>> = works[..2].iter().map(|id| id.to_string().into_boxed_str()).collect();
    assert_eq!(mine, expected);
    assert!(theirs.is_empty());
}
