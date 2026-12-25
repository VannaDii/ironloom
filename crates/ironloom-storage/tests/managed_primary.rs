//! Selected disposable PostgreSQL readiness; never initializes or replaces persistent storage.
use ironloom_storage::managed::ManagedDatabase;
use ironloom_test_support::TestDatabase;

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn authenticated_selected_primary_rejects_read_only_connections() {
    let fixture = TestDatabase::create().await;
    let url = fixture.url();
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
