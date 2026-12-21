    use super::*;

    #[test]
    fn normalizes_mixed_case() {
        let addr: EthAddress = "0xABCD1234abcd1234ABCD1234abcd1234ABCD1234".parse().unwrap();
        assert_eq!(addr.as_str(), "0xabcd1234abcd1234abcd1234abcd1234abcd1234");
    }

    #[test]
    fn rejects_short_address() {
        assert!("0x123".parse::<EthAddress>().is_err());
    }

    #[test]
    fn rejects_no_prefix() {
        assert!("abcd1234abcd1234abcd1234abcd1234abcd1234ab".parse::<EthAddress>().is_err());
    }

    #[test]
    fn cache_keys_are_lowercase() {
        let key = CacheKey::user_prefs("0xABCD1234abcd1234ABCD1234abcd1234ABCD1234");
        assert!(key.contains("0xabcd"));
        assert!(!key.contains("ABCD"));
    }

// ── the shared vectors (therawallet/protocol/address-vectors-v1.json) ───────────────────────────
// The same file the app, the indexer and the bundler run: what counts as an address can drift on one
// side only as a red test here. `normalize` rows are the REST path (fold, then check); `canonical`
// rows are the Kafka path (the input must already be the canonical spelling).

fn vectors() -> serde_json::Value {
    serde_json::from_str(include_str!("../../tests/fixtures/address-vectors-v1.json")).expect("the vectors file is JSON")
}

#[test]
fn the_shared_vectors_normalize_rows_fold_or_refuse() {
    for row in vectors()["normalize"].as_array().unwrap() {
        let input = row["input"].as_str().unwrap();
        let parsed = input.parse::<EthAddress>();
        match row["output"].as_str() {
            Some(want) => assert_eq!(parsed.unwrap_or_else(|e| panic!("{input:?} must parse: {e}")).as_str(), want),
            None => assert!(parsed.is_err(), "{input:?} must be refused"),
        }
    }
}

#[test]
fn the_shared_vectors_canonical_rows_are_taken_as_is_or_refused() {
    use crate::recommendation::schema_consts::ValidAddr;
    for row in vectors()["canonical"].as_array().unwrap() {
        let input = row["input"].as_str().unwrap();
        let want = row["canonical"].as_bool().unwrap();
        let got = ValidAddr::strict(input);
        assert_eq!(got.is_some(), want, "strict({input:?})");
        if let Some(addr) = got {
            assert_eq!(addr.as_str(), input, "strict never rewrites");
        }
    }
}
