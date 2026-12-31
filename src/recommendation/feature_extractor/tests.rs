use super::*;

    // Both sides of the nft_features.tags <-> tag_preferences overlap must agree on one spelling.

    #[test]
    fn genre_slugs_lowercases_and_dedupes_genre_against_genres() {
        // `genre` and `genres` often carry the same value in different casing.
        assert_eq!(genre_slugs(Some("Minimalism"), &["minimalism".to_string()]), ["minimalism"]);
    }

    #[test]
    fn genre_slugs_preserves_first_seen_order_across_multiple_distinct_genres() {
        let slugs = genre_slugs(Some("Psy Trance"), &["ambient".to_string(), "psy-trance".to_string()]);
        assert_eq!(slugs, ["psy-trance", "ambient"]);
    }

    #[test]
    fn genre_slugs_returns_empty_when_both_inputs_are_absent() {
        assert!(genre_slugs(None, &[]).is_empty());
    }

    #[test]
    fn genre_slugs_drops_a_genre_that_sanitizes_to_nothing() {
        assert_eq!(genre_slugs(Some("!!!"), &["rock".to_string()]), ["rock"]);
    }

    #[test]
    fn a_feature_row_holds_the_first_ten_tags() {
        let many: Vec<String> = (0..30).map(|i| format!("tag{i}")).collect();
        let tags = feature_tags(Some("Rock"), &many);
        assert_eq!(tags.len(), 10);
        assert_eq!(tags[0], "rock");
    }

    #[test]
    fn marketplace_ids_past_u64_serialise_exactly() {
        // Ticket 037 test ids: 2^70, (7 << 64) | 3, 2^256 - 1.
        for id in [
            "1180591620717411303424",
            "129127208515966861315",
            "115792089237316195423570985008687907853269984665640564039457584007913129639935",
        ] {
            let features = NftFeatures {
                nft_id: "00000000-0000-0000-0000-000000000099".into(),
                contract_address: "0xdeadbeef".into(),
                token_id: TokenId::parse(id).unwrap(),
                tags: vec![],
                primary_color: None,
                style: None,
                mood: None,
                genre: None,
                engagement_score: 0.0,
                trending_score: 0.0,
                quality_score: 0.5,
            };
            let json = serde_json::to_value(&features).unwrap();
            assert_eq!(json["token_id"], serde_json::json!(id), "serialised as a string, never a number");
            let back: NftFeatures = serde_json::from_value(json).unwrap();
            assert_eq!(back.token_id.as_str(), id);
        }
    }
