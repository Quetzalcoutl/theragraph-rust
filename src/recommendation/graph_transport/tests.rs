use super::*;

    /// Regression test for the prompt-detection hang: requires a real
    /// nebula-console binary on PATH and a live graphd (defaults to
    /// 127.0.0.1:9669, matching local docker-compose). Not run by default —
    /// `cargo test -- --ignored nebula_pool_transport_connects_and_queries`.
    /// A pure-unit test cannot catch this class of bug: the hang only occurs
    /// against a real subprocess's raw stdout bytes, not any mock transport.
    #[tokio::test]
    #[ignore]
    async fn nebula_pool_transport_connects_and_queries() {
        unsafe {
            std::env::set_var("NEBULA_HOST", "127.0.0.1");
            std::env::set_var("NEBULA_POOL_SIZE", "2");
        }
        let pool = NebulaPoolTransport::from_env()
            .await
            .expect("pool should connect to live Nebula");
        let output = pool.execute(&Stmt::constant("SHOW HOSTS;")).await.expect("query should succeed");
        assert!(output.contains("ONLINE"), "expected SHOW HOSTS output, got: {output}");
    }

// ── Framing of the interactive console, against a scripted console ───────────
//
// The scripted console reproduces what a real `nebula-console 3.8.0` writes to a pipe, captured raw:
// the prompt has no newline after it and the NEXT statement's output starts on the same line
// (`(root@nebula) [theragraph]> +-----+`). It answers each stdin line with `answer(line)`.

mod framing {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

    const DATE: &str = "Thu, 03 Dec 2026 04:37:53 -04";
    const USE_OK: &str = "Execution succeeded (time spent 8.971ms/15.289785ms)";
    const TABLE_ROW: &str = "+---------------------------------------------------+-----------+------+\n\
| src                                               | dst       | rank |\n\
+---------------------------------------------------+-----------+------+\n\
| \"user:0x00000000000000000000000000000000000d1e5e\" | \"genre:7\" | 0    |\n\
+---------------------------------------------------+-----------+------+\n\
Got 1 rows (time spent 20.287ms/28.918857ms)";
    const EMPTY: &str = "Empty set (time spent 1.2ms/2.0ms)";
    const ERR: &str = "[ERROR (-1009)]: SemanticError: `follows' not found in space [theragraph].";

    /// What the console prints for one statement line.
    fn answer(stmt: &str) -> String {
        let stmt = stmt.trim();
        if stmt.starts_with("USE ") {
            USE_OK.to_owned()
        } else if stmt.starts_with("YIELD \"__EOQ_") {
            // `YIELD "__EOQ_7__" AS eoq;` -> a one-row table carrying the marker
            let marker = stmt.split('"').nth(1).unwrap().to_owned();
            format!(
                "+-------------+\n| eoq         |\n+-------------+\n| \"{marker}\" |\n+-------------+\nGot 1 rows (time spent 1ms/2ms)"
            )
        } else if stmt.contains("OVER genre_preference") {
            TABLE_ROW.to_owned()
        } else if stmt.contains("OVER nothing") {
            EMPTY.to_owned()
        } else if stmt.contains("OVER follows") {
            ERR.to_owned()
        } else {
            format!("UNSCRIPTED {stmt}")
        }
    }

    /// A console on the other end of two pipes. Dropping the returned halves ends it.
    fn console() -> (DuplexStream, DuplexStream) {
        let (stdin_w, stdin_r) = tokio::io::duplex(64 * 1024);
        let (mut stdout_w, stdout_r) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            stdout_w.write_all(b"\nWelcome!\n\n(root@nebula) [(none)]> ").await.ok();
            let mut lines = BufReader::new(stdin_r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                // output follows the prompt on the same line; a blank line, the date, a blank line, the next prompt
                let out = format!("{}\n\n{DATE}\n\n(root@nebula) [theragraph]> ", answer(&line));
                // a real console flushes in chunks: split mid-line to prove the reader does not rely on write boundaries
                let (a, b) = out.split_at(out.len() / 2);
                stdout_w.write_all(a.as_bytes()).await.ok();
                tokio::task::yield_now().await;
                stdout_w.write_all(b.as_bytes()).await.ok();
            }
        });
        (stdin_w, stdout_r)
    }

    async fn session() -> NebulaSession<DuplexStream, DuplexStream> {
        let (w, r) = console();
        let mut s = NebulaSession::from_parts(w, r);
        s.drain_until_prompt().await.expect("startup prompt");
        s
    }

    fn rows(out: &str) -> Vec<&str> {
        out.lines().filter(|l| l.trim_start().starts_with('|')).collect()
    }

    #[tokio::test]
    async fn a_read_returns_its_own_table_not_just_the_use_acknowledgement() {
        let mut s = session().await;
        let out = s
            .execute("USE theragraph;\nGO FROM \"user:0xd1e5e\" OVER genre_preference YIELD src(edge) AS src;")
            .await
            .unwrap();
        assert!(out.contains(USE_OK), "USE acknowledgement is part of the output: {out}");
        assert!(out.contains("\"genre:7\""), "the table must be read, got: {out}");
        assert!(out.contains("Got 1 rows"), "{out}");
    }

    #[tokio::test]
    async fn two_queries_in_a_row_each_get_their_own_output() {
        let mut s = session().await;
        let first = s.execute("USE theragraph;\nGO FROM \"a\" OVER genre_preference YIELD x;").await.unwrap();
        let second = s.execute("USE theragraph;\nGO FROM \"b\" OVER nothing YIELD x;").await.unwrap();
        assert!(first.contains("\"genre:7\""), "first: {first}");
        assert!(second.contains("Empty set"), "second must be ITS answer: {second}");
        assert!(!second.contains("genre:7"), "second leaked the first query's table: {second}");
        assert_eq!(rows(&second).len(), 0, "{second}");
    }

    #[tokio::test]
    async fn an_error_ends_the_response_and_the_session_stays_in_step() {
        let mut s = session().await;
        let err = s.execute("USE theragraph;\nGO FROM \"a\" OVER follows YIELD x;").await.unwrap_err();
        assert!(err.to_string().contains("[ERROR (-1009)]"), "{err}");
        // the very next query must get its own answer, not the error's leftovers
        let ok = s.execute("USE theragraph;\nGO FROM \"a\" OVER genre_preference YIELD x;").await.unwrap();
        assert!(ok.contains("\"genre:7\"") && !ok.contains("ERROR"), "{ok}");
    }

    #[tokio::test]
    async fn the_marker_statement_never_shows_in_the_output() {
        let mut s = session().await;
        let out = s.execute("USE theragraph;\nGO FROM \"b\" OVER nothing YIELD x;").await.unwrap();
        assert!(!out.contains("__EOQ_") && !out.contains("eoq"), "{out}");
    }

    #[tokio::test]
    async fn many_mixed_queries_never_drift() {
        let mut s = session().await;
        for i in 0..12 {
            let (q, want): (&str, &str) = match i % 3 {
                0 => ("GO FROM \"a\" OVER genre_preference YIELD x;", "genre:7"),
                1 => ("GO FROM \"a\" OVER nothing YIELD x;", "Empty set"),
                _ => ("GO FROM \"a\" OVER follows YIELD x;", "ERROR"),
            };
            let res = s.execute(&format!("USE theragraph;\n{q}")).await;
            let got = match &res { Ok(o) => o.clone(), Err(e) => e.to_string() };
            assert!(got.contains(want), "query {i} ({q}) got someone else's answer: {got}");
        }
    }
}

// ── Live: one pool session, mixed queries back to back ───────────────────────

/// Five different two-statement queries on ONE pooled session; each answer must be its own. Reads
/// only (`SHOW`, a `GO`/`FETCH` on vertices that do not exist, one deliberate error). Run with
/// `CARGO_INCREMENTAL=0 cargo test --all-targets -- --ignored pool_transport`; skips (passes with a
/// message) when no Nebula answers on NEBULA_HOST (default 127.0.0.1) : NEBULA_PORT (default 9669).
#[tokio::test]
#[ignore]
async fn pool_transport_keeps_every_answer_with_its_own_query() {
    let host = std::env::var("NEBULA_HOST").unwrap_or_else(|_| "127.0.0.1".to_owned());
    let port = std::env::var("NEBULA_PORT").unwrap_or_else(|_| "9669".to_owned());
    let reachable = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::net::TcpStream::connect(format!("{host}:{port}")),
    )
    .await;
    if !matches!(reachable, Ok(Ok(_))) {
        eprintln!("SKIPPED pool_transport: no Nebula at {host}:{port} (set NEBULA_HOST / NEBULA_PORT)");
        return;
    }
    unsafe {
        std::env::set_var("NEBULA_HOST", &host);
        std::env::set_var("NEBULA_PORT", &port);
        std::env::set_var("NEBULA_POOL_SIZE", "1"); // ONE session: every query shares one console
    }
    let pool = NebulaPoolTransport::from_env().await.expect("pool should connect to live Nebula");

    let spaces   = Stmt::constant("USE theragraph;\nSHOW SPACES;");
    let go_empty = Stmt::constant("USE theragraph;\nGO FROM \"no-such\" OVER follows YIELD dst(edge) AS d;");
    let fetch    = Stmt::constant("USE theragraph;\nFETCH PROP ON user \"no-such-vertex\" YIELD vertex AS v;");
    let broken   = Stmt::constant("USE theragraph;\nGO FROM \"x\" OVER no_such_edge_zzz;");
    let hosts    = Stmt::constant("USE theragraph;\nSHOW HOSTS;");

    // Run the sequence twice so the second round proves nothing was left over from the first.
    for round in 0..2 {
        let a = pool.execute(&spaces).await.expect("SHOW SPACES");
        assert!(a.contains("\"theragraph\"") && a.contains("Got "), "round {round} spaces: {a}");
        assert!(!a.contains("ONLINE") && !a.contains("Empty set"), "round {round} spaces leaked: {a}");

        let b = pool.execute(&go_empty).await.expect("GO on a missing vertex");
        assert!(b.contains("Empty set") && b.contains("| d "), "round {round} go: {b}");
        assert!(!b.contains("theragraph\""), "round {round} go leaked the previous answer: {b}");

        let c = pool.execute(&fetch).await.expect("FETCH on a missing vertex");
        assert!(c.contains("Empty set") && c.contains("| v "), "round {round} fetch: {c}");
        assert!(!c.contains("| d "), "round {round} fetch leaked the previous answer: {c}");

        let e = pool.execute(&broken).await.expect_err("an unknown edge type must be an error");
        assert!(e.to_string().contains("no_such_edge_zzz"), "round {round} error: {e}");

        let d = pool.execute(&hosts).await.expect("SHOW HOSTS");
        assert!(d.contains("ONLINE"), "round {round} hosts: {d}");
        assert!(!d.contains("ERROR") && !d.contains("no_such_edge_zzz"), "round {round} hosts leaked the error: {d}");
        assert!(!d.contains("__EOQ_"), "round {round} marker visible: {d}");
    }
}

#[test]
fn a_line_the_console_would_cut_is_refused_and_many_short_lines_are_not() {
    let short = "x".repeat(LINE_MAX_CHARS);
    assert!(check_lines(&format!("{short}\n{short}\n{short}")).is_ok());
    assert!(check_lines(&format!("USE theragraph;\n{short}x")).is_err());
}
