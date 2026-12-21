    use super::*;

    // ── EventKind: the table `dispatch` routes by ───────────────────────────

    /// Every event name `dispatch` handles, with what it asks: pinned from the dispatch that shipped before the table existed.
    #[test]
    fn every_event_name_has_its_kind() {
        let table: &[(&str, EventKind)] = &[
            ("Followed", EventKind::Follow),
            ("Unfollowed", EventKind::Unfollow),
            ("SnapLiked", EventKind::Like(InteractionType::Like)),
            ("ArtLiked", EventKind::Like(InteractionType::Like)),
            ("MusicLiked", EventKind::Like(InteractionType::Like)),
            ("VidLiked", EventKind::Like(InteractionType::Like)),
            ("SnapUnliked", EventKind::Like(InteractionType::Unlike)),
            ("ArtUnliked", EventKind::Like(InteractionType::Unlike)),
            ("MusicUnliked", EventKind::Like(InteractionType::Unlike)),
            ("VidUnliked", EventKind::Like(InteractionType::Unlike)),
            ("ContentCopyMinted", EventKind::Purchase),
            ("SnapBoughtAndMinted", EventKind::Purchase),
            ("ArtBoughtAndMinted", EventKind::Purchase),
            ("MusicBoughtAndMinted", EventKind::Purchase),
            ("VidBoughtAndMinted", EventKind::Purchase),
            ("SnapCommented", EventKind::Generic(InteractionType::Comment)),
            ("ArtCommented", EventKind::Generic(InteractionType::Comment)),
            ("MusicCommented", EventKind::Generic(InteractionType::Comment)),
            ("VidCommented", EventKind::Generic(InteractionType::Comment)),
            ("ContentBookmarked", EventKind::Generic(InteractionType::Save)),
            ("ContentShared", EventKind::Generic(InteractionType::Share)),
        ];
        for (name, kind) in table {
            assert_eq!(EventKind::of(name), Some(*kind), "{name}");
        }
    }

    #[test]
    fn other_names_are_ignored() {
        for name in ["ContentMinted", "UserFollowed_typo", "", "CONTENTLIKED", "snapliked", "SnapLiked ", "ListingUpdated"] {
            assert_eq!(EventKind::of(name), None, "{name:?}");
        }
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
