//! Boot-path migration tests: cja-owned migrations, the boot advisory lock and
//! the pool's `America/New_York` `after_connect` hook.

use std::{collections::HashSet, future::Future, time::Duration};

use sqlx::{Connection, PgConnection, PgPool, Row, migrate::Migrator, postgres::PgConnectOptions};

const BOOT_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long both concurrent boots get to show up polling cja's lock.
const CONTENTION_TIMEOUT: Duration = Duration::from_secs(10);
/// Outer deadline per test. Covers every database wait not bounded more
/// tightly, with room for the three sequential boots in the longest test.
const TEST_TIMEOUT: Duration = Duration::from_secs(240);

/// The cja migration that Bookworm's pre-adoption ledger lacks.
const NEW_CJA_VERSION: i64 = 20_261_219_120_000;
/// The first app migration.
const FIRST_APP_VERSION: i64 = 20_260_312_000_001;
/// The lock ID used by the removed hand-rolled boot lock.
const LEGACY_LOCK_ID: i64 = 0xB0_0B_00_0B_00_0B_00_i64;

/// The 16 forward versions applied in production before cja adoption.
const BASELINE_VERSIONS: [i64; 16] = [
    20_231_210_151_519,
    20_240_228_040_146,
    20_250_413_182_934,
    20_251_109_000_000,
    20_260_206_200_552,
    20_260_312_000_001,
    20_260_312_000_002,
    20_260_313_000_001,
    20_260_313_000_002,
    20_260_314_000_001,
    20_260_314_000_002,
    20_260_415_000_001,
    20_260_703_120_000,
    20_261_107_120_000,
    20_261_107_120_001,
    20_261_110_120_000,
];

async fn within<T>(limit: Duration, what: &str, fut: impl Future<Output = T>) -> T {
    tokio::time::timeout(limit, Box::pin(fut))
        .await
        .unwrap_or_else(|_| panic!("timed out after {limit:?}: {what}"))
}

fn options(pool: &PgPool) -> PgConnectOptions {
    (*pool.connect_options()).clone()
}

async fn probe(pool: &PgPool) -> PgConnection {
    within(
        PROBE_TIMEOUT,
        "probe connect",
        PgConnection::connect_with(&pool.connect_options()),
    )
    .await
    .expect("probe connection")
}

async fn boot(opts: PgConnectOptions) -> PgPool {
    within(BOOT_TIMEOUT, "boot", bookworm::connect_db_pool(opts))
        .await
        .expect("boot should succeed")
}

/// Advisory locks held anywhere in the current database.
async fn session_advisory_locks(conn: &mut PgConnection) -> i64 {
    within(
        PROBE_TIMEOUT,
        "count advisory locks",
        sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .fetch_one(&mut *conn),
    )
    .await
    .expect("count advisory locks")
}

/// Polls until no advisory lock remains. The whole drain, including every
/// query, is bounded by `PROBE_TIMEOUT`.
async fn wait_for_zero_advisory_locks(conn: &mut PgConnection) {
    within(PROBE_TIMEOUT, "advisory locks to drain", async {
        while session_advisory_locks(conn).await != 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
}

/// Runs a single-row scalar query on `conn`, bounded by `PROBE_TIMEOUT`.
async fn probe_scalar<T>(conn: &mut PgConnection, what: &str, sql: &'static str, key: i64) -> T
where
    T: Send + Unpin + for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    within(
        PROBE_TIMEOUT,
        what,
        sqlx::query_scalar(sql).bind(key).fetch_one(&mut *conn),
    )
    .await
    .unwrap_or_else(|e| panic!("{what}: {e}"))
}

/// Whether a specific bigint advisory lock key is held in this database.
async fn advisory_lock_held(conn: &mut PgConnection, key: i64) -> bool {
    within(
        PROBE_TIMEOUT,
        "targeted advisory lock check",
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
             AND ((classid::bigint << 32) | objid::bigint) = $1 AND objsubid = 1)",
        )
        .bind(key)
        .fetch_one(&mut *conn),
    )
    .await
    .expect("targeted advisory lock check")
}

async fn assert_boot_locks_released(conn: &mut PgConnection) {
    assert!(!advisory_lock_held(conn, cja::db::MIGRATION_LOCK_ID).await);
    assert!(!advisory_lock_held(conn, LEGACY_LOCK_ID).await);
}

/// `(version, success)` rows of the ledger, ordered by version.
async fn ledger(conn: &mut PgConnection) -> Vec<(i64, bool)> {
    within(
        PROBE_TIMEOUT,
        "read ledger",
        sqlx::query_as("SELECT version, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&mut *conn),
    )
    .await
    .expect("read ledger")
}

/// Full ledger snapshot including install metadata.
async fn ledger_snapshot(conn: &mut PgConnection) -> Vec<(i64, Vec<u8>, String, i64)> {
    within(
        PROBE_TIMEOUT,
        "snapshot ledger",
        sqlx::query(
            "SELECT version, checksum, installed_on::text AS installed_on, execution_time \
             FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(&mut *conn),
    )
    .await
    .expect("snapshot ledger")
    .into_iter()
    .map(|r| {
        (
            r.get("version"),
            r.get("checksum"),
            r.get("installed_on"),
            r.get("execution_time"),
        )
    })
    .collect()
}

fn merged_forward_versions() -> Vec<i64> {
    let mut versions: Vec<i64> = bookworm::MIGRATOR
        .iter()
        .filter(|m| m.migration_type.is_up_migration())
        .map(|m| m.version)
        .collect();
    versions.sort_unstable();
    versions.dedup();
    versions
}

#[sqlx::test(migrator = "bookworm::MIGRATOR")]
async fn schema_contract_passes(pool: PgPool) {
    within(
        TEST_TIMEOUT,
        "schema_contract_passes",
        schema_contract_passes_body(pool),
    )
    .await;
}

async fn schema_contract_passes_body(pool: PgPool) {
    cja::db::check_schema(&pool).await.unwrap();
}

#[sqlx::test(migrations = false)]
async fn fresh_bootstrap_applies_merged_set(pool: PgPool) {
    within(
        TEST_TIMEOUT,
        "fresh_bootstrap_applies_merged_set",
        fresh_bootstrap_applies_merged_set_body(pool),
    )
    .await;
}

async fn fresh_bootstrap_applies_merged_set_body(pool: PgPool) {
    let booted = boot(options(&pool)).await;
    let mut conn = probe(&pool).await;

    let expected = merged_forward_versions();
    assert_eq!(expected.len(), 17);
    assert!(expected.contains(&NEW_CJA_VERSION));

    let rows = ledger(&mut conn).await;
    assert_eq!(
        rows.iter().map(|(v, _)| *v).collect::<Vec<_>>(),
        expected,
        "ledger must equal the merged forward set"
    );
    assert!(rows.iter().all(|(_, ok)| *ok), "every row must be success");

    assert!(!booted.is_closed());
    assert_eq!(session_advisory_locks(&mut conn).await, 0);
    assert_boot_locks_released(&mut conn).await;
}

#[sqlx::test(migrations = false)]
async fn boot_pool_connections_keep_new_york_timezone(pool: PgPool) {
    within(
        TEST_TIMEOUT,
        "boot_pool_connections_keep_new_york_timezone",
        boot_pool_connections_keep_new_york_timezone_body(pool),
    )
    .await;
}

async fn boot_pool_connections_keep_new_york_timezone_body(pool: PgPool) {
    let booted = boot(options(&pool)).await;
    assert_eq!(booted.options().get_max_connections(), 5);

    let mut held = Vec::new();
    for _ in 0..5 {
        held.push(
            within(PROBE_TIMEOUT, "acquire", booted.acquire())
                .await
                .expect("acquire boot pool connection"),
        );
    }

    let mut pids = HashSet::new();
    for conn in &mut held {
        let tz: String = sqlx::query_scalar("SHOW timezone")
            .fetch_one(&mut **conn)
            .await
            .unwrap();
        assert_eq!(tz, "America/New_York");
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut **conn)
            .await
            .unwrap();
        pids.insert(pid);
    }
    assert_eq!(pids.len(), 5, "five distinct backends");

    // Control: a connection outside the boot pool does not get the hook.
    let mut plain = probe(&pool).await;
    let plain_tz: String = sqlx::query_scalar("SHOW timezone")
        .fetch_one(&mut plain)
        .await
        .unwrap();
    assert_ne!(plain_tz, "America/New_York");
}

#[sqlx::test(migrations = false)]
async fn boots_over_pre_adoption_ledger_without_reapplying_ddl(pool: PgPool) {
    within(
        TEST_TIMEOUT,
        "boots_over_pre_adoption_ledger_without_reapplying_ddl",
        boots_over_pre_adoption_ledger_without_reapplying_ddl_body(pool),
    )
    .await;
}

async fn boots_over_pre_adoption_ledger_without_reapplying_ddl_body(pool: PgPool) {
    // Reproduce the edbb34e ledger: everything except cja's newest migration.
    let pre = Migrator::with_migrations(
        bookworm::MIGRATOR
            .iter()
            .filter(|m| m.version != NEW_CJA_VERSION)
            .cloned()
            .collect(),
    );
    within(BOOT_TIMEOUT, "pre-adoption migrate", pre.run(&pool))
        .await
        .expect("pre-adoption ledger");

    let mut conn = probe(&pool).await;
    let rows = ledger(&mut conn).await;
    assert_eq!(
        rows.iter().map(|(v, _)| *v).collect::<Vec<_>>(),
        BASELINE_VERSIONS.to_vec()
    );
    assert!(rows.iter().all(|(_, ok)| *ok));

    sqlx::query("INSERT INTO books (title) VALUES ('Sentinel Book')")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO crons (cron_id, name, last_run_at, created_at, updated_at) VALUES (gen_random_uuid(), 'sentinel_cron', now(), now(), now())")
        .execute(&mut conn)
        .await
        .unwrap();
    let before = ledger_snapshot(&mut conn).await;

    // Boot 1 applies only the new cja migration.
    let first = boot(options(&pool)).await;
    let after_first = ledger_snapshot(&mut conn).await;
    assert_eq!(after_first.len(), before.len() + 1);
    let (kept, added): (Vec<_>, Vec<_>) = after_first
        .iter()
        .cloned()
        .partition(|row| row.0 != NEW_CJA_VERSION);
    assert_eq!(kept, before, "existing ledger rows must be untouched");
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].0, NEW_CJA_VERSION);

    let session_columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = 'sessions' \
         AND column_name IN ('user_id', 'flash_message', 'flash_type') ORDER BY column_name",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        session_columns,
        vec!["flash_message", "flash_type", "user_id"]
    );

    let books: i64 = sqlx::query_scalar("SELECT count(*) FROM books WHERE title = 'Sentinel Book'")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(books, 1);
    let crons: i64 = sqlx::query_scalar("SELECT count(*) FROM crons WHERE name = 'sentinel_cron'")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(crons, 1);

    assert!(!first.is_closed());
    assert_eq!(session_advisory_locks(&mut conn).await, 0);
    assert_boot_locks_released(&mut conn).await;
    within(PROBE_TIMEOUT, "close first boot pool", first.close()).await;

    // Boot 2 is a no-op.
    let second = boot(options(&pool)).await;
    assert_eq!(ledger_snapshot(&mut conn).await, after_first);
    assert!(!second.is_closed());
    assert_eq!(session_advisory_locks(&mut conn).await, 0);
}

#[sqlx::test(migrations = false)]
async fn concurrent_boots_wait_on_cja_lock(pool: PgPool) {
    within(
        TEST_TIMEOUT,
        "concurrent_boots_wait_on_cja_lock",
        concurrent_boots_wait_on_cja_lock_body(pool),
    )
    .await;
}

async fn concurrent_boots_wait_on_cja_lock_body(pool: PgPool) {
    let mut holder = probe(&pool).await;
    let locked: bool = probe_scalar(
        &mut holder,
        "holder acquires cja lock",
        "SELECT true FROM pg_advisory_lock($1)",
        cja::db::MIGRATION_LOCK_ID,
    )
    .await;
    assert!(locked);

    let opts = options(&pool);
    let a = tokio::spawn(bookworm::connect_db_pool(
        opts.clone().application_name("bw1354-boot-a"),
    ));
    let b = tokio::spawn(bookworm::connect_db_pool(
        opts.clone().application_name("bw1354-boot-b"),
    ));

    let mut watcher = probe(&pool).await;
    // The whole observation, including each query, must finish inside the
    // deadline; a match that arrives late is a failure, not a pass.
    within(CONTENTION_TIMEOUT, "both boots to poll cja's lock", async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT application_name) FROM pg_stat_activity \
                 WHERE datname = current_database() \
                 AND application_name IN ('bw1354-boot-a', 'bw1354-boot-b') \
                 AND query LIKE 'SELECT pg_try_advisory_lock%'",
            )
            .fetch_one(&mut watcher)
            .await
            .unwrap();
            if waiting == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    assert!(!a.is_finished());
    assert!(!b.is_finished());
    let no_ledger: bool = within(
        PROBE_TIMEOUT,
        "ledger absence check",
        sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations') IS NULL")
            .fetch_one(&mut watcher),
    )
    .await
    .unwrap();
    assert!(no_ledger, "nothing may migrate while the lock is held");

    let unlocked: bool = probe_scalar(
        &mut holder,
        "holder releases cja lock",
        "SELECT pg_advisory_unlock($1)",
        cja::db::MIGRATION_LOCK_ID,
    )
    .await;
    assert!(unlocked);

    let (ra, rb) = within(BOOT_TIMEOUT, "concurrent boots", async {
        (a.await, b.await)
    })
    .await;
    let pool_a = ra.expect("join a").expect("boot a");
    let pool_b = rb.expect("join b").expect("boot b");

    let rows = ledger(&mut watcher).await;
    assert_eq!(
        rows.iter().map(|(v, _)| *v).collect::<Vec<_>>(),
        merged_forward_versions(),
        "each version applied exactly once"
    );
    assert_eq!(rows.len(), 17);
    assert!(rows.iter().all(|(_, ok)| *ok));

    assert!(!pool_a.is_closed() && !pool_b.is_closed());
    assert_eq!(session_advisory_locks(&mut watcher).await, 0);
}

#[sqlx::test(migrations = false)]
async fn failed_migration_releases_boot_lock(pool: PgPool) {
    within(
        TEST_TIMEOUT,
        "failed_migration_releases_boot_lock",
        failed_migration_releases_boot_lock_body(pool),
    )
    .await;
}

async fn failed_migration_releases_boot_lock_body(pool: PgPool) {
    let mut conn = probe(&pool).await;
    sqlx::query("CREATE TABLE public.books (x int)")
        .execute(&mut conn)
        .await
        .unwrap();

    let booted: PgPool = within(
        PROBE_TIMEOUT,
        "connect failing boot pool",
        bookworm::db_pool_options().connect_with(options(&pool)),
    )
    .await
    .unwrap();
    let err = within(BOOT_TIMEOUT, "failing migrate", bookworm::migrate(&booted))
        .await
        .expect_err("migration must fail on the pre-existing books table");
    let msg = format!("{err:#}");
    assert!(msg.contains("20260312000001"), "{msg}");
    assert!(msg.contains(r#"relation "books" already exists"#), "{msg}");

    let rows = ledger(&mut conn).await;
    let versions: Vec<i64> = rows.iter().map(|(v, _)| *v).collect();
    let framework_before: Vec<i64> = merged_forward_versions()
        .into_iter()
        .filter(|v| *v < FIRST_APP_VERSION)
        .collect();
    assert_eq!(framework_before.len(), 5);
    assert_eq!(
        versions, framework_before,
        "earlier migrations stay committed"
    );
    assert!(!versions.contains(&FIRST_APP_VERSION));

    // The lock is released while the pool is still live.
    assert!(!booted.is_closed());
    assert!(!advisory_lock_held(&mut conn, cja::db::MIGRATION_LOCK_ID).await);
    let got: bool = probe_scalar(
        &mut conn,
        "reacquire cja lock",
        "SELECT pg_try_advisory_lock($1)",
        cja::db::MIGRATION_LOCK_ID,
    )
    .await;
    assert!(got, "cja's boot lock must be free after a failed migration");
    let released: bool = probe_scalar(
        &mut conn,
        "release reacquired cja lock",
        "SELECT pg_advisory_unlock($1)",
        cja::db::MIGRATION_LOCK_ID,
    )
    .await;
    assert!(released);
    // sqlx's own migrator lock is freed when cja closes the backend, which
    // Postgres processes asynchronously, so poll for it.
    wait_for_zero_advisory_locks(&mut conn).await;

    // The pool is not poisoned: fix the blocker and migrate again.
    sqlx::query("DROP TABLE public.books")
        .execute(&mut conn)
        .await
        .unwrap();
    within(BOOT_TIMEOUT, "retry migrate", bookworm::migrate(&booted))
        .await
        .expect("retry should succeed");
    let rows = ledger(&mut conn).await;
    assert_eq!(
        rows.iter().map(|(v, _)| *v).collect::<Vec<_>>(),
        merged_forward_versions()
    );
    assert!(rows.iter().all(|(_, ok)| *ok));
    assert_eq!(session_advisory_locks(&mut conn).await, 0);
}
