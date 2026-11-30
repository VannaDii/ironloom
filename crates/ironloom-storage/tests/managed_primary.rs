//! Selected disposable PostgreSQL readiness; never initializes or replaces persistent storage.
use ironloom_storage::managed::ManagedDatabase;

#[tokio::test]
#[ignore = "requires disposable PostgreSQL18 in IRONLOOM_MANAGED_PROBE_TEST_DATABASE_URL"]
async fn authenticated_selected_primary_rejects_read_only_connections() {
    let url = std::env::var("IRONLOOM_MANAGED_PROBE_TEST_DATABASE_URL").unwrap();
    assert!(
        !url.contains('?'),
        "fixture selects an exact dedicated database"
    );
    let database = ManagedDatabase::connect_primary(&url).await.unwrap();
    database.close().await;
    let readonly = format!("{url}?options=-c%20default_transaction_read_only%3Don");
    // Authentication and major-version validation genuinely succeed in this mode.
    let database = ManagedDatabase::connect(&readonly).await.unwrap();
    database.close().await;
    assert!(ManagedDatabase::connect_primary(&readonly).await.is_err());
    let database = ManagedDatabase::connect_primary(&url).await.unwrap();
    database.close().await;
}
