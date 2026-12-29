//! One database for the tests a process runs one after another, emptied between them.
//!
//! Every test keeps a runtime of its own, so the tasks it leaves behind end with it. The connections
//! belong to a runtime that lives as long as the process, which is what lets the next test use them.

use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use parking_lot::Mutex;
use snafu::{Report, ResultExt};
use sqlx::Pool;
use tokio::runtime::Runtime;

use crate::args::TestArgs;
use crate::backend::Backend;
use crate::config::Config;
use crate::error::{BookkeepingSnafu, ConnectSnafu, Error};
use crate::harness::{self, Test, TestDb, Verdict};

const REUSE_VAR: &str = "SQLX_TESTDB_REUSE";
/// How long a finished test's tasks may take to give their connections back.
const SETTLE: Duration = Duration::from_millis(10);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

static ENABLED: LazyLock<bool> = LazyLock::new(|| std::env::var_os(REUSE_VAR).is_some());
static CONNECTIONS: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("the runtime of the shared connections starts")
});
static IDLE: Mutex<Vec<(usize, Box<dyn Any + Send>)>> = Mutex::new(Vec::new());

pub fn enabled() -> bool {
    *ENABLED
}

pub fn drive<DB: Backend, A: TestArgs<DB>>(
    config: &'static Config,
    test_path: &str,
    test: Test<'_, A>,
) {
    let fail = |e| -> ! { panic!("{test_path}: {}", Report::from_error(e)) };
    let key = std::ptr::from_ref(config).addr();
    let db = take::<DB>(key).unwrap_or_else(|| {
        CONNECTIONS.block_on(create(config, test_path)).unwrap_or_else(|e| fail(e))
    });
    let runtime = harness::test_runtime(test_path);
    let args = match runtime.block_on(A::make(&db)) {
        Ok(args) => args,
        Err(e) => {
            CONNECTIONS.block_on(db.finish(Verdict::Discard));
            fail(e)
        }
    };
    let outcome = runtime.block_on(AssertUnwindSafe(test(args)).catch_unwind());
    runtime.block_on(settle(db.pool()));
    drop(runtime);
    match outcome {
        Ok(Ok(())) => CONNECTIONS.block_on(give_back(key, config, db)),
        Ok(Err(failure)) => {
            CONNECTIONS.block_on(db.finish(Verdict::Failed));
            panic!("{test_path}: the test returned {failure}");
        }
        Err(panic) => {
            CONNECTIONS.block_on(db.finish(Verdict::Failed));
            std::panic::resume_unwind(panic);
        }
    }
}

fn take<DB: Backend>(key: usize) -> Option<TestDb<DB>> {
    let mut idle = IDLE.lock();
    let at = idle.iter().position(|(k, db)| *k == key && db.is::<TestDb<DB>>())?;
    let (_, db) = idle.swap_remove(at);
    drop(idle);
    db.downcast().ok().map(|db| *db)
}

async fn create<DB: Backend>(config: &Config, test_path: &str) -> Result<TestDb<DB>, Error> {
    let mut db = TestDb::<DB>::create(config, test_path, &[]).await?;
    let mut conn = db.connect().await?;
    DB::install_reset(&mut conn).await.context(BookkeepingSnafu)?;
    sqlx::Connection::close(conn).await.context(ConnectSnafu)?;
    db.use_pool(open_pool(config, &db));
    refresh(&db, config).await?;
    Ok(db)
}

fn open_pool<DB: Backend>(config: &Config, db: &TestDb<DB>) -> Pool<DB> {
    harness::pool_options::<DB>(config.pool)
        .idle_timeout(None)
        .max_lifetime(None)
        .test_before_acquire(false)
        .connect_lazy_with(DB::options_for_reuse(db.connect_options()))
}

async fn settle<DB: Backend>(pool: &Pool<DB>) {
    let started = Instant::now();
    while pool.num_idle() < pool.size() as usize && started.elapsed() < SETTLE {
        tokio::task::yield_now().await;
    }
}

async fn give_back<DB: Backend>(key: usize, config: &Config, mut db: TestDb<DB>) {
    if db.pool().is_closed() {
        db.use_pool(open_pool(config, &db));
    }
    match tokio::time::timeout(REFRESH_TIMEOUT, refresh(&db, config)).await {
        Ok(Ok(())) => IDLE.lock().push((key, Box::new(db))),
        Ok(Err(_)) | Err(_) => db.finish(Verdict::Discard).await,
    }
}

/// Leaves every connection of the pool open and clean, so that no test opens one: a connection
/// ends with the runtime that opened it.
async fn refresh<DB: Backend>(db: &TestDb<DB>, config: &Config) -> Result<(), Error> {
    let count = config.pool.max_connections as usize;
    let mut held = Vec::with_capacity(count);
    let mut sessions = Vec::with_capacity(count);
    while held.len() < count {
        let mut conn = db.pool().acquire().await.context(ConnectSnafu)?;
        match DB::clean_session(&mut conn).await {
            Ok(session) => {
                sessions.push(session);
                held.push(conn);
            }
            Err(_) => drop(conn.close().await),
        }
    }
    DB::reset_database(&mut held[0], &sessions).await.context(BookkeepingSnafu)?;
    for mut conn in held {
        conn.return_to_pool().await;
    }
    Ok(())
}
