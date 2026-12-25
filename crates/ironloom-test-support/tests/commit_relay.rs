//! The relay against the real store: what passes, what is held, and what fails a test.
use ironloom_test_support::{CommitRelay, TestDatabase};
use sqlx::{Connection, PgConnection};

const RECORDS: &str = "CREATE SCHEMA ironloom; CREATE TABLE ironloom.records(kind text, record_id text, project_id text, assignment_id text)";
const ADD: &str =
    "INSERT INTO ironloom.records(kind,record_id,project_id,assignment_id) VALUES($1,$2,$3,$4)";

async fn add(connection: &mut PgConnection, kind: &str, assignment: &str) {
    let mut change = connection.begin().await.unwrap();
    sqlx::query(ADD)
        .bind(kind)
        .bind("one")
        .bind(None::<&str>)
        .bind(assignment)
        .execute(&mut *change)
        .await
        .unwrap();
    change.commit().await.unwrap();
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
async fn only_the_chosen_commit_waits_and_others_already_see_it() {
    let database = TestDatabase::create().await;
    let relay = CommitRelay::start(&database).await;
    let mut direct = PgConnection::connect_with(&database.options())
        .await
        .unwrap();
    sqlx::raw_sql(RECORDS).execute(&mut direct).await.unwrap();
    let mut relayed = PgConnection::connect(relay.url()).await.unwrap();

    let held = relay.hold_record("round", "chosen");
    add(&mut relayed, "round", "other").await;
    add(&mut relayed, "other", "chosen").await;
    let mut waiting = tokio::spawn(async move {
        add(&mut relayed, "round", "chosen").await;
        relayed
    });
    tokio::select! {
        () = held.reached() => {}
        _ = &mut waiting => panic!("the chosen commit was answered at once"),
    }
    let seen: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ironloom.records WHERE kind='round' AND assignment_id='chosen'",
    )
    .fetch_one(&mut direct)
    .await
    .unwrap();
    assert_eq!(seen, 1, "the database has committed");
    assert!(!waiting.is_finished(), "the answer is still held");
    held.release();
    let mut relayed = waiting.await.unwrap();
    held.finish(());
    add(&mut relayed, "round", "chosen").await;

    relayed.close().await.unwrap();
    direct.close().await.unwrap();
    database.remove().await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "macos",
    ignore = "needs PostgreSQL, which the Mac test run does not start yet"
)]
#[should_panic(expected = "the relay never saw the commit of a new round record")]
async fn a_commit_that_never_came_fails_the_test() {
    let database = TestDatabase::create().await;
    let relay = CommitRelay::start(&database).await;
    relay.hold_record("round", "chosen").finish(());
}
