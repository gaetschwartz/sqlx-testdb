use std::borrow::Cow;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;

use camino::{Utf8Path, Utf8PathBuf};
use futures_util::FutureExt;
use sha2::{Digest as _, Sha256};
use snafu::{Report, ResultExt};
use sqlx::migrate::Migrator;
use sqlx::pool::PoolOptions;
use sqlx::{Connection, Pool};
use tokio::runtime::Runtime;

use crate::args::{TestArgs, TestOutcome};
use crate::backend::{Backend, ConnectOptionsOf, DropMode, LockKey, LockPurpose, Registration};
use crate::config::{Config, PoolSettings, Schema};
use crate::error::{
    ApplyFixtureSnafu, BookkeepingSnafu, ConnectOptionsSnafu, ConnectSnafu, Error, LockSnafu,
    ReadFixtureSnafu, RuntimeSnafu,
};
use crate::name::{self, Names};
use crate::schema::LoadedSchema;
use crate::{probe, reuse, sweep, template};

const MANIFEST_DIR_VAR: &str = "CARGO_MANIFEST_DIR";

pub struct Ctx<'a> {
    pub config: &'a Config,
    pub names: Names<'a>,
    pub template: String,
    pub template_key: LockKey,
    pub sweep_key: LockKey,
}

#[derive(Debug, Clone, Copy)]
pub enum SchemaOverride {
    None,
    Migrator(&'static Migrator),
    Migrations(&'static str),
}

#[derive(Debug, Clone, Copy)]
pub struct TestSpec {
    pub manifest_dir: &'static str,
    pub source_dir: &'static str,
    pub config: Option<fn() -> Config>,
    pub schema: Option<SchemaOverride>,
    pub fixtures: &'static [&'static str],
}

pub fn run<DB, A, F, Fut>(spec: &TestSpec, test_path: &str, test: F)
where
    DB: Backend,
    A: TestArgs<DB>,
    F: FnOnce(A) -> Fut,
    Fut: Future,
    Fut::Output: TestOutcome,
{
    let (config, fixtures) = resolve(spec, test_path);
    if let Cow::Borrowed(config) = config
        && fixtures.is_empty()
        && reuse::enabled()
    {
        return reuse::drive::<DB, A>(config, test_path, erase(test));
    }
    drive::<DB, A>(&config, test_path, &fixtures, erase(test));
}

fn resolve(spec: &TestSpec, test_path: &str) -> (Cow<'static, Config>, Vec<Utf8PathBuf>) {
    let manifest_dir =
        std::env::var(MANIFEST_DIR_VAR).map_or(Cow::Borrowed(spec.manifest_dir), Cow::Owned);
    let manifest_dir = Utf8Path::new(manifest_dir.as_ref());
    let mut config = spec.config.map_or_else(
        || match Config::discover(manifest_dir) {
            Ok(config) => Cow::Borrowed(config),
            Err(e) => panic!("{test_path}: {}", Report::from_error(e)),
        },
        |make| Cow::Owned(make()),
    );
    if let Some(schema) = spec.schema {
        config.to_mut().schema = match schema {
            SchemaOverride::None => Schema::None,
            SchemaOverride::Migrator(migrator) => Schema::Migrator(migrator),
            SchemaOverride::Migrations(dir) => Schema::Migrations(manifest_dir.join(dir)),
        };
    }
    let source_dir = manifest_dir.join(spec.source_dir);
    let fixtures = spec.fixtures.iter().map(|f| source_dir.join(f)).collect();
    (config, fixtures)
}

/// The test behind one type, so that what drives it is compiled once and not for every test.
pub type Test<'a, A> = Box<dyn FnOnce(A) -> Body<'a> + 'a>;
pub type Body<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + 'a>>;

fn erase<'a, A, F, Fut>(test: F) -> Test<'a, A>
where
    A: 'a,
    F: FnOnce(A) -> Fut + 'a,
    Fut: Future + 'a,
    Fut::Output: TestOutcome,
{
    Box::new(move |args| {
        Box::pin(
            async move { test(args).await.into_result().map_err(|failure| format!("{failure:?}")) },
        )
    })
}

pub fn run_with<DB, A, F, Fut>(config: &Config, test_path: &str, fixtures: &[Utf8PathBuf], test: F)
where
    DB: Backend,
    A: TestArgs<DB>,
    F: FnOnce(A) -> Fut,
    Fut: Future,
    Fut::Output: TestOutcome,
{
    drive::<DB, A>(config, test_path, fixtures, erase(test));
}

fn drive<DB: Backend, A: TestArgs<DB>>(
    config: &Config,
    test_path: &str,
    fixtures: &[Utf8PathBuf],
    test: Test<'_, A>,
) {
    let (runtime, db) = start::<DB>(config, test_path, fixtures);
    let args = match runtime.block_on(A::make(&db)) {
        Ok(args) => args,
        Err(e) => {
            runtime.block_on(db.finish(Verdict::Discard));
            panic!("{test_path}: {}", Report::from_error(e));
        }
    };
    conclude(&runtime, db, test_path, test(args));
}

fn start<DB: Backend>(
    config: &Config,
    test_path: &str,
    fixtures: &[Utf8PathBuf],
) -> (Runtime, TestDb<DB>) {
    let runtime = test_runtime(test_path);
    let db = runtime
        .block_on(TestDb::<DB>::create(config, test_path, fixtures))
        .unwrap_or_else(|e| panic!("{test_path}: {}", Report::from_error(e)));
    (runtime, db)
}

pub fn test_runtime(test_path: &str) -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context(RuntimeSnafu)
        .unwrap_or_else(|e| panic!("{test_path}: {}", Report::from_error(e)))
}

fn conclude<DB: Backend>(runtime: &Runtime, db: TestDb<DB>, test_path: &str, body: Body<'_>) {
    let outcome = runtime.block_on(AssertUnwindSafe(body).catch_unwind());
    runtime.block_on(async move {
        match outcome {
            Ok(Ok(())) => {
                if let Err(e) = db.drop_database().await {
                    panic!("{test_path}: {}", Report::from_error(e));
                }
            }
            Ok(Err(failure)) => {
                db.finish(Verdict::Failed).await;
                panic!("{test_path}: the test returned {failure}");
            }
            Err(panic) => {
                db.finish(Verdict::Failed).await;
                std::panic::resume_unwind(panic);
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    Once,
    Shared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Discard,
    Failed,
}

pub struct TestDb<DB: Backend> {
    name: String,
    test_path: String,
    bookkeeping_schema: String,
    keep_failed: bool,
    pool_settings: PoolSettings,
    master: DB::Connection,
    options: ConnectOptionsOf<DB>,
    pool: Pool<DB>,
}

impl<DB: Backend> TestDb<DB> {
    pub const fn pool(&self) -> &Pool<DB> {
        &self.pool
    }

    pub fn pool_options(&self) -> PoolOptions<DB> {
        pool_options(self.pool_settings)
    }

    pub const fn connect_options(&self) -> &ConnectOptionsOf<DB> {
        &self.options
    }

    pub async fn connect(&self) -> Result<DB::Connection, Error> {
        DB::Connection::connect_with(&self.options).await.context(ConnectSnafu)
    }

    async fn create(
        config: &Config,
        test_path: &str,
        fixtures: &[Utf8PathBuf],
    ) -> Result<Self, Error> {
        Self::make(config, test_path, fixtures, Use::Once).await
    }

    /// A database another process may have used before, emptied, or a new one.
    pub async fn shared(config: &Config, test_path: &str) -> Result<Self, Error> {
        Self::make(config, test_path, &[], Use::Shared).await
    }

    async fn make(
        config: &Config,
        test_path: &str,
        fixtures: &[Utf8PathBuf],
        purpose: Use,
    ) -> Result<Self, Error> {
        let names =
            Names { prefix: &config.prefix, bookkeeping_schema: &config.bookkeeping_schema }
                .validate(DB::MAX_IDENTIFIER_BYTES)?;
        let url = config.database_url()?;
        let server = DB::parse_options(&url).context(ConnectOptionsSnafu)?;
        let mut conn = probe::connect::<DB>(
            &url,
            &server,
            config.pool.connect_timeout,
            config.pool.acquire_timeout,
        )
        .await?;
        let schema = LoadedSchema::load(&config.schema).await?;
        let mut fixture_sql = Vec::with_capacity(fixtures.len());
        for path in fixtures {
            fixture_sql.push(std::fs::read_to_string(path).context(ReadFixtureSnafu { path })?);
        }
        let ctx = Ctx {
            config,
            names,
            template: names.template(&schema.digest()),
            template_key: LockKey::new(
                LockPurpose::Template,
                &[names.bookkeeping_schema, names.prefix],
            ),
            sweep_key: LockKey::new(LockPurpose::Sweep, &[names.bookkeeping_schema]),
        };
        let bootstrap_key = LockKey::new(LockPurpose::Bootstrap, &[names.bookkeeping_schema]);
        DB::bootstrap(&mut conn, names.bookkeeping_schema, bootstrap_key)
            .await
            .context(BookkeepingSnafu)?;
        let run = name::current_run_key(config.project_root.as_str());
        let name = match purpose {
            Use::Once => names.database(test_path, &run),
            Use::Shared => {
                let name = lease::<DB>(&mut conn, names, &schema.digest()).await?;
                DB::forget_database(&mut conn, names.bookkeeping_schema, &name)
                    .await
                    .context(BookkeepingSnafu)?;
                name
            }
        };
        let registration = Registration {
            run: &run,
            project_root: config.project_root.as_str(),
            name: &name,
            test_path,
        };
        let first_of_run = DB::register_test(
            &mut conn,
            names.bookkeeping_schema,
            &registration,
            config.sweep.run_refresh_after(),
        )
        .await
        .context(BookkeepingSnafu)?;
        if first_of_run {
            sweep::sweep::<DB>(&mut conn, &ctx).await?;
            template::touch_existing::<DB>(&mut conn, &ctx).await?;
        }
        let options = DB::options_for_database(&server, &name);
        let emptied = purpose == Use::Shared && emptied::<DB>(&mut conn, &options, &name).await?;
        let made = if emptied {
            Ok(())
        } else {
            template::clone_into::<DB>(&mut conn, &ctx, &schema, &server, &name).await
        };
        if let Err(e) = made {
            DB::forget_database(&mut conn, names.bookkeeping_schema, &name)
                .await
                .context(BookkeepingSnafu)?;
            return Err(e);
        }
        if purpose == Use::Shared && !emptied {
            let mut conn = DB::Connection::connect_with(&options).await.context(ConnectSnafu)?;
            DB::install_reset(&mut conn).await.context(BookkeepingSnafu)?;
            conn.close().await.context(ConnectSnafu)?;
        }
        let pool = pool_options(config.pool).connect_lazy_with(options.clone());
        let db = Self {
            name,
            test_path: test_path.to_owned(),
            bookkeeping_schema: config.bookkeeping_schema.clone(),
            keep_failed: config.keep_failed,
            pool_settings: config.pool,
            master: conn,
            options,
            pool,
        };
        if let Err(e) = db.apply_fixtures(fixtures, &fixture_sql).await {
            db.finish(Verdict::Discard).await;
            return Err(e);
        }
        Ok(db)
    }

    pub fn use_pool(&mut self, pool: Pool<DB>) {
        self.pool = pool;
    }

    async fn apply_fixtures(&self, paths: &[Utf8PathBuf], sql: &[String]) -> Result<(), Error> {
        if sql.is_empty() {
            return Ok(());
        }
        let mut conn = self.connect().await?;
        for (path, sql) in paths.iter().zip(sql) {
            let applied = DB::apply_sql(&mut conn, sql).await;
            applied.context(ApplyFixtureSnafu { path, name: &self.name })?;
        }
        conn.close().await.context(ConnectSnafu)
    }

    pub async fn drop_database(mut self) -> Result<(), Error> {
        self.pool.close().await;
        let dropped = template::drop::<DB>(&mut self.master, &self.name, DropMode::Force).await;
        let forgotten = match dropped {
            Ok(_) => DB::forget_database(&mut self.master, &self.bookkeeping_schema, &self.name)
                .await
                .context(BookkeepingSnafu),
            Err(e) => Err(e),
        };
        let _ = self.master.close().await;
        forgotten
    }

    pub async fn finish(mut self, verdict: Verdict) {
        let (test_path, name) = (self.test_path.clone(), self.name.clone());
        if verdict == Verdict::Discard || !self.keep_failed {
            if let Err(e) = self.drop_database().await {
                eprintln!("{test_path}: could not drop {name}: {}", Report::from_error(e));
            }
            return;
        }
        self.pool.close().await;
        let marked = DB::mark_failed(&mut self.master, &self.bookkeeping_schema, &name).await;
        let _ = self.master.close().await;
        match marked {
            Ok(()) => eprintln!("{test_path}: kept its test database {name}"),
            Err(e) => eprintln!(
                "{test_path}: kept its test database {name} but could not mark it failed: {e}"
            ),
        }
    }
}

/// The first shared database that no other process holds; the lock ends with `conn`.
async fn lease<DB: Backend>(
    conn: &mut DB::Connection,
    names: Names<'_>,
    schema_digest: &[u8],
) -> Result<String, Error> {
    let digest = Sha256::new().chain_update(schema_digest).chain_update(DB::RESET_SQL).finalize();
    let mut nth = 0;
    loop {
        let name = names.shared(&digest, nth);
        let key = LockKey::new(LockPurpose::Shared, &[&name]);
        if DB::try_lock(conn, key).await.context(LockSnafu { key })? {
            return Ok(name);
        }
        nth += 1;
    }
}

/// Whether the database exists and is empty now; one that cannot be emptied is dropped.
async fn emptied<DB: Backend>(
    conn: &mut DB::Connection,
    options: &ConnectOptionsOf<DB>,
    name: &str,
) -> Result<bool, Error> {
    if !DB::database_exists(conn, name).await.context(BookkeepingSnafu)? {
        return Ok(false);
    }
    let reset = async {
        let mut target = DB::Connection::connect_with(options).await?;
        let session = DB::clean_session(&mut target).await?;
        DB::reset_database(&mut target, &[session]).await?;
        target.close().await
    };
    if reset.await.is_ok() {
        return Ok(true);
    }
    template::drop::<DB>(conn, name, DropMode::Force).await?;
    Ok(false)
}

pub fn url_of<DB: sqlx::Database>(pool: &Pool<DB>) -> String {
    sqlx::ConnectOptions::to_url_lossy(&*pool.connect_options()).into()
}

pub fn pool_options<DB: Backend>(settings: PoolSettings) -> PoolOptions<DB> {
    PoolOptions::new()
        .max_connections(settings.max_connections)
        .idle_timeout(settings.idle_timeout)
        .acquire_timeout(settings.acquire_timeout)
}
