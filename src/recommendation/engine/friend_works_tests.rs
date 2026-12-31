//! Friends bring works into the feed. Live (runs only with DATABASE_URL and REDIS_URL).

use sqlx::PgPool;

use super::RecommendationEngine;
use crate::recommendation::cache::RecCache;
use crate::recommendation::test_works;

#[tokio::test]
async fn an_old_work_friends_chose_enters_the_feed_and_the_wrong_ones_do_not() {
    let (Ok(database_url), Ok(redis_url)) = (std::env::var("DATABASE_URL"), std::env::var("REDIS_URL")) else { return };
    let pool = PgPool::connect(&database_url).await.expect("connect");
    let Some(cache) = RecCache::connect(&redis_url).await else { return };
    let someone = || format!("0x{}{}", uuid::Uuid::new_v4().simple(), &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let viewer = someone();

    // All too old for the recent list, and nothing in the viewer's taste points at them.
    let chosen = test_works::insert(&pool, "art", &someone(), "Plain", 200).await;
    let unchosen = test_works::insert(&pool, "art", &someone(), "Plain", 200).await;
    let own = test_works::insert(&pool, "art", &viewer, "Plain", 200).await;
    let seen = test_works::insert(&pool, "art", &someone(), "Plain", 200).await;
    let blocked = test_works::insert(&pool, "art", &someone(), "Plain", 200).await;
    let song = test_works::insert(&pool, "music", &someone(), "Plain", 200).await;
    let ids = [chosen, unchosen, own, seen, blocked, song];
    sqlx::query("UPDATE nfts SET is_blocked = true WHERE id = $1").bind(blocked).execute(&pool).await.expect("block");
    sqlx::query("INSERT INTO user_interactions (user_address, nft_id, interaction_type) VALUES ($1, $2, 'view')")
        .bind(&viewer)
        .bind(seen)
        .execute(&pool)
        .await
        .expect("seen");

    let engine = RecommendationEngine::new(crate::database::IndexerDb::from_pool(pool.clone())).with_cache(Some(cache.clone()));
    let feed = async |content_type| -> Vec<String> {
        let ranked = engine.get_enhanced_feed(&viewer, 20, 0, content_type).await.expect("feed");
        ranked.iter().map(|w| w.nft_id.to_string()).collect()
    };
    let before = feed(Some("art")).await;
    let scores: Vec<(String, f32)> = [chosen, own, seen, blocked, song].iter().map(|id| (id.to_string(), 0.7)).collect();
    cache.set_friend_scores(&viewer, &scores).await;
    let (art, music) = (feed(Some("art")).await, feed(Some("music")).await);
    let recs = engine.get_recommendations(&viewer, 20, Some("art"), true, &[]).await.expect("recommendations");

    cache.delete_friend_scores(&viewer).await;
    cache.delete_recommendations(&viewer).await;
    cache.delete_user_prefs(&viewer).await;
    for delete in [
        "DELETE FROM recommendation_cache WHERE user_address = $1",
        "DELETE FROM user_preferences WHERE user_address = $1",
    ] {
        sqlx::query(delete).bind(&viewer).execute(&pool).await.expect("clean");
    }
    test_works::remove(&pool, &ids).await;

    let has = |list: &[String], id: uuid::Uuid| list.contains(&id.to_string());
    assert!(ids.iter().all(|id| !has(&before, *id)), "too old to be there without friends");
    assert!(has(&art, chosen), "the work friends chose is missing");
    assert!(recs.iter().any(|w| *w.nft_id == chosen.to_string()), "and from the recommendations");
    for (why, id) in [("nobody chose it", unchosen), ("their own", own), ("already seen", seen), ("blocked", blocked), ("music", song)] {
        assert!(!has(&art, id), "should stay out: {why}");
    }
    assert!(has(&music, song) && !has(&music, chosen), "each content type gets its own");
}

#[test]
fn the_strongest_works_come_first_and_only_the_missing_ones() {
    use std::collections::{HashMap, HashSet};
    let id = |n: u128| uuid::Uuid::from_u128(n);
    let mut scores: HashMap<Box<str>, f32> = (1..=9).map(|n| (id(n).to_string().into(), n as f32 / 10.0)).collect();
    scores.insert("not-an-id".into(), 1.0);
    let ninth = id(9).to_string();
    let here = HashSet::from([ninth.as_str()]);
    assert_eq!(super::feeds::strongest_missing(&scores, &here, 3), [id(8), id(7), id(6)]);
    assert!(super::feeds::strongest_missing(&HashMap::new(), &here, 3).is_empty());
}
