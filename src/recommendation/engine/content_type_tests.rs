//! One ranked list per request. Live (runs only with DATABASE_URL; REDIS_URL too to cover the Redis tier): art, then
//! music, then art again for the same viewer, through the cached entry points the API uses.

use sqlx::PgPool;

use super::RecommendationEngine;
use crate::recommendation::cache::RecCache;
use crate::recommendation::scoring::ScoredNft;
use crate::recommendation::test_works;

fn types(items: &[ScoredNft]) -> std::collections::BTreeSet<&str> {
    items.iter().map(|i| i.contract_type.as_ref()).collect()
}

#[tokio::test]
async fn each_content_type_gets_its_own_list() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else { return };
    let pool = PgPool::connect(&database_url).await.expect("connect");
    let cache = match std::env::var("REDIS_URL") {
        Ok(url) => RecCache::connect(&url).await,
        Err(_) => None,
    };
    let run = uuid::Uuid::new_v4().simple().to_string();
    let viewer = format!("0x{:0<40}", &run[..32]);
    // The scorer keeps one work per creator in a list, so every work here has its own.
    let creator = || format!("0x{:0>40}", uuid::Uuid::new_v4().simple());
    let genre = format!("Genre{}", &run[..8]);
    let slug = genre.to_lowercase();

    // Recent work of both types, and one OLD work of each that only the viewer's taste (or the genre) reaches.
    let mut ids = Vec::new();
    let mut old = std::collections::HashMap::new();
    for content_type in ["art", "music"] {
        for _ in 0..8 {
            ids.push(test_works::insert(&pool, content_type, &creator(), "Plain", 0).await);
        }
        let id = test_works::insert(&pool, content_type, &creator(), &genre, 90).await;
        old.insert(content_type, id.to_string());
        ids.push(id);
    }
    sqlx::query(
        "INSERT INTO user_preferences (user_address, tag_preferences) VALUES ($1, jsonb_build_object($2::text, 0.95))",
    )
    .bind(&viewer)
    .bind(&slug)
    .execute(&pool)
    .await
    .expect("taste");

    let engine = RecommendationEngine::new(crate::database::IndexerDb::from_pool(pool.clone())).with_cache(cache.clone());
    for content_type in ["art", "music", "art"] {
        let other = if content_type == "art" { "music" } else { "art" };

        let enhanced = engine.get_enhanced_feed_cached(&viewer, 50, 0, Some(content_type)).await.expect("enhanced");
        assert_eq!(types(&enhanced), [content_type].into(), "enhanced {content_type}");
        assert!(enhanced.iter().any(|i| *i.nft_id == *old[content_type]), "taste reaches older {content_type}");
        assert!(!enhanced.iter().any(|i| *i.nft_id == *old[other]), "and never older {other}");

        let genres = vec![slug.clone()];
        for genres in [Vec::new(), genres] {
            let recs = engine
                .get_recommendations_coalesced(&viewer, 6, Some(content_type), false, &genres)
                .await
                .expect("recommendations");
            assert_eq!(types(&recs), [content_type].into(), "recommendations {content_type} {genres:?}");
            assert_eq!(recs.len(), 6, "a list of one type is a full page, not the 60% a mixed feed allows one type: {content_type} {genres:?}");
        }
    }

    engine.invalidate_genre_feed(&viewer, &[slug]).await;
    if let Some(cache) = cache {
        cache.delete_recommendations(&viewer).await;
        cache.delete_user_prefs(&viewer).await;
    }
    sqlx::query("DELETE FROM recommendation_cache WHERE user_address = $1").bind(&viewer).execute(&pool).await.expect("clean");
    sqlx::query("DELETE FROM user_preferences WHERE user_address = $1").bind(&viewer).execute(&pool).await.expect("clean");
    test_works::remove(&pool, &ids).await;
}
