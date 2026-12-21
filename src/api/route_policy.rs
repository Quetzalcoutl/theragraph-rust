//! Which routes the Next.js door may reach, and which are for the service's other callers only.
//!
//! The Next.js app forwards a request to this service with the internal key. That key is also what Elixir (the indexer) presents for its own calls, so the key alone cannot tell
//! the two apart. The app now serves an allowlist; this table is the same list on this side, so a mistake in the door cannot reach a write, verify or admin route:
//!
//! * `Allowed`      what the Next app calls: through the /api/recommendations door AND directly from server routes (lib/backends RUST_API / rustFetch). Node's fetch carries the
//!                  `sec-fetch-mode` marker, so a route the app calls directly must be Allowed here.
//! * `InternalOnly` everything the door never forwards: refused when the request carries a marker of having passed through a browser-facing proxy (see `looks_proxied`).
//! * `Unknown`      not a route of this service: 404.
//!
//! Each route also says how it is guarded (`Auth`), and `enforce` does that check, once, for the whole router, so no handler repeats it:
//!
//! * `Public`      no key: anyone who gets past the policy above may call it.
//! * `NeedsKey`    the `x-api-key` header must match `INTERNAL_API_KEY` (constant time; an unset or empty key matches nothing). Refused with a bare 401, after the 404 rules above.
//! * `OwnSecret`   the handler checks its own secret (`/metrics` the `x-metrics-secret`, `/admin/phase-shadow` a non-empty `x-api-key`); `enforce` leaves it alone.
//!
//! `ROUTES` is checked against the router's own `.route(...)` lines by a test, so a route added to the router fails the build until it is classified here.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutePolicy {
    Allowed,
    InternalOnly,
    Unknown,
}

/// How `enforce` guards a route (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    Public,
    NeedsKey,
    OwnSecret,
}

/// `INTERNAL_API_KEY` as `enforce` needs it: read once at startup, `None` when unset (then every `NeedsKey` route is refused: fail-closed).
#[derive(Clone)]
pub struct InternalKey(Option<Arc<str>>);

impl InternalKey {
    pub fn new(key: Option<String>) -> Self {
        Self(key.map(Arc::from))
    }
}

type Route = (&'static str, &'static str, RoutePolicy, Auth);

/// `(method, pattern, policy, auth)`. `{}`-style segments match any one non-empty segment. HEAD is treated as GET.
pub const ROUTES: &[Route] = &[
    allowed("GET", "/health", Auth::Public),
    allowed("GET", "/readyz", Auth::Public),
    allowed("GET", "/api/v1/feed/{user_address}", Auth::NeedsKey),
    allowed("GET", "/api/v1/enhanced-feed/{user_address}", Auth::NeedsKey),
    allowed("GET", "/api/v1/recommendations/{user_address}", Auth::NeedsKey),
    allowed("GET", "/api/v1/trending", Auth::Public),
    allowed("POST", "/api/v1/interactions", Auth::NeedsKey),
    allowed("POST", "/api/v1/interactions/batch", Auth::NeedsKey),
    allowed("GET", "/api/v1/preferences/{user_address}", Auth::NeedsKey),
    allowed("GET", "/api/v1/boards/topics", Auth::Public),
    allowed("POST", "/api/v1/companion-signal", Auth::NeedsKey),
    allowed("DELETE", "/api/v1/companion-signal", Auth::NeedsKey),
    allowed("GET", "/api/v1/genre-preferences/{user_address}", Auth::NeedsKey),
    allowed("POST", "/api/v1/genre-preferences/{user_address}", Auth::NeedsKey),
    internal("POST", "/api/v1/crypto/dilithium/verify", Auth::NeedsKey),
    internal("POST", "/api/v1/crypto/eth/verify", Auth::NeedsKey),
    internal("GET", "/api/v1/users/suggestions/{viewer_address}/{creator_address}", Auth::NeedsKey),
    internal("GET", "/metrics", Auth::OwnSecret),
    internal("POST", "/api/v1/preferences/seed", Auth::NeedsKey),
    internal("POST", "/api/v1/users/{addr}/genesis_seed", Auth::NeedsKey),
    internal("DELETE", "/api/v1/users/{user_address}", Auth::NeedsKey),
    internal("POST", "/api/v1/preferences/tags", Auth::NeedsKey),
    internal("POST", "/admin/phase-shadow", Auth::OwnSecret),
    internal("POST", "/admin/rebuild-preferences/{user_address}", Auth::NeedsKey),
    internal("POST", "/admin/rebuild-preferences", Auth::NeedsKey),
    internal("POST", "/admin/backfill-nft-tags", Auth::NeedsKey),
    internal("GET", "/api/v1/boards/topics/{slug}/posts", Auth::Public),
    internal("GET", "/api/v1/boards/posts/{id}", Auth::Public),
    internal("GET", "/api/v1/boards/posts/{id}/replies", Auth::Public),
];

const fn allowed(method: &'static str, pattern: &'static str, auth: Auth) -> Route {
    (method, pattern, RoutePolicy::Allowed, auth)
}

const fn internal(method: &'static str, pattern: &'static str, auth: Auth) -> Route {
    (method, pattern, RoutePolicy::InternalOnly, auth)
}

/// The manifest the app tests against: every route with its policy (sorted by path, then method) and the contract constants, as pretty JSON with a trailing newline. Built only
/// from `ROUTES` and `crate::contract`, so there is nothing to retype. Written to `contract/route_manifest.json` by the test that pins it.
#[cfg(test)]
pub(crate) fn route_manifest() -> String {
    use crate::contract::{MAX_GENRE_SLUGS, MAX_GENRE_SLUG_LEN, MIN_LISTEN_MS, TIME_CONTEXT_MAX_LEN};
    use serde_json::json;
    let mut routes: Vec<(&str, &str, &str)> = ROUTES
        .iter()
        .map(|(method, path, policy, _)| (*method, *path, match policy {
            RoutePolicy::Allowed => "allowed",
            RoutePolicy::InternalOnly => "internal_only",
            RoutePolicy::Unknown => "unknown",
        }))
        .collect();
    routes.sort_by_key(|(method, path, _)| (*path, *method));
    let manifest = json!({
        "routes": routes.iter().map(|(method, path, policy)| json!({ "method": method, "path": path, "policy": policy })).collect::<Vec<_>>(),
        "constants": {
            "max_genre_slugs": MAX_GENRE_SLUGS,
            "max_genre_slug_len": MAX_GENRE_SLUG_LEN,
            "min_listen_ms": MIN_LISTEN_MS,
            "time_context_max_len": TIME_CONTEXT_MAX_LEN,
            "time_context_charset": "a-z0-9_-",
        },
    });
    serde_json::to_string_pretty(&manifest).expect("a json! value serialises") + "\n"
}

fn matches(pattern: &str, path: &str) -> bool {
    let mut p = pattern.split('/');
    let mut q = path.split('/');
    loop {
        match (p.next(), q.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if a.starts_with('{') => {
                if b.is_empty() {
                    return false;
                }
            }
            (Some(a), Some(b)) if a == b => {}
            _ => return false,
        }
    }
}

/// The policy and the guard of one request; an unlisted route is `Unknown` (and `enforce` answers 404 before the guard matters).
fn classify(method: &Method, path: &str) -> (RoutePolicy, Auth) {
    let method = if method == Method::HEAD { "GET" } else { method.as_str() };
    ROUTES
        .iter()
        .find(|(m, pattern, _, _)| *m == method && matches(pattern, path))
        .map_or((RoutePolicy::Unknown, Auth::Public), |(_, _, policy, auth)| (*policy, *auth))
}

#[cfg(test)]
pub fn route_policy(method: &Method, path: &str) -> RoutePolicy {
    classify(method, path).0
}

#[cfg(test)]
pub fn route_auth(method: &Method, path: &str) -> Auth {
    classify(method, path).1
}

/// Headers a request only has when it came through a browser-facing hop: a reverse proxy (`x-forwarded-*`, `x-real-ip`, `forwarded`), a browser (`origin`) or a `fetch()`
/// implementation (`sec-fetch-mode`, which Node's fetch, the Next.js door, adds by itself and the caller cannot remove). Elixir's HTTP client and operator `curl` send none of them.
pub fn looks_proxied(headers: &HeaderMap) -> bool {
    ["sec-fetch-mode", "x-forwarded-for", "x-forwarded-host", "x-real-ip", "forwarded", "origin"].iter().any(|h| headers.contains_key(*h))
}

/// Middleware: unknown route -> 404; an internal-only route reached through a proxy hop -> 404 (indistinguishable from not existing); a `NeedsKey` route without the
/// right `x-api-key` -> a bare 401. Everything else is untouched.
pub async fn enforce(State(key): State<InternalKey>, req: Request, next: Next) -> Response {
    let (policy, auth) = classify(req.method(), req.uri().path());
    match policy {
        RoutePolicy::Allowed => {}
        RoutePolicy::InternalOnly if !looks_proxied(req.headers()) => {}
        _ => return StatusCode::NOT_FOUND.into_response(),
    }
    if auth == Auth::NeedsKey {
        if let Err(refusal) = super::require_internal_key(req.headers(), key.0.as_deref()) {
            return refusal.into_response();
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    /// Every `.route("path", get|post|delete(` in the sources, as (METHOD, path).
    fn registered_routes() -> Vec<(String, String)> {
        let mut out = Vec::new();
        for src in [include_str!("mod.rs"), include_str!("../boards/mod.rs")] {
            for line in src.lines() {
                let line = line.trim();
                let Some(rest) = line.strip_prefix(".route(\"") else { continue };
                let Some((path, rest)) = rest.split_once('"') else { continue };
                let rest = rest.trim_start_matches(',').trim();
                let method = if rest.starts_with("get(") {
                    "GET"
                } else if rest.starts_with("post(") {
                    "POST"
                } else if rest.starts_with("delete(") {
                    "DELETE"
                } else {
                    panic!("route {path}: unrecognised method in `{rest}`; teach this test and ROUTES about it")
                };
                out.push((method.to_owned(), path.to_owned()));
            }
        }
        out
    }

    fn concrete(pattern: &str) -> String {
        pattern.split('/').map(|s| if s.starts_with('{') { "x" } else { s }).collect::<Vec<_>>().join("/")
    }

    /// The committed `contract/route_manifest.json` is what `route_manifest()` produces from `ROUTES` and the contract constants. The app keeps a byte copy of it and tests
    /// its own proxy allowlist and constants against that copy. Regenerate: `UPDATE_ROUTE_MANIFEST=1 cargo test --all-targets route_manifest`.
    #[test]
    fn route_manifest_file_is_what_the_table_and_constants_produce() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("contract/route_manifest.json");
        let fresh = route_manifest();
        if std::env::var_os("UPDATE_ROUTE_MANIFEST").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &fresh).unwrap();
        }
        let committed = std::fs::read_to_string(&path).unwrap_or_else(|_| "<missing>".to_owned());
        assert_eq!(committed, fresh, "contract/route_manifest.json is stale or missing: UPDATE_ROUTE_MANIFEST=1 cargo test --all-targets route_manifest, then sync the app's copy");
    }

    #[test]
    fn the_router_has_routes_to_check() {
        assert!(registered_routes().len() >= 20);
    }

    #[test]
    fn every_registered_route_has_a_policy() {
        for (method, path) in registered_routes() {
            let m: Method = method.parse().unwrap();
            assert_ne!(route_policy(&m, &concrete(&path)), RoutePolicy::Unknown, "{method} {path} is registered in the router but has no policy in ROUTES");
        }
    }

    #[test]
    fn the_table_lists_no_route_the_router_does_not_have() {
        let reg = registered_routes();
        for (method, pattern, _, _) in ROUTES {
            assert!(reg.iter().any(|(m, p)| m == method && p == pattern), "ROUTES has {method} {pattern} but the router does not");
        }
        assert_eq!(ROUTES.len(), reg.len(), "ROUTES and the router differ in size");
    }

    #[test]
    fn what_the_next_door_forwards_is_allowed() {
        let cases = [
            ("GET", "/health"),
            ("GET", "/api/v1/boards/topics"),
            ("POST", "/api/v1/interactions"),
            ("POST", "/api/v1/interactions/batch"),
            ("GET", "/api/v1/preferences/0xabc"),
            ("GET", "/api/v1/feed/0xabc"),
            ("GET", "/api/v1/enhanced-feed/0xabc"),
            ("GET", "/api/v1/recommendations/0xabc"),
            ("GET", "/api/v1/trending"),
        ];
        for (m, p) in cases {
            assert_eq!(route_policy(&m.parse().unwrap(), p), RoutePolicy::Allowed, "{m} {p}");
        }
    }

    /// Calls the Next app makes to this service DIRECTLY (server-side fetch through lib/backends RUST_API / rustFetch), not through the /api/recommendations proxy. Node's fetch
    /// carries `sec-fetch-mode`, so every one of these must be Allowed or the app silently loses the feature. Source: the app's `git grep RUST_API|rustFetch`.
    #[test]
    fn what_the_next_app_calls_directly_is_allowed() {
        let callers = [
            ("src/app/api/discover/route.ts", "GET", "/api/v1/enhanced-feed/0xabc"),
            ("src/lib/feed/buildForYouRoute.ts", "GET", "/api/v1/feed/0xabc"),
            ("src/lib/feed/buildForYouRoute.ts", "GET", "/api/v1/recommendations/0xabc"),
            ("src/lib/feed/buildForYouRoute.ts", "GET", "/api/v1/trending"),
            ("src/lib/hot-nft-fetchers.ts", "GET", "/api/v1/trending"),
            ("src/app/api/vid/trending/route.ts", "GET", "/api/v1/trending"),
            ("src/lib/companion/buildCompanionSignalRoute.ts", "POST", "/api/v1/companion-signal"),
            ("src/app/api/music/companion-signals/route.ts", "DELETE", "/api/v1/companion-signal"),
            ("src/app/api/music/listen/route.ts", "POST", "/api/v1/interactions"),
            ("src/app/api/vid/watch/route.ts", "POST", "/api/v1/interactions"),
            ("src/app/api/health/route.ts", "GET", "/health"),
            ("src/app/api/profile/favorite-genres/route.ts", "GET", "/api/v1/genre-preferences/0xabc"),
            ("src/app/api/profile/favorite-genres/route.ts", "POST", "/api/v1/genre-preferences/0xabc"),
            ("src/hooks/useBoardTopics.ts (browser, via the proxy)", "GET", "/api/v1/boards/topics"),
        ];
        for (caller, m, p) in callers {
            assert_eq!(route_policy(&m.parse().unwrap(), p), RoutePolicy::Allowed, "{caller} calls {m} {p}");
        }
    }

    #[test]
    fn writes_verifies_and_admin_jobs_are_internal_only() {
        let cases = [
            ("POST", "/api/v1/preferences/seed"),
            ("POST", "/api/v1/preferences/tags"),
            ("POST", "/api/v1/users/0xabc/genesis_seed"),
            ("DELETE", "/api/v1/users/0xabc"),
            ("POST", "/api/v1/crypto/dilithium/verify"),
            ("POST", "/api/v1/crypto/eth/verify"),
            ("GET", "/api/v1/users/suggestions/0xa/0xb"),
            ("POST", "/admin/phase-shadow"),
            ("POST", "/admin/rebuild-preferences"),
            ("POST", "/admin/rebuild-preferences/0xabc"),
            ("POST", "/admin/backfill-nft-tags"),
            ("GET", "/metrics"),
        ];
        for (m, p) in cases {
            assert_eq!(route_policy(&m.parse().unwrap(), p), RoutePolicy::InternalOnly, "{m} {p}");
        }
    }

    #[test]
    fn unlisted_paths_and_methods_are_unknown() {
        for (m, p) in [("GET", "/"), ("GET", "/admin/rebuild-preferences"), ("DELETE", "/api/v1/interactions"), ("GET", "/api/v1/feed/"), ("GET", "/api/v1/feed/a/b"), ("GET", "/nope")] {
            assert_eq!(route_policy(&m.parse().unwrap(), p), RoutePolicy::Unknown, "{m} {p}");
        }
    }

    #[test]
    fn head_is_policed_like_get() {
        assert_eq!(route_policy(&Method::HEAD, "/api/v1/trending"), RoutePolicy::Allowed);
        assert_eq!(route_policy(&Method::HEAD, "/metrics"), RoutePolicy::InternalOnly);
    }

    #[test]
    fn proxy_markers_are_recognised() {
        for name in ["sec-fetch-mode", "x-forwarded-for", "x-forwarded-host", "x-real-ip", "forwarded", "origin"] {
            let mut h = HeaderMap::new();
            h.insert(name, HeaderValue::from_static("v"));
            assert!(looks_proxied(&h), "{name}");
        }
        let mut plain = HeaderMap::new();
        plain.insert("x-api-key", HeaderValue::from_static("k"));
        plain.insert("content-type", HeaderValue::from_static("application/json"));
        assert!(!looks_proxied(&plain));
    }

    /// One request through `enforce` in front of a handler that always says "ok", with `INTERNAL_API_KEY` set to `key`: the status and the body.
    async fn door(method: &str, path: &str, headers: &[(&str, &str)], key: Option<&str>) -> (StatusCode, String) {
        use axum::{body::Body, routing::any, Router};
        use tower::ServiceExt;
        let app = Router::new()
            .route("/{*rest}", any(|| async { "ok" }))
            .route("/health", any(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(InternalKey::new(key.map(str::to_owned)), enforce));
        let mut req = axum::http::Request::builder().method(method).uri(path);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn status(method: &str, path: &str, header: Option<(&str, &str)>) -> StatusCode {
        let headers: Vec<(&str, &str)> = header.into_iter().collect();
        door(method, path, &headers, Some("s3cret")).await.0
    }

    #[tokio::test]
    async fn the_middleware_applies_the_policy() {
        assert_eq!(status("GET", "/health", None).await, StatusCode::OK);
        assert_eq!(status("GET", "/health", Some(("sec-fetch-mode", "cors"))).await, StatusCode::OK);
        assert_eq!(status("POST", "/admin/rebuild-preferences", Some(("x-api-key", "s3cret"))).await, StatusCode::OK);
        assert_eq!(status("POST", "/admin/rebuild-preferences", Some(("sec-fetch-mode", "cors"))).await, StatusCode::NOT_FOUND);
        assert_eq!(status("POST", "/api/v1/crypto/eth/verify", Some(("x-forwarded-for", "1.2.3.4"))).await, StatusCode::NOT_FOUND);
        assert_eq!(status("GET", "/nope", None).await, StatusCode::NOT_FOUND);
    }

    // ── the key check (moved here from the handlers) ─────────────────────────────────────────────────────────

    /// Every route that is not `NeedsKey`, and why. A route missing from this list that the table calls `Public` or `OwnSecret` fails the test below: opening a route to
    /// callers without the key has to be written down twice, here and in `ROUTES`.
    const NOT_NEEDING_THE_KEY: &[(&str, &str, Auth)] = &[
        ("GET", "/health", Auth::Public),
        ("GET", "/readyz", Auth::Public),
        ("GET", "/api/v1/trending", Auth::Public), // RT-01: the same public feed for everyone
        ("GET", "/api/v1/boards/topics", Auth::Public),
        ("GET", "/api/v1/boards/topics/{slug}/posts", Auth::Public),
        ("GET", "/api/v1/boards/posts/{id}", Auth::Public),
        ("GET", "/api/v1/boards/posts/{id}/replies", Auth::Public),
        ("GET", "/metrics", Auth::OwnSecret), // x-metrics-secret, checked by the handler
        ("POST", "/admin/phase-shadow", Auth::OwnSecret), // the handler wants a non-empty x-api-key
    ];

    #[test]
    fn only_the_listed_routes_skip_the_key() {
        for (method, pattern, policy_auth) in ROUTES.iter().map(|(m, p, _, a)| (m, p, a)) {
            let expected = NOT_NEEDING_THE_KEY.iter().find(|(m, p, _)| m == method && p == pattern).map_or(Auth::NeedsKey, |(_, _, a)| *a);
            assert_eq!(*policy_auth, expected, "{method} {pattern}: ROUTES and the list of routes that skip the key disagree");
            let m: Method = method.parse().unwrap();
            assert_eq!(route_auth(&m, &concrete(pattern)), expected, "{method} {pattern}");
        }
        for (method, pattern, _) in NOT_NEEDING_THE_KEY {
            assert!(ROUTES.iter().any(|(m, p, _, _)| m == method && p == pattern), "{method} {pattern} is listed as skipping the key but is not a route");
        }
    }

    /// The check lives in `enforce` only. A handler that calls `require_internal_key` again would pass this table's check twice and hide a route that the table gets wrong.
    #[test]
    fn no_handler_checks_the_key_itself() {
        for (file, src) in [
            ("api/feed.rs", include_str!("feed.rs")),
            ("api/interaction.rs", include_str!("interaction.rs")),
            ("api/profile.rs", include_str!("profile.rs")),
            ("boards/mod.rs", include_str!("../boards/mod.rs")),
        ] {
            assert!(!src.contains("require_internal_key("), "{file} checks the key itself: classify the route `NeedsKey` in ROUTES instead");
        }
    }

    #[tokio::test]
    async fn a_needs_key_route_without_the_right_key_is_a_bare_401() {
        for headers in [&[][..], &[("x-api-key", "s3creX")][..], &[("x-api-key", "s3cre")][..], &[("x-api-key", "")][..]] {
            assert_eq!(door("POST", "/api/v1/interactions", headers, Some("s3cret")).await, (StatusCode::UNAUTHORIZED, String::new()), "{headers:?}");
            assert_eq!(door("GET", "/api/v1/feed/0xabc", headers, Some("s3cret")).await, (StatusCode::UNAUTHORIZED, String::new()), "{headers:?}");
            assert_eq!(door("POST", "/admin/rebuild-preferences", headers, Some("s3cret")).await, (StatusCode::UNAUTHORIZED, String::new()), "{headers:?}");
        }
    }

    #[tokio::test]
    async fn a_needs_key_route_with_the_key_passes() {
        for (m, p) in [("POST", "/api/v1/interactions"), ("GET", "/api/v1/feed/0xabc"), ("POST", "/api/v1/crypto/eth/verify"), ("DELETE", "/api/v1/users/0xabc")] {
            assert_eq!(door(m, p, &[("x-api-key", "s3cret")], Some("s3cret")).await, (StatusCode::OK, "ok".to_owned()), "{m} {p}");
        }
        // the Next door: an Allowed route reached with the proxy marker and the key
        assert_eq!(door("POST", "/api/v1/interactions", &[("x-api-key", "s3cret"), ("sec-fetch-mode", "cors")], Some("s3cret")).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_404_rules_come_before_the_key_check() {
        let proxied = [("x-api-key", "s3cret"), ("x-forwarded-for", "1.2.3.4")];
        assert_eq!(door("POST", "/api/v1/crypto/eth/verify", &proxied, Some("s3cret")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(door("POST", "/api/v1/crypto/eth/verify", &[("x-forwarded-for", "1.2.3.4")], Some("s3cret")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(door("GET", "/nope", &[], Some("s3cret")).await.0, StatusCode::NOT_FOUND);
    }

    /// Fail-closed: no configured key, or an empty one, matches nothing, not even a request that sends no key.
    #[tokio::test]
    async fn an_unset_or_empty_key_opens_nothing() {
        assert_eq!(door("POST", "/api/v1/interactions", &[("x-api-key", "anything")], None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(door("POST", "/api/v1/interactions", &[], None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(door("POST", "/api/v1/interactions", &[], Some("")).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(door("POST", "/api/v1/interactions", &[("x-api-key", "")], Some("")).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn public_and_own_secret_routes_are_not_touched() {
        for (m, p) in [("GET", "/health"), ("GET", "/readyz"), ("GET", "/api/v1/trending"), ("GET", "/api/v1/boards/topics"), ("GET", "/metrics"), ("POST", "/admin/phase-shadow")] {
            // no key, a wrong key and no configured key: `enforce` lets all of them through to the handler
            for (headers, key) in [(&[][..], Some("s3cret")), (&[("x-api-key", "wrong")][..], Some("s3cret")), (&[][..], None)] {
                assert_eq!(door(m, p, headers, key).await, (StatusCode::OK, "ok".to_owned()), "{m} {p} {headers:?} {key:?}");
            }
        }
    }
}
