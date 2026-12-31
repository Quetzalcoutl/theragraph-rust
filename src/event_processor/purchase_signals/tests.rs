use super::*;
use sqlx::PgPool;

fn row(log_index: Option<i32>) -> PurchaseRow {
    PurchaseRow {
        id: Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap(),
        inserted_at: NaiveDateTime::parse_from_str("2026-09-26 12:00:00", "%Y-%m-%d %H:%M:%S").unwrap(),
        buyer_address: "0xBUYER".into(),
        tx_hash: "0xabc".into(),
        block_number: 42,
        log_index,
        nft_uuid: Uuid::nil(),
        contract_address: "0xMARKET".into(),
        contract_type: Some("art".into()),
    }
}

#[test]
fn v2_event_id_is_keyed_by_log_index() {
    let e = event_for(&row(Some(7)));
    assert_eq!(e.event_type, "Purchase:7");
    assert_eq!(e.log_index, 7);
    assert_eq!(e.transaction_hash, "0xabc");
    assert_eq!(e.contract_address, "0xmarket");
    assert_eq!(e.contract_type, "art");
    assert_eq!(e.block_number, 42);
}

#[test]
fn v1_event_id_falls_back_to_purchase_id() {
    let e = event_for(&row(None));
    assert_eq!(e.event_type, "Purchase:11111111-2222-3333-4444-555555555555");
    assert_eq!(e.log_index, 0);
}

#[test]
fn two_sales_in_one_tx_get_distinct_event_ids() {
    // enrich_and_record_signal builds event_id = "{tx}:{event_type}".
    let a = event_for(&row(Some(3)));
    let b = event_for(&row(Some(9)));
    assert_ne!(
        format!("{}:{}", a.transaction_hash, a.event_type),
        format!("{}:{}", b.transaction_hash, b.event_type)
    );
}

#[test]
fn initial_cursor_starts_backfill_hours_ago() {
    let c = initial_cursor(48);
    let age = Utc::now().naive_utc() - c.inserted_at;
    assert!(age >= ChronoDuration::hours(48) && age < ChronoDuration::hours(48) + ChronoDuration::minutes(1));
    assert_eq!(c.id, Uuid::nil());
}

// DB-backed: the dev rec DB and Elixir DB share one database (same as
// recorder::tests). Skips without DATABASE_URL. Reads only — never touches
// the singleton cursor row a running service may own.
#[tokio::test]
async fn fetch_page_reads_purchases_after_the_cursor_in_order() {
    let Ok(url) = std::env::var("DATABASE_URL") else { return };
    let pool = IndexerDb::from_pool(PgPool::connect(&url).await.expect("connect"));

    let creator = format!("0x{}", Uuid::new_v4().simple());
    let nft_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO nfts (id, contract_address, contract_type, creator_address, owner_address, inserted_at, updated_at) \
         VALUES ($1, '0xpurchasesignaltestpurchasesignaltest00', 'art', $2, $2, NOW(), NOW())",
    )
    .bind(nft_id)
    .bind(&creator)
    .execute(pool.pool())
    .await
    .expect("insert nft");

    let t0 = (Utc::now() - ChronoDuration::seconds(10)).naive_utc();
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    for (id, secs) in [(first, 1i64), (second, 2)] {
        sqlx::query(
            "INSERT INTO purchases (id, buyer_address, tx_hash, block_number, nft_id, inserted_at, updated_at) \
             VALUES ($1, $2, $3, 1, $4, $5, $5)",
        )
        .bind(id)
        .bind(format!("0x{}", Uuid::new_v4().simple()))
        .bind(format!("0x{}", Uuid::new_v4().simple()))
        .bind(nft_id)
        .bind(t0 + ChronoDuration::seconds(secs))
        .execute(pool.pool())
        .await
        .expect("insert purchase");
    }

    let page = fetch_page(&pool, Cursor { inserted_at: t0, id: Uuid::nil() }).await.expect("fetch");
    let ours: Vec<_> = page.iter().filter(|r| r.nft_uuid == nft_id).collect();
    assert_eq!(ours.iter().map(|r| r.id).collect::<Vec<_>>(), vec![first, second]);
    assert_eq!(ours[0].contract_type.as_deref(), Some("art"));

    // Strictly after: a cursor at the first row returns only the second.
    let after_first = Cursor { inserted_at: ours[0].inserted_at, id: first };
    let page = fetch_page(&pool, after_first).await.expect("fetch");
    assert!(page.iter().filter(|r| r.nft_uuid == nft_id).all(|r| r.id == second));

    sqlx::query("DELETE FROM nfts WHERE id = $1").bind(nft_id).execute(pool.pool()).await.ok();
}

/// A creator's work in the Elixir DB and the follower's cursor put back to where it was afterwards. Runs `poll_once`, which
/// moves the singleton cursor: only against a scratch database (PURCHASE_FOLLOWER_LIVE=1, DATABASE_URL, and ELIXIR_DATABASE_URL
/// when the two are not one).
struct Follower {
    rec: RankerDb,
    elixir: IndexerDb,
    work: Uuid,
}

impl Follower {
    async fn live() -> Option<Self> {
        std::env::var("PURCHASE_FOLLOWER_LIVE").ok()?;
        let rec_url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        let elixir_url = std::env::var("ELIXIR_DATABASE_URL").unwrap_or_else(|_| rec_url.clone());
        let rec = RankerDb::from_pool(PgPool::connect(&rec_url).await.expect("connect rec"));
        let elixir = IndexerDb::from_pool(PgPool::connect(&elixir_url).await.expect("connect elixir"));
        let creator = format!("0x{}", Uuid::new_v4().simple());
        let work = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO nfts (id, contract_address, contract_type, creator_address, owner_address, inserted_at, updated_at) \
             VALUES ($1, '0xpurchasefollowertestpurchasefollower0', 'art', $2, $2, NOW(), NOW())",
        )
        .bind(work)
        .bind(&creator)
        .execute(elixir.pool())
        .await
        .expect("insert work");
        Some(Self { rec, elixir, work })
    }

    async fn sale(&self, id: Uuid, at: NaiveDateTime) -> String {
        let buyer = format!("0x{}", Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO purchases (id, buyer_address, tx_hash, block_number, nft_id, log_index, inserted_at, updated_at) \
             VALUES ($1, $2, $3, 1, $4, 0, $5, $5)",
        )
        .bind(id)
        .bind(&buyer)
        .bind(format!("0x{}", Uuid::new_v4().simple()))
        .bind(self.work)
        .bind(at)
        .execute(self.elixir.pool())
        .await
        .expect("insert sale");
        buyer
    }

    /// Purchase signals the feed can see for `buyer`: the feed reads the Elixir DB.
    async fn signals(&self, buyer: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM user_interactions WHERE user_address = $1 AND interaction_type = 'purchase'")
            .bind(buyer)
            .fetch_one(self.elixir.pool())
            .await
            .expect("count")
    }

    async fn clean(&self, buyers: &[String]) {
        for buyer in buyers {
            for sql in ["DELETE FROM user_interactions WHERE user_address = $1", "DELETE FROM user_preferences WHERE user_address = $1"] {
                sqlx::query(sql).bind(buyer).execute(self.elixir.pool()).await.ok();
            }
        }
        sqlx::query("DELETE FROM nfts WHERE id = $1").bind(self.work).execute(self.elixir.pool()).await.ok();
        sqlx::query("DELETE FROM purchase_signal_cursor").execute(self.rec.pool()).await.ok();
    }
}

// One test, one cursor row: run in one piece so nothing else moves it in between.
#[tokio::test]
async fn a_sale_reaches_the_feed_and_a_late_row_is_not_skipped() {
    let Some(f) = Follower::live().await else { return };
    sqlx::query("DELETE FROM purchase_signal_cursor").execute(f.rec.pool()).await.expect("reset cursor");
    let now = Utc::now().naive_utc();
    let second = now - ChronoDuration::nanoseconds(i64::from(now.and_utc().timestamp_subsec_nanos()));

    let high = Uuid::parse_str(&format!("ffffffff{}", &Uuid::new_v4().simple().to_string()[8..])).unwrap();
    let first_buyer = f.sale(high, second).await;
    poll_once(&f.rec, &f.elixir, None, 1).await.expect("poll");
    assert_eq!(f.signals(&first_buyer).await, 1, "the sale must be recorded where the feed reads");

    // Committed after the poll, in the same second, with an id that sorts before the saved place.
    let low = Uuid::parse_str(&format!("00000000{}", &Uuid::new_v4().simple().to_string()[8..])).unwrap();
    let late_buyer = f.sale(low, second).await;
    poll_once(&f.rec, &f.elixir, None, 1).await.expect("poll again");
    assert_eq!(f.signals(&late_buyer).await, 1, "a late row behind the cursor");
    assert_eq!(f.signals(&first_buyer).await, 1, "reading a sale again records nothing");
    assert_eq!(load_cursor(&f.rec).await.expect("cursor").expect("saved").id, high, "the saved place never moves back");

    f.clean(&[first_buyer, late_buyer]).await;
}
