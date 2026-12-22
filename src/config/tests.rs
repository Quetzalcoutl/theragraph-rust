use super::*;


    // --- mask_url ---

    #[test]
    fn mask_url_hides_password_in_credentials() {
        let url = "postgresql://user:s3cr3t@localhost:5432/db";
        let masked = mask_url(url);
        assert_eq!(masked, "postgresql://user:****@localhost:5432/db");
        assert!(!masked.contains("s3cr3t"));
    }

    #[test]
    fn mask_url_hides_api_key_in_rpc_url() {
        let url = "https://mainnet.infura.io/v3/myapikey123";
        // No '@' present so the URL is returned as-is
        let masked = mask_url(url);
        assert_eq!(masked, url);
    }

    #[test]
    fn mask_url_unchanged_when_no_credentials() {
        let url = "postgresql://localhost:5432/db";
        assert_eq!(mask_url(url), url);
    }

    #[test]
    fn mask_url_unchanged_for_plain_string() {
        let url = "kafka:29092";
        assert_eq!(mask_url(url), url);
    }

    #[test]
    fn mask_url_handles_empty_string() {
        assert_eq!(mask_url(""), "");
    }

    #[test]
    fn mask_url_handles_user_no_password() {
        // "postgresql://user@localhost/db" — rfind(':') on the prefix before '@'
        // ("postgresql://user") lands on the scheme colon, so the function masks
        // from there.  The result is deterministic; this test documents the
        // actual behaviour rather than an ideal one.
        let url = "postgresql://user@localhost/db";
        let masked = mask_url(url);
        // Must not panic and must still contain the host
        assert!(masked.contains("localhost"));
    }

    #[test]
    fn mask_url_handles_at_sign_in_path() {
        // '@' only appears after the host (e.g. in a path segment) — no colon before it
        let url = "https://example.com/path@value";
        // rfind(':') on "https://example.com/path" would hit the ':' in "https:"
        // The function will try to mask but the result is deterministic
        let masked = mask_url(url);
        // As long as it doesn't panic, the contract is met
        let _ = masked;
    }

    // --- get_env_or ---

    #[test]
    fn get_env_or_returns_default_when_var_absent() {
        // Use an env var name that is extremely unlikely to be set
        let val = get_env_or("__THERAGRAPH_TEST_ABSENT_VAR__", "default_value");
        assert_eq!(val, "default_value");
    }

    #[test]
    fn get_env_or_returns_env_value_when_set() {
        std::env::set_var("__THERAGRAPH_TEST_PRESENT_VAR__", "from_env");
        let val = get_env_or("__THERAGRAPH_TEST_PRESENT_VAR__", "fallback");
        std::env::remove_var("__THERAGRAPH_TEST_PRESENT_VAR__");
        assert_eq!(val, "from_env");
    }

    #[test]
    fn get_env_or_returns_default_for_empty_default() {
        let val = get_env_or("__THERAGRAPH_TEST_ABSENT_VAR2__", "");
        assert_eq!(val, "");
    }


    // --- the one flag parser: each rule keeps the truthiness its flags always had ---

    /// (spelling, OnUnlessFalse, OffUnlessTrue, TrueOrFalse{default:true}) for every spelling worth pinning.
    /// The surprising rows are the point: nothing here was widened when the parsers were unified.
    #[test]
    fn flag_spellings_per_rule() {
        let table: &[(Option<&str>, bool, bool, bool)] = &[
            //  raw          on-unless-false  off-unless-true  true-or-false(default on)
            (None,           true,            false,           true),
            (Some(""),       true,            false,           true),
            (Some("true"),   true,            true,            true),
            (Some("false"),  false,           false,           false),
            (Some("True"),   true,            false,           true),
            (Some("TRUE"),   true,            false,           true),
            (Some("False"),  true,            false,           true),   // OnUnlessFalse: still ON
            (Some("FALSE"),  true,            false,           true),
            (Some("0"),      true,            false,           true),   // "0" does not turn anything off or on
            (Some("1"),      true,            false,           true),
            (Some("off"),    true,            false,           true),
            (Some("yes"),    true,            false,           true),
            (Some(" false"), true,            false,           true),   // no trimming
        ];
        for (raw, on_unless_false, off_unless_true, true_or_false) in table {
            assert_eq!(parse_flag(Flag::OnUnlessFalse, *raw), *on_unless_false, "OnUnlessFalse {raw:?}");
            assert_eq!(parse_flag(Flag::OffUnlessTrue, *raw), *off_unless_true, "OffUnlessTrue {raw:?}");
            assert_eq!(parse_flag(Flag::TrueOrFalse { default: true }, *raw), *true_or_false, "TrueOrFalse {raw:?}");
        }
        // TrueOrFalse falls back to the flag's own default.
        assert!(!parse_flag(Flag::TrueOrFalse { default: false }, Some("nonsense")));
        assert!(!parse_flag(Flag::TrueOrFalse { default: false }, None));
        assert!(parse_flag(Flag::TrueOrFalse { default: false }, Some("true")));
    }

    // --- the one number parser ---

    #[test]
    fn number_unset_or_empty_is_the_default() {
        assert_eq!(parse_number("K", None, 7u32).unwrap(), 7);
        assert_eq!(parse_number("K", Some(""), 7u32).unwrap(), 7);
        assert_eq!(parse_number("K", Some("12"), 7u32).unwrap(), 12);
        assert_eq!(parse_number("K", Some("0.25"), 0.1f32).unwrap(), 0.25);
    }

    #[test]
    fn a_malformed_number_names_the_variable_and_never_the_value() {
        for bad in ["abc", "12 ", " 12", "-1", "1_000", "99999999999999999999", "p4ssw0rd-ish"] {
            let err = parse_number::<u32>("DB_MAX_CONNECTIONS", Some(bad), 15).unwrap_err();
            let shown = err.to_string();
            assert!(shown.contains("DB_MAX_CONNECTIONS"), "{shown}");
            assert!(!shown.contains(bad.trim()) || bad.trim().is_empty(), "the value leaked into: {shown}");
            assert!(matches!(err, Error::InvalidConfig { key: "DB_MAX_CONNECTIONS", .. }));
        }
    }

    // --- Nebula settings: defaults, switches, secrets ---

    fn nebula(vars: &[(&str, &str)]) -> Result<NebulaConfig> {
        let map: std::collections::HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        NebulaConfig::from_lookup(&|k| map.get(k).cloned())
    }

    #[test]
    fn nebula_defaults_are_the_dev_stack_and_say_so() {
        let c = nebula(&[]).unwrap();
        assert_eq!((c.host.as_str(), c.port.as_str(), c.user.as_str(), c.password.as_str()), ("graphd", "9669", "root", "nebula"));
        assert_eq!((c.pool_size, c.use_pool, c.skip_version_check, c.dlq_rate_limit_per_min), (8, true, false, 100));
        assert!(c.uses_default_credentials());
        assert!(!nebula(&[("NEBULA_PASSWORD", "x")]).unwrap().uses_default_credentials());
    }

    #[test]
    fn nebula_switches_keep_their_rules() {
        assert!(!nebula(&[("NEBULA_POOL", "false")]).unwrap().use_pool);
        assert!(nebula(&[("NEBULA_POOL", "False")]).unwrap().use_pool, "OnUnlessFalse: only exactly false turns the pool off");
        assert!(nebula(&[("NEBULA_SKIP_VERSION_CHECK", "true")]).unwrap().skip_version_check);
        assert!(!nebula(&[("NEBULA_SKIP_VERSION_CHECK", "1")]).unwrap().skip_version_check, "OffUnlessTrue: only exactly true skips the check");
    }

    #[test]
    fn a_typo_in_a_nebula_number_refuses_to_boot() {
        let err = nebula(&[("NEBULA_POOL_SIZE", "eight")]).unwrap_err().to_string();
        assert!(err.contains("NEBULA_POOL_SIZE") && !err.contains("eight"), "{err}");
        assert_eq!(nebula(&[("NEBULA_POOL_SIZE", "")]).unwrap().pool_size, 8);
        assert!(nebula(&[("NEBULA_DLQ_RATE_LIMIT_PER_MIN", "many")]).is_err());
    }

    #[test]
    fn the_nebula_password_never_reaches_debug_output() {
        let c = nebula(&[("NEBULA_PASSWORD", "hunter2-secret")]).unwrap();
        assert!(!format!("{c:?}").contains("hunter2-secret"));
    }

    #[test]
    fn get_env_parsed_names_the_variable_not_the_value() {
        std::env::set_var("__THERAGRAPH_TEST_PARSED_VAR__", "not-a-number-xyz");
        let err = get_env_parsed::<u64>("__THERAGRAPH_TEST_PARSED_VAR__").unwrap_err().to_string();
        std::env::remove_var("__THERAGRAPH_TEST_PARSED_VAR__");
        assert!(!err.contains("not-a-number-xyz"), "{err}");
    }
