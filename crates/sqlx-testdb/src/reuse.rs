//! One database for the tests a process runs one after another, emptied between them.
//!
//! Every test keeps a runtime of its own, so the tasks it leaves behind end with it. The connections
//! belong to a runtime that lives as long as the process, which is what lets the next test use them.

use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use snafu::{Report, ResultExt};
use sqlx::{ConnectOptions, Database, Pool};
use tokio::runtime::Runtime;

use crate::args::TestArgs;
use crate::backend::{Backend, ConnectOptionsOf};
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
/// What a test runs on a connection before it is lent, by the address of the database.
static HOOKS: Mutex<Vec<(String, Box<dyn Any + Send>)>> = Mutex::new(Vec::new());
static IDLE: Mutex<Vec<(usize, Box<dyn Any + Send>)>> = Mutex::new(Vec::new());

pub type AcquireHook<DB> = Arc<
    dyn for<'c> Fn(&'c mut <DB as Database>::Connection) -> BoxFuture<'c, Result<(), sqlx::Error>>
        + Send
        + Sync,
>;

/// Runs `hook` on every connection the test's pool lends from now to the end of the test, and
/// answers `false`, doing nothing, for a pool that serves one test only.
pub fn before_acquire<DB: Backend>(pool: &Pool<DB>, hook: AcquireHook<DB>) -> bool {
    let database = address::<DB>(&pool.connect_options());
    let mut hooks = HOOKS.lock();
    let Some((_, slot)) = hooks.iter_mut().find(|(name, _)| *name == database) else {
        return false;
    };
    *slot = Box::new(Some(hook));
    true
}

fn address<DB: Backend>(options: &ConnectOptionsOf<DB>) -> String {
    options.to_url_lossy().into()
}

fn hook_of<DB: Backend>(database: &str) -> Option<AcquireHook<DB>> {
    let hooks = HOOKS.lock();
    let (_, slot) = hooks.iter().find(|(name, _)| name == database)?;
    slot.downcast_ref::<Option<AcquireHook<DB>>>()?.clone()
}

struct Shared<DB: Backend> {
    db: TestDb<DB>,
    /// How many connections the pool has opened.
    opened: Arc<AtomicUsize>,
    /// How many it had opened when the last test began.
    known: usize,
}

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
    let shared = take::<DB>(key).unwrap_or_else(|| {
        CONNECTIONS.block_on(Shared::create(config, test_path)).unwrap_or_else(|e| fail(e))
    });
    let runtime = harness::test_runtime(test_path);
    let args = match runtime.block_on(A::make(&shared.db)) {
        Ok(args) => args,
        Err(e) => {
            CONNECTIONS.block_on(shared.finish(config, Verdict::Discard));
            fail(e)
        }
    };
    let outcome = runtime.block_on(AssertUnwindSafe(test(args)).catch_unwind());
    runtime.block_on(settle(shared.db.pool()));
    drop(runtime);
    match outcome {
        Ok(Ok(())) => CONNECTIONS.block_on(shared.give_back(key, config)),
        Ok(Err(failure)) => {
            CONNECTIONS.block_on(shared.finish(config, Verdict::Failed));
            panic!("{test_path}: the test returned {failure}");
        }
        Err(panic) => {
            CONNECTIONS.block_on(shared.finish(config, Verdict::Failed));
            std::panic::resume_unwind(panic);
        }
    }
}

fn take<DB: Backend>(key: usize) -> Option<Shared<DB>> {
    let mut idle = IDLE.lock();
    let at = idle.iter().position(|(k, shared)| *k == key && shared.is::<Shared<DB>>())?;
    let (_, shared) = idle.swap_remove(at);
    drop(idle);
    shared.downcast().ok().map(|shared| *shared)
}

impl<DB: Backend> Shared<DB> {
    async fn create(config: &Config, test_path: &str) -> Result<Self, Error> {
        let db = TestDb::<DB>::create(config, test_path, &[]).await?;
        let mut conn = db.connect().await?;
        DB::install_reset(&mut conn).await.context(BookkeepingSnafu)?;
        sqlx::Connection::close(conn).await.context(ConnectSnafu)?;
        let mut shared = Self { db, opened: Arc::default(), known: 0 };
        shared.replace_pool(config);
        shared.refresh(config).await?;
        Ok(shared)
    }

    /// Drops the connections as they are: closing one that a dead runtime serves would wait forever.
    fn replace_pool(&mut self, config: &Config) {
        let opened = Arc::<AtomicUsize>::default();
        self.opened = Arc::clone(&opened);
        self.known = 0;
        let options = DB::options_for_reuse(self.db.connect_options());
        let database = address::<DB>(&options);
        let connecting = database.clone();
        let pool = harness::pool_options::<DB>(config.pool)
            .idle_timeout(None)
            .max_lifetime(None)
            .test_before_acquire(false)
            .after_connect(move |conn, _| {
                opened.fetch_add(1, Ordering::Relaxed);
                match hook_of::<DB>(&connecting) {
                    Some(hook) => Box::pin(async move { hook(conn).await }),
                    None => Box::pin(std::future::ready(Ok(()))),
                }
            })
            .before_acquire(move |conn, _| match hook_of::<DB>(&database) {
                Some(hook) => Box::pin(async move { hook(conn).await.map(|()| true) }),
                None => Box::pin(std::future::ready(Ok(true))),
            })
            .connect_lazy_with(options);
        self.db.use_pool(pool);
        self.unhook();
    }

    /// Leaves the pool ready for the hook of another test.
    fn unhook(&self) {
        let database = address::<DB>(&self.db.pool().connect_options());
        let mut hooks = HOOKS.lock();
        hooks.retain(|(name, _)| *name != database);
        hooks.push((database, Box::new(None::<AcquireHook<DB>>)));
    }

    async fn give_back(mut self, key: usize, config: &Config) {
        self.unhook();
        // a connection opened during the test ended with the runtime of the test
        if self.db.pool().is_closed() || self.opened.load(Ordering::Relaxed) != self.known {
            self.replace_pool(config);
        }
        match tokio::time::timeout(REFRESH_TIMEOUT, self.refresh(config)).await {
            Ok(Ok(())) => IDLE.lock().push((key, Box::new(self))),
            Ok(Err(_)) | Err(_) => self.finish(config, Verdict::Discard).await,
        }
    }

    async fn finish(mut self, config: &Config, verdict: Verdict) {
        self.replace_pool(config);
        self.db.finish(verdict).await;
    }

    /// Leaves every connection of the pool open and clean, so that few tests have to open one.
    async fn refresh(&mut self, config: &Config) -> Result<(), Error> {
        let count = config.pool.max_connections as usize;
        let mut held = Vec::with_capacity(count);
        let mut sessions = Vec::with_capacity(count);
        while held.len() < count {
            let mut conn = self.db.pool().acquire().await.context(ConnectSnafu)?;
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
        self.known = self.opened.load(Ordering::Relaxed);
        Ok(())
    }
}

async fn settle<DB: Backend>(pool: &Pool<DB>) {
    let started = Instant::now();
    while pool.num_idle() < pool.size() as usize && started.elapsed() < SETTLE {
        tokio::task::yield_now().await;
    }
}
