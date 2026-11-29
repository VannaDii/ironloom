//! Real pinned OpenFGA/PostgreSQL fixture; never points at the shared authorization database.
use ironloom_storage::grant_changes::{
    GrantChangeReader, GrantCursor, GrantDelivery, GrantStoreId, grant_reader_access,
    install_grant_hook, require_grant_hook,
};
use serde_json::{Value, json};
use sqlx::{ConnectOptions, PgPool, postgres::PgPoolOptions};
use std::{str::FromStr, time::Duration};
const WAIT: Duration = Duration::from_secs(5);
const READER_ROLE: &str = "ironloom_grant_fixture_reader";
async fn delivered(sub: &mut ironloom_storage::grant_changes::GrantSubscription) -> GrantCursor {
    loop {
        match tokio::time::timeout(WAIT, sub.next())
            .await
            .unwrap()
            .unwrap()
        {
            GrantDelivery::Changed(cursor) => return cursor,
            GrantDelivery::ResyncRequired(_) => {}
        }
    }
}
async fn api(client: &reqwest::Client, base: &str, path: &str, body: Value) -> Value {
    let response = client
        .post(format!("{base}{path}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{status}: {body}");
    if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&body).unwrap()
    }
}
async fn insert_change(pool: &PgPool, store: &str, suffix: &str) {
    sqlx::query("INSERT INTO changelog(store,object_type,object_id,relation,_user,operation,ulid,inserted_at) VALUES($1,'document',$2,'reader','user:fixture',0,$2,now())")
        .bind(store).bind(suffix).execute(pool).await.unwrap();
}
#[tokio::test]
#[ignore = "requires disposable migrated OpenFGA 1.23 database and isolated FGA endpoint"]
async fn actual_grant_commits_rollback_late_completion_and_reader_reconnect() {
    let url = std::env::var("IRONLOOM_GRANT_TEST_DATABASE_URL").unwrap();
    let base = std::env::var("IRONLOOM_GRANT_TEST_FGA_URL").unwrap();
    let admin_url = std::env::var("IRONLOOM_GRANT_TEST_ADMIN_URL").unwrap();
    let options = sqlx::postgres::PgConnectOptions::from_str(&url)
        .unwrap()
        .disable_statement_logging();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .unwrap();
    let admin = PgPoolOptions::new().connect(&admin_url).await.unwrap();
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        database.starts_with("ironloom_grants_"),
        "explicit disposable fixture only"
    );
    assert!(
        GrantChangeReader::connect(&url).await.is_err(),
        "missing hook cannot masquerade as API-only push"
    );
    install_grant_hook(&url).await.unwrap();
    assert!(
        install_grant_hook(&url).await.is_err(),
        "fresh-only, never replace hook"
    );
    require_grant_hook(&url).await.unwrap();
    sqlx::raw_sql("CREATE ROLE ironloom_grant_fixture_reader LOGIN PASSWORD 'fixture-reader-only'")
        .execute(&pool)
        .await
        .unwrap();
    grant_reader_access(&url, READER_ROLE).await.unwrap();
    let mut reader_url = url::Url::parse(&url).unwrap();
    reader_url.set_username(READER_ROLE).unwrap();
    reader_url
        .set_password(Some("fixture-reader-only"))
        .unwrap();
    let reader_pool = PgPoolOptions::new()
        .connect(reader_url.as_str())
        .await
        .unwrap();
    assert!(
        sqlx::query("SELECT * FROM tuple")
            .fetch_all(&reader_pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("INSERT INTO ironloom_grants.heads VALUES('forged',0)")
            .execute(&reader_pool)
            .await
            .is_err()
    );
    let reader = GrantChangeReader::connect(reader_url.as_str())
        .await
        .unwrap();
    let client = reqwest::Client::new();
    let store = api(
        &client,
        &base,
        "/stores",
        json!({"name":"grant-hook-fixture"}),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let model = api(&client,&base,&format!("/stores/{store}/authorization-models"),json!({"schema_version":"1.1","type_definitions":[{"type":"user"},{"type":"document","relations":{"reader":{"this":{}}},"metadata":{"relations":{"reader":{"directly_related_user_types":[{"type":"user"}]}}}}]})).await["authorization_model_id"].as_str().unwrap().to_owned();
    let zero = GrantCursor {
        store: GrantStoreId::new(store.clone()).unwrap(),
        sequence: 0,
    };
    let mut subscription = reader.subscribe(zero.clone()).await.unwrap();
    // LISTEN/local registration precedes this real API commit; replay and its wake may race safely.
    api(&client,&base,&format!("/stores/{store}/write"),json!({"authorization_model_id":model,"writes":{"tuple_keys":[{"user":"user:first","relation":"reader","object":"document:first"}]}})).await;
    assert_eq!(delivered(&mut subscription).await.sequence, 1);
    let mut rolled_back = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO changelog(store,object_type,object_id,relation,_user,operation,ulid,inserted_at) VALUES($1,'document','rollback','reader','user:r',0,'rollback',now())").bind(&store).execute(&mut *rolled_back).await.unwrap();
    rolled_back.rollback().await.unwrap();
    assert!(
        reader
            .replay(subscription.cursor())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(30), subscription.next())
            .await
            .is_err()
    );

    // Hold only the metadata head. An actual FGA write has already changed its tuple within its
    // still-uncommitted transaction, then blocks in our commit hook. Drop the OUTER observer of
    // the request, preserving the real HTTP future as the server's original in-flight operation.
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT sequence FROM ironloom_grants.heads WHERE store=$1 FOR UPDATE")
        .bind(&store)
        .fetch_one(&mut *hold)
        .await
        .unwrap();
    let original_client = client.clone();
    let original_base = base.clone();
    let original_store = store.clone();
    let original_model = model.clone();
    let original = tokio::spawn(async move {
        api(&original_client,&original_base,&format!("/stores/{original_store}/write"),json!({"authorization_model_id":original_model,"writes":{"tuple_keys":[{"user":"user:late","relation":"reader","object":"document:late"}]}})).await
    });
    assert!(!original.is_finished());
    // One bounded wait gives the real request a chance to reach the held DB head; the following
    // single catalog observation proves admission, rather than assuming cancellation behavior.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND cardinality(pg_blocking_pids(pid))>0 AND query LIKE 'INSERT INTO changelog%')").fetch_one(&pool).await.unwrap();
    assert!(
        blocked,
        "actual pinned FGA request is blocked inside the original transaction"
    );
    drop(original); // Losing JoinHandle does not cancel the owned HTTP request.
    assert!(
        tokio::time::timeout(Duration::from_millis(30), subscription.next())
            .await
            .is_err(),
        "no premature invalidation before original commit"
    );
    hold.commit().await.unwrap();
    assert_eq!(
        delivered(&mut subscription).await.sequence,
        2,
        "late original completion not API-response invalidation"
    );
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tuple WHERE store=$1 AND object_id='late')",
    )
    .bind(&store)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(exists);
    // A different-store write cannot advance this cursor or wake it as that store's change.
    let other = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
    insert_change(&pool, other, "other").await;
    assert!(
        reader
            .replay(subscription.cursor())
            .await
            .unwrap()
            .is_empty()
    );

    // Competing commits cannot overtake an allocated but uncommitted per-store sequence.
    let mut earlier = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO changelog(store,object_type,object_id,relation,_user,operation,ulid,inserted_at) VALUES($1,'document','earlier','reader','user:r',0,'earlier',now())").bind(&store).execute(&mut *earlier).await.unwrap();
    let later_pool = pool.clone();
    let later_store = store.clone();
    let mut later =
        tokio::spawn(async move { insert_change(&later_pool, &later_store, "later").await });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut later)
            .await
            .is_err()
    );
    earlier.commit().await.unwrap();
    later.await.unwrap();
    assert_eq!(delivered(&mut subscription).await.sequence, 3);
    assert_eq!(delivered(&mut subscription).await.sequence, 4);

    // Disconnect the sole listener while new connections to ONLY this disposable database are
    // disabled. Commit through an already-open writer in the blind interval; no later event.
    assert!(
        tokio::time::timeout(Duration::from_millis(30), subscription.next())
            .await
            .is_err()
    );
    let mut blind = pool.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ALTER DATABASE {database} ALLOW_CONNECTIONS false"
    )))
    .execute(&admin)
    .await
    .unwrap();
    let terminated: Vec<bool> = sqlx::query_scalar("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname=$1 AND application_name='ironloom-grant-events'").bind(&database).fetch_all(&admin).await.unwrap();
    assert_eq!(terminated, vec![true]);
    assert!(
        tokio::time::timeout(WAIT, subscription.next())
            .await
            .unwrap()
            .is_err()
    );
    sqlx::query("INSERT INTO changelog(store,object_type,object_id,relation,_user,operation,ulid,inserted_at) VALUES($1,'document','blind','reader','user:r',0,'blind',now())").bind(&store).execute(&mut *blind).await.unwrap();
    blind.commit().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ALTER DATABASE {database} ALLOW_CONNECTIONS true"
    )))
    .execute(&admin)
    .await
    .unwrap();
    let mut resumed = reader
        .subscribe(subscription.cursor().clone())
        .await
        .unwrap();
    assert_eq!(
        delivered(&mut resumed).await.sequence,
        5,
        "reconnect catches durable commit without another notification"
    );
    reader.close().await;
    assert!(resumed.next().await.is_err());
    reader_pool.close().await;
    sqlx::raw_sql(
        "DROP OWNED BY ironloom_grant_fixture_reader; DROP ROLE ironloom_grant_fixture_reader",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    admin.close().await;
}
