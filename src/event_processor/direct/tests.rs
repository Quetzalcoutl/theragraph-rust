    use super::*;

    // ── classify_event_type ─────────────────────────────────────────────────

    #[test]
    fn classify_follow_variants() {
        assert_eq!(classify_event_type("Followed"), Some("follow"));
    }

    #[test]
    fn classify_unfollow_variants() {
        assert_eq!(classify_event_type("Unfollowed"), Some("unfollow"));
    }

    #[test]
    fn classify_like_variants() {
        for ev in &["SnapLiked", "ArtLiked", "MusicLiked", "VidLiked"] {
            assert_eq!(classify_event_type(ev), Some("like"), "failed for {ev}");
        }
    }

    #[test]
    fn classify_unlike_variants() {
        for ev in &[
            "SnapUnliked",
            "ArtUnliked",
            "MusicUnliked",
            "VidUnliked",
        ] {
            assert_eq!(classify_event_type(ev), Some("unlike"), "failed for {ev}");
        }
    }

    #[test]
    fn classify_purchase_variants() {
        for ev in &[
            "ContentCopyMinted",
            "SnapBoughtAndMinted",
            "ArtBoughtAndMinted",
            "MusicBoughtAndMinted",
            "VidBoughtAndMinted",
        ] {
            assert_eq!(classify_event_type(ev), Some("purchase"), "failed for {ev}");
        }
    }

    #[test]
    fn classify_comment_variants() {
        for ev in &[
            "SnapCommented",
            "ArtCommented",
            "MusicCommented",
            "VidCommented",
        ] {
            assert_eq!(classify_event_type(ev), Some("comment"), "failed for {ev}");
        }
    }

    #[test]
    fn classify_bookmark_share() {
        assert_eq!(classify_event_type("ContentBookmarked"), Some("save"));
        assert_eq!(classify_event_type("ContentShared"), Some("share"));
    }

    #[test]
    fn classify_unknown_returns_none() {
        assert_eq!(classify_event_type("ContentMinted"), None);
        assert_eq!(classify_event_type("UserFollowed_typo"), None);
        assert_eq!(classify_event_type(""), None);
        assert_eq!(classify_event_type("CONTENTLIKED"), None); // case-sensitive
    }

    // ── follow / unfollow score delta arithmetic ────────────────────────────
    // The SQL uses LEAST/GREATEST to clamp.  Mirror the arithmetic here so
    // the test documents the intended semantics regardless of DB.

    fn follow_score(current: f32) -> f32 {
        (current + 0.15_f32).min(0.95)
    }

    fn unfollow_score(current: f32) -> f32 {
        (current - 0.20_f32).max(0.20)
    }

    #[test]
    fn follow_score_increases_and_caps_at_095() {
        assert!((follow_score(0.3) - 0.45).abs() < 1e-6);
        assert!((follow_score(0.85) - 0.95).abs() < 1e-6); // capped
        assert!((follow_score(0.95) - 0.95).abs() < 1e-6); // already at cap
    }

    #[test]
    fn follow_score_never_exceeds_095() {
        // Even starting at 1.0 the cap holds
        assert!(follow_score(1.0) <= 0.95);
    }

    #[test]
    fn unfollow_score_decreases_and_floors_at_020() {
        assert!((unfollow_score(0.5) - 0.30).abs() < 1e-6);
        assert!((unfollow_score(0.3) - 0.20).abs() < 1e-6); // floored
        assert!((unfollow_score(0.1) - 0.20).abs() < 1e-6); // already below floor
    }

    #[test]
    fn unfollow_score_never_goes_below_020() {
        assert!(unfollow_score(0.0) >= 0.20);
    }
