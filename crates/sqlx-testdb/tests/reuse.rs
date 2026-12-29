//! What one test leaves behind does not reach the next one of the same process.

use std::fmt::Write as _;
use std::process::Command;
use std::sync::Arc;

use sqlx::{PgConnection, PgPool};

const OUT_VAR: &str = "SQLX_TESTDB_REUSE_OUT";

fn note(name: &str) {
    let Ok(path) = std::env::var(OUT_VAR) else { return };
    let mut seen = std::fs::read_to_string(&path).unwrap_or_default();
    writeln!(seen, "{name}").unwrap();
    std::fs::write(path, seen).unwrap();
}

async fn database(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT current_database()").fetch_one(pool).await.unwrap()
}

/// Notes the database and checks that it is as the schema makes it.
async fn untouched(pool: &PgPool) {
    note(&database(pool).await);
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM widgets").fetch_one(pool).await.unwrap();
    assert_eq!(rows, 0);
    let id: i64 = sqlx::query_scalar("INSERT INTO widgets (name) VALUES ('w') RETURNING id")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(id, 1);
    let locks: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND database = (SELECT oid FROM pg_database WHERE datname = current_database())")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(locks, 0);
    let setting: String = sqlx::query_scalar("SHOW work_mem").fetch_one(pool).await.unwrap();
    assert_ne!(setting, "77MB");
    let extra: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = 'widgets'::regclass AND attname = 'extra')").fetch_one(pool).await.unwrap();
    assert!(!extra);
}

#[ignore = "run by the test below"]
#[sqlx_testdb::test]
async fn child_a_leaves_a_transaction_open(pool: PgPool) {
    untouched(&pool).await;
    sqlx::query("SELECT pg_advisory_lock(7)").execute(&pool).await.unwrap();
    sqlx::query("SET work_mem = '77MB'").execute(&pool).await.unwrap();
    let mut transaction = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO widgets (name) VALUES ('open')")
        .execute(&mut *transaction)
        .await
        .unwrap();
    tokio::spawn(async move {
        std::future::pending::<()>().await;
        drop(transaction);
    });
}

#[ignore = "run by the test below"]
#[sqlx_testdb::test]
async fn child_b_hooks_and_closes_the_pool(pool: PgPool) {
    untouched(&pool).await;
    let hooked = sqlx_testdb::before_acquire(
        &pool,
        Arc::new(|conn: &mut PgConnection| {
            Box::pin(async move {
                sqlx::query("SET work_mem = '77MB'").execute(conn).await?;
                Ok(())
            })
        }),
    );
    assert!(hooked);
    let setting: String = sqlx::query_scalar("SHOW work_mem").fetch_one(&pool).await.unwrap();
    assert_eq!(setting, "77MB");
    pool.close().await;
}

#[ignore = "run by the test below"]
#[sqlx_testdb::test]
async fn child_c_changes_the_schema(pool: PgPool) {
    untouched(&pool).await;
    sqlx::query("ALTER TABLE widgets ADD COLUMN extra int").execute(&pool).await.unwrap();
}

#[ignore = "run by the test below"]
#[sqlx_testdb::test]
async fn child_d_fails(pool: PgPool) {
    untouched(&pool).await;
    panic!("on purpose");
}

#[ignore = "run by the test below"]
#[sqlx_testdb::test]
async fn child_e_follows_a_failure(pool: PgPool) {
    untouched(&pool).await;
}

#[test]
fn tests_of_one_process_share_a_database_and_leave_nothing_in_it() {
    let out = std::env::temp_dir().join(format!("sqlx-testdb-reuse-{}", std::process::id()));
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["child_", "--ignored", "--test-threads=1"])
        .env(OUT_VAR, &out)
        .env("SQLX_TESTDB_REUSE", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("4 passed; 1 failed") && text.contains("on purpose"), "{text}");
    let seen = std::fs::read_to_string(&out).unwrap();
    std::fs::remove_file(&out).unwrap();
    let names: Vec<&str> = seen.lines().collect();
    let [a, b, c, d, e] = names[..] else { panic!("{names:?}") };
    assert_eq!([a; 4], [b, c, d, e]);
}
