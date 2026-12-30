use store_pg::{HandleKind::*, PgStore, PgStoreConfig};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn handles_are_lazy_stable_and_scoped_even_when_pages_race() {
    let url = std::env::var("LIGHTSPEED_TEST_POSTGRES_URL").expect("source scripts/dev/env.sh");
    let store = PgStore::connect(&url, PgStoreConfig::new(Uuid::new_v4()))
        .await
        .unwrap();
    let other = PgStore::new(store.pool().clone(), PgStoreConfig::new(Uuid::new_v4()));
    other.ensure_universe().await.unwrap();

    let one = vec!["@s1".to_string()];
    assert!(
        store
            .resolve_handles(Session, &one)
            .await
            .unwrap()
            .is_empty()
    );
    let pages = futures_util::future::join_all((0..12).map(|i| {
        let store = &store;
        async move {
            store
                .resource_handles(
                    Session,
                    &["child".into(), format!("other-{i}"), "child".into()],
                )
                .await
                .unwrap()
        }
    }))
    .await;
    for page in pages {
        assert_eq!(page["child"], "@s1");
        assert_eq!(page.len(), 2);
    }
    assert_eq!(
        store.resource_handle(Session, "later").await.unwrap(),
        "@s14"
    );
    assert_eq!(
        store.resource_handle(Workspace, "child").await.unwrap(),
        "@w1"
    );
    assert_eq!(
        store.resource_handle(Environment, "child").await.unwrap(),
        "@e1"
    );
    assert!(
        store
            .resolve_handles(Workspace, &one)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        other
            .resolve_handles(Session, &one)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        other.resource_handle(Session, "different").await.unwrap(),
        "@s1"
    );
    assert_eq!(
        other.resolve_handles(Session, &one).await.unwrap()["@s1"],
        "different"
    );
    assert_eq!(
        store.resolve_handles(Session, &one).await.unwrap()["@s1"],
        "child"
    );
    for universe in [&store, &other] {
        assert!(
            store_pg::delete_universe(universe.pool(), universe.config().universe_id)
                .await
                .unwrap()
        );
        assert!(
            universe
                .resolve_handles(Session, &one)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
