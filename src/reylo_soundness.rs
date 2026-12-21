//! Spike: adversarial nullability/cardinality cases. Each `must_null` call
//! only compiles if Reylo typed the column `Option<_>`.
#![allow(dead_code, clippy::pedantic)]
fn must_null<T>(_: &Option<T>) {}

use cja::jiff::{
    Timestamp,
    civil::{Date, DateTime, Time},
};

// jiff probes: column types and nullability for date/time expressions.
#[reylo::sql(
    "SELECT r.read_date, r.created_at, r.deleted_at,
            NOW() AS now, CURRENT_DATE AS today, LOCALTIMESTAMP AS local_ts,
            r.read_date + 1 AS next_day,
            r.read_date - INTERVAL '7 days' AS week_ago,
            date_trunc('day', r.created_at) AS day_start,
            r.created_at AT TIME ZONE 'UTC' AS created_utc,
            r.created_at::time AS created_time,
            GREATEST(r.created_at, r.deleted_at) AS greatest_ts,
            COALESCE(r.deleted_at, r.created_at) AS coalesced_ts
     FROM reads r"
)]
pub mod jiff_exprs {}

#[reylo::sql(
    "SELECT c.last_run_at, c.last_run_at::timestamp AS naive, NULLIF(c.last_run_at, c.created_at)::timestamp AS naive_opt, ARRAY[c.last_run_at::date] AS dates FROM crons c"
)]
pub mod jiff_naive_timestamps {}

#[reylo::sql(
    "SELECT MAX(r.read_date) AS m, MAX(r.deleted_at) AS d, b.book_id
   FROM books b LEFT JOIN reads r ON r.book_id = b.book_id GROUP BY b.book_id"
)]
pub mod max_left_join {}

#[reylo::sql(
    "SELECT MAX(read_date) AS m, SUM(1) AS s, AVG(1.0::float8) AS a, ARRAY_AGG(read_id) AS arr, STRING_AGG(read_id::text, ',') AS sa FROM reads"
)]
pub mod agg_empty_table {}

#[reylo::sql(
    "SELECT b.title AS bt, r.read_id FROM reads r LEFT JOIN books b ON b.book_id = r.book_id AND b.author = 'x'"
)]
pub mod left_join_right_side {}

#[reylo::sql(
    "SELECT b.title AS bt, r.read_id AS rid FROM books b FULL OUTER JOIN reads r ON r.book_id = b.book_id"
)]
pub mod full_join {}

#[reylo::sql("SELECT (SELECT title FROM books LIMIT 1) AS t")]
pub mod scalar_subquery {}

#[reylo::sql(
    "SELECT CASE WHEN author = '' THEN title END AS c, NULLIF(author, '') AS n FROM books"
)]
pub mod case_nullif {}

#[reylo::sql("SELECT title FROM books UNION ALL SELECT NULL::text")]
pub mod union_null {}

#[reylo::sql("SELECT LAG(title) OVER (ORDER BY created_at) AS prev FROM books")]
pub mod window_lag {}

#[reylo::sql(
    "WITH x AS (SELECT b.book_id, r.read_date FROM books b LEFT JOIN reads r USING (book_id)) SELECT read_date AS rd FROM x"
)]
pub mod cte_left_join {}

#[reylo::sql(
    "SELECT l.read_date AS rd FROM books b LEFT JOIN LATERAL (SELECT read_date FROM reads WHERE book_id = b.book_id LIMIT 1) l ON true"
)]
pub mod lateral {}

#[reylo::sql("SELECT LOWER(isbn) AS li, isbn || 'x' AS cat, COALESCE(isbn, '') AS co FROM books")]
pub mod fn_strict {}

#[reylo::sql(
    "SELECT (cover_image IS NOT NULL OR cover_url IS NOT NULL) AS has_cover, cover_image IS NULL AS ci, isbn = 'x' AS eq FROM books"
)]
pub mod bool_exprs {}

// Cardinality probes
#[reylo::sql("SELECT book_id FROM books WHERE isbn = :isbn")]
pub mod by_isbn_partial_unique {}

#[reylo::sql("SELECT book_id FROM books WHERE LOWER(title) = LOWER(:title)")]
pub mod by_lower_title_expr_unique {}

#[reylo::sql(
    "INSERT INTO books (title, author) VALUES (:title, :author) ON CONFLICT DO NOTHING RETURNING book_id"
)]
pub mod insert_on_conflict_nothing {}

#[reylo::sql("UPDATE reads SET deleted_at = NOW() WHERE read_id = :id::uuid RETURNING book_id")]
pub mod update_returning_pk {}

#[reylo::sql("SELECT isbn FROM books WHERE isbn IS NOT NULL")]
pub mod narrowed_by_where {}

pub async fn probe(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    for r in max_left_join::Query.run(pool).await? {
        let _: Option<Date> = r.m;
        let _: Option<Timestamp> = r.d;
    }
    for r in jiff_exprs::Query.run(pool).await? {
        let _: Date = r.read_date;
        let _: Timestamp = r.created_at;
        let _: Option<Timestamp> = r.deleted_at;
        let _: Timestamp = r.now;
        let _: Date = r.today;
        let _: DateTime = r.local_ts;
        let _: Date = r.next_day;
        let _: DateTime = r.week_ago;
        let _: Timestamp = r.day_start;
        let _: DateTime = r.created_utc;
        // Conservative: a timestamptz -> time cast of a NOT NULL column.
        let _: Option<Time> = r.created_time;
        let _: Timestamp = r.greatest_ts;
        let _: Timestamp = r.coalesced_ts;
    }
    for r in jiff_naive_timestamps::Query.run(pool).await? {
        let _: Timestamp = r.last_run_at;
        let _: DateTime = r.naive;
        let _: Option<DateTime> = r.naive_opt;
        let _: Vec<Date> = r.dates;
    }
    let r = agg_empty_table::Query.run(pool).await?;
    let _: Option<Date> = r.m;
    must_null(&r.s);
    must_null(&r.a);
    must_null(&r.arr);
    must_null(&r.sa);
    for r in left_join_right_side::Query.run(pool).await? {
        must_null(&r.bt);
    }
    for r in full_join::Query.run(pool).await? {
        must_null(&r.bt);
        must_null(&r.rid);
    }
    let r = scalar_subquery::Query.run(pool).await?;
    must_null(&r.t);
    for r in case_nullif::Query.run(pool).await? {
        must_null(&r.c);
        must_null(&r.n);
    }
    for r in union_null::Query.run(pool).await? {
        must_null(&r.title);
    }
    for r in window_lag::Query.run(pool).await? {
        must_null(&r.prev);
    }
    for r in cte_left_join::Query.run(pool).await? {
        let _: Option<Date> = r.rd;
    }
    for r in lateral::Query.run(pool).await? {
        let _: Option<Date> = r.rd;
    }
    for r in fn_strict::Query.run(pool).await? {
        must_null(&r.li);
        must_null(&r.cat);
        let _: String = r.co;
    }
    for r in bool_exprs::Query.run(pool).await? {
        let _: bool = r.has_cover;
        let _: bool = r.ci;
        must_null(&r.eq);
    }
    let _: Option<_> = by_isbn_partial_unique::Query { isbn: "x" }
        .run(pool)
        .await?;
    let _: Option<_> = by_lower_title_expr_unique::Query { title: "x" }
        .run(pool)
        .await?;
    let _: Option<_> = insert_on_conflict_nothing::Query {
        title: "x",
        author: "y",
    }
    .run(pool)
    .await?;
    let _: Option<_> = update_returning_pk::Query {
        id: uuid::Uuid::nil(),
    }
    .run(pool)
    .await?;
    for r in narrowed_by_where::Query.run(pool).await? {
        let _: String = r.isbn;
    }
    Ok(())
}

// jiff values bound as parameters.
#[reylo::sql(
    "SELECT :d::date AS d, :ts::timestamptz AS ts, :dt::timestamp AS dt, :t::time AS t,
            :nd::nullable(date) AS nd, :ds::date[] AS ds"
)]
pub mod jiff_roundtrip {}

#[reylo::sql(
    "SELECT read_id, read_date, created_at FROM reads
     WHERE read_date BETWEEN :from AND :to AND created_at < :before
     ORDER BY read_date"
)]
pub mod reads_between {}

#[sqlx::test]
async fn jiff_params_bind_and_round_trip(pool: sqlx::PgPool) {
    let d = Date::new(2024, 2, 29).unwrap();
    let ts: Timestamp = "2026-12-21T12:34:56.123456Z".parse().unwrap();
    let dt = d.at(23, 59, 59, 999_999_000);
    let t = Time::new(7, 30, 0, 0).unwrap();
    let r = jiff_roundtrip::Query {
        d,
        ts,
        dt,
        t,
        nd: None,
        ds: vec![d, Date::new(1, 1, 1).unwrap()],
    }
    .run(&pool)
    .await
    .unwrap();
    assert_eq!((r.d, r.ts, r.dt, r.t), (d, ts, dt, t));
    assert_eq!(r.nd, None);
    // Array elements are always Option (Postgres arrays may hold NULLs).
    assert_eq!(r.ds, vec![Some(d), Some(Date::new(1, 1, 1).unwrap())]);

    let book = uuid::Uuid::from_u128(9);
    sqlx::query("INSERT INTO books (book_id, title, author) VALUES ($1, 't', 'a')")
        .bind(book)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO reads (book_id, read_date) VALUES ($1, DATE '2024-02-28'), ($1, DATE '2024-02-29'), ($1, DATE '2024-03-01')",
    )
    .bind(book)
    .execute(&pool)
    .await
    .unwrap();
    let rows = reads_between::Query {
        from: Date::new(2024, 2, 29).unwrap(),
        to: Date::new(2024, 3, 31).unwrap(),
        before: Timestamp::now() + cja::jiff::SignedDuration::from_secs(60),
    }
    .run(&pool)
    .await
    .unwrap();
    let dates: Vec<Date> = rows.iter().map(|r| r.read_date).collect();
    assert_eq!(
        dates,
        vec![
            Date::new(2024, 2, 29).unwrap(),
            Date::new(2024, 3, 1).unwrap()
        ]
    );

    probe(&pool).await.unwrap();
}

/// Postgres keeps microseconds; jiff carries nanoseconds: binding truncates.
#[sqlx::test]
async fn jiff_sub_microsecond_timestamp(pool: sqlx::PgPool) {
    let ts: Timestamp = "2026-12-21T12:34:56.123456789Z".parse().unwrap();
    let r = jiff_roundtrip::Query {
        d: Date::new(2024, 1, 1).unwrap(),
        ts,
        dt: Date::new(2024, 1, 1).unwrap().at(0, 0, 0, 0),
        t: Time::midnight(),
        nd: None,
        ds: vec![],
    }
    .run(&pool)
    .await
    .unwrap();
    // Truncated to microseconds on the way in, same as sqlx's own codecs.
    assert_eq!(r.ts, "2026-12-21T12:34:56.123456Z".parse().unwrap());
}
