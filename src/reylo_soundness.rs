//! Spike: adversarial nullability/cardinality cases. Each `must_null` call
//! only compiles if Reylo typed the column `Option<_>`.
#![allow(dead_code, clippy::pedantic)]
fn must_null<T>(_: &Option<T>) {}

#[reylo::sql(
    "SELECT MAX(r.read_date)::text AS m, MAX(r.deleted_at)::text AS d, b.book_id
   FROM books b LEFT JOIN reads r ON r.book_id = b.book_id GROUP BY b.book_id"
)]
pub mod max_left_join {}

#[reylo::sql(
    "SELECT MAX(read_date)::text AS m, SUM(1) AS s, AVG(1.0::float8) AS a, ARRAY_AGG(read_id) AS arr, STRING_AGG(read_id::text, ',') AS sa FROM reads"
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
    "WITH x AS (SELECT b.book_id, r.read_date FROM books b LEFT JOIN reads r USING (book_id)) SELECT read_date::text AS rd FROM x"
)]
pub mod cte_left_join {}

#[reylo::sql(
    "SELECT l.read_date::text AS rd FROM books b LEFT JOIN LATERAL (SELECT read_date FROM reads WHERE book_id = b.book_id LIMIT 1) l ON true"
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
        must_null(&r.m);
        must_null(&r.d);
    }
    let r = agg_empty_table::Query.run(pool).await?;
    must_null(&r.m);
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
        must_null(&r.rd);
    }
    for r in lateral::Query.run(pool).await? {
        must_null(&r.rd);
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
