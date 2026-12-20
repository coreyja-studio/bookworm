//! Reylo-typed queries (spike). Every query here previously needed a manual
//! sqlx `as "x!"` nullability override; Reylo infers nullability and
//! cardinality (`Row` / `Option<Row>` / `Vec<Row>`) from the live schema.

use chrono::{Datelike, NaiveDate};
use cja::jiff::civil::Date;

/// Reylo maps `DATE` to chrono only (no type-override hook), so dates are
/// converted to the jiff types cja standardises on at the edge.
pub(crate) fn jiff_date(d: NaiveDate) -> Date {
    Date::new(
        i16::try_from(d.year()).expect("year fits i16"),
        i8::try_from(d.month()).expect("month fits i8"),
        i8::try_from(d.day()).expect("day fits i8"),
    )
    .expect("Postgres DATE is a valid civil date")
}

#[reylo::sql("SELECT COUNT(*) AS count FROM reads WHERE deleted_at IS NULL")]
pub mod count_reads {}

#[reylo::sql("SELECT COUNT(DISTINCT book_id) AS count FROM reads WHERE deleted_at IS NULL")]
pub mod count_unique_books {}

#[reylo::sql(
    "
    SELECT b.book_id, b.title, b.author, r.read_date,
           (b.cover_image IS NOT NULL OR b.cover_url IS NOT NULL) AS has_cover
    FROM reads r JOIN books b ON b.book_id = r.book_id
    WHERE r.deleted_at IS NULL
    ORDER BY r.created_at DESC LIMIT 3
"
)]
pub mod recent_reads {}

#[reylo::sql(
    "
    SELECT b.book_id, b.title, b.author,
           COUNT(r.read_id) AS read_count,
           MAX(r.read_date) AS last_read_date,
           BOOL_OR(b.cover_image IS NOT NULL OR b.cover_url IS NOT NULL) AS has_cover
    FROM books b
    JOIN reads r ON r.book_id = b.book_id
    WHERE r.deleted_at IS NULL
      AND (:search::nullable(text) IS NULL
           OR b.title ILIKE '%' || :search::nullable(text) || '%'
           OR b.author ILIKE '%' || :search::nullable(text) || '%')
    GROUP BY b.book_id, b.title, b.author
    ORDER BY MAX(r.read_date) DESC, MAX(r.created_at) DESC
    LIMIT 50 OFFSET :offset
"
)]
pub mod library_by_recent {}

#[reylo::sql(
    "
    SELECT b.book_id, b.title, b.author,
           COUNT(r.read_id) AS read_count,
           MAX(r.read_date) AS last_read_date,
           BOOL_OR(b.cover_image IS NOT NULL OR b.cover_url IS NOT NULL) AS has_cover
    FROM books b
    JOIN reads r ON r.book_id = b.book_id
    WHERE r.deleted_at IS NULL
      AND (:search::nullable(text) IS NULL
           OR b.title ILIKE '%' || :search::nullable(text) || '%'
           OR b.author ILIKE '%' || :search::nullable(text) || '%')
    GROUP BY b.book_id, b.title, b.author
    ORDER BY LOWER(b.title) ASC
    LIMIT 50 OFFSET :offset
"
)]
pub mod library_by_title {}

#[reylo::sql(
    "
    SELECT b.book_id, b.title, b.author, r.read_date,
           (b.cover_image IS NOT NULL OR b.cover_url IS NOT NULL) AS has_cover
    FROM reads r
    JOIN books b ON b.book_id = r.book_id
    WHERE r.deleted_at IS NULL
    ORDER BY r.read_date DESC, r.created_at DESC
    LIMIT :limit OFFSET :offset
"
)]
pub mod history_page {}

#[reylo::sql(
    "
    SELECT COUNT(*) AS count FROM reads
    WHERE read_date >= CURRENT_DATE - INTERVAL '7 days' AND deleted_at IS NULL
"
)]
pub mod reads_last_7_days {}

#[reylo::sql(
    "
    SELECT b.title, b.author, COUNT(r.read_id) AS read_count
    FROM reads r JOIN books b ON b.book_id = r.book_id
    WHERE r.deleted_at IS NULL
    GROUP BY b.book_id, b.title, b.author
    ORDER BY COUNT(r.read_id) DESC, MAX(r.read_date) DESC
    LIMIT 1
"
)]
pub mod fave_book {
    pub(crate) use crate::FaveBook as Row;
}

#[reylo::sql(
    "
    SELECT b.author, COUNT(DISTINCT b.book_id) AS book_count
    FROM reads r JOIN books b ON b.book_id = r.book_id
    WHERE r.deleted_at IS NULL AND b.author != ''
    GROUP BY b.author
    ORDER BY COUNT(DISTINCT b.book_id) DESC
    LIMIT 1
"
)]
pub mod fave_author {
    pub(crate) use crate::FaveAuthor as Row;
}

#[reylo::sql(
    "
    SELECT title, author, isbn, cover_url,
           (cover_image IS NOT NULL OR cover_url IS NOT NULL) AS has_cover
    FROM books WHERE book_id = :book_id::uuid
"
)]
pub mod book_info {
    pub(crate) use crate::BookInfo as Row;
}

#[reylo::sql(
    "
    SELECT b.book_id, b.title, b.author, COUNT(r.read_id) AS read_count
    FROM books b
    JOIN reads r ON r.book_id = b.book_id
    WHERE b.book_id != :book_id::uuid AND r.deleted_at IS NULL
    GROUP BY b.book_id, b.title, b.author
    ORDER BY b.title ASC
"
)]
pub mod merge_candidates {
    pub(crate) use crate::MergeCandidate as Row;
}

#[reylo::sql(
    "
    SELECT b.book_id, b.title, b.author,
           COUNT(r.read_id) AS read_count,
           BOOL_OR(b.cover_image IS NOT NULL OR b.cover_url IS NOT NULL) AS has_cover
    FROM books b
    LEFT JOIN reads r ON r.book_id = b.book_id AND r.deleted_at IS NULL
    WHERE b.title % :q OR b.author % :q
       OR b.title ILIKE '%' || :q || '%'
       OR b.author ILIKE '%' || :q || '%'
       OR REGEXP_REPLACE(b.title, '[^a-zA-Z0-9 ]', '', 'g') ILIKE '%' || :q_stripped || '%'
       OR REGEXP_REPLACE(b.author, '[^a-zA-Z0-9 ]', '', 'g') ILIKE '%' || :q_stripped || '%'
    GROUP BY b.book_id, b.title, b.author
    ORDER BY GREATEST(similarity(b.title, :q), similarity(b.author, :q)) DESC
    LIMIT 10
"
)]
pub mod search_books {
    pub(crate) use crate::SearchResult as Row;
}

#[reylo::sql(
    "
    SELECT COUNT(*) AS count FROM reads
    WHERE read_date > CURRENT_DATE - INTERVAL '7 days' AND deleted_at IS NULL
"
)]
pub mod weekly_reads {}

#[reylo::sql(
    "
    SELECT COUNT(DISTINCT r.book_id) AS count
    FROM reads r
    WHERE r.read_date > CURRENT_DATE - INTERVAL '7 days'
      AND r.deleted_at IS NULL
      AND NOT EXISTS (
          SELECT 1 FROM reads r2
          WHERE r2.book_id = r.book_id
            AND r2.read_date <= CURRENT_DATE - INTERVAL '7 days'
            AND r2.deleted_at IS NULL
      )
"
)]
pub mod weekly_new_unique_books {}

#[reylo::sql(
    "
    SELECT b.title, COUNT(*) AS count
    FROM reads r JOIN books b ON b.book_id = r.book_id
    WHERE r.read_date > CURRENT_DATE - INTERVAL '7 days'
      AND r.deleted_at IS NULL
    GROUP BY b.book_id, b.title
    ORDER BY COUNT(*) DESC
    LIMIT 1
"
)]
pub mod weekly_most_read_book {}

// TO_CHAR/TRIM are opaque to Reylo, so `day_name` would be `Option<String>`
// even though `read_date` is NOT NULL. COALESCE states the invariant in SQL
// (the old code said it with `as "day_name!"`).
#[reylo::sql(
    "
    SELECT COALESCE(TRIM(TO_CHAR(read_date, 'Day')), '') AS day_name, COUNT(*) AS count
    FROM reads
    WHERE read_date > CURRENT_DATE - INTERVAL '7 days' AND deleted_at IS NULL
    GROUP BY read_date
    ORDER BY COUNT(*) DESC
    LIMIT 1
"
)]
pub mod weekly_busiest_day {}

#[reylo::sql(
    "
    SELECT COUNT(DISTINCT read_date) AS count
    FROM reads
    WHERE read_date > CURRENT_DATE - INTERVAL '7 days' AND deleted_at IS NULL
"
)]
pub mod weekly_days_with_reads {}

impl From<recent_reads::Row> for crate::ReadEntry {
    fn from(r: recent_reads::Row) -> Self {
        Self {
            book_id: r.book_id,
            title: r.title,
            author: r.author,
            read_date: jiff_date(r.read_date),
            has_cover: r.has_cover,
        }
    }
}

impl From<history_page::Row> for crate::ReadEntry {
    fn from(r: history_page::Row) -> Self {
        Self {
            book_id: r.book_id,
            title: r.title,
            author: r.author,
            read_date: jiff_date(r.read_date),
            has_cover: r.has_cover,
        }
    }
}

impl From<library_by_recent::Row> for crate::LibraryEntry {
    fn from(r: library_by_recent::Row) -> Self {
        Self {
            book_id: r.book_id,
            title: r.title,
            author: r.author,
            read_count: r.read_count,
            last_read_date: jiff_date(r.last_read_date),
            has_cover: r.has_cover,
        }
    }
}

impl From<library_by_title::Row> for crate::LibraryEntry {
    fn from(r: library_by_title::Row) -> Self {
        Self {
            book_id: r.book_id,
            title: r.title,
            author: r.author,
            read_count: r.read_count,
            last_read_date: jiff_date(r.last_read_date),
            has_cover: r.has_cover,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LibraryEntry, ReadEntry};

    /// Runs every Reylo query against seeded rows: proves the inferred
    /// non-null columns decode at runtime, the cardinalities hold, and the
    /// chrono → jiff edge conversion is exact.
    #[sqlx::test]
    async fn every_query_decodes_against_seeded_rows(pool: sqlx::PgPool) {
        let a = uuid::Uuid::from_u128(1);
        let b = uuid::Uuid::from_u128(2);
        let orphan = uuid::Uuid::from_u128(3);
        sqlx::query(
            "INSERT INTO books (book_id, title, author, cover_url) VALUES
               ($1, 'Goodnight Moon', 'Margaret Wise Brown', 'https://x/c.jpg'),
               ($2, 'Brown Bear', '', NULL),
               ($3, 'Never Read', 'Nobody', NULL)",
        )
        .bind(a)
        .bind(b)
        .bind(orphan)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO reads (book_id, read_date) VALUES
               ($1, CURRENT_DATE - 1), ($1, CURRENT_DATE), ($2, DATE '2020-02-29')",
        )
        .bind(a)
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(count_reads::Query.run(&pool).await.unwrap().count, 3);
        assert_eq!(count_unique_books::Query.run(&pool).await.unwrap().count, 2);
        assert_eq!(reads_last_7_days::Query.run(&pool).await.unwrap().count, 2);

        let recent: Vec<ReadEntry> = recent_reads::Query
            .run(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(ReadEntry::from)
            .collect();
        assert_eq!(recent.len(), 3);

        let lib: Vec<LibraryEntry> = library_by_title::Query {
            search: None,
            offset: 0,
        }
        .run(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(LibraryEntry::from)
        .collect();
        assert_eq!(lib.len(), 2, "inner join excludes the never-read book");
        let moon = lib.iter().find(|e| e.book_id == a).unwrap();
        assert_eq!(moon.read_count, 2);
        assert!(moon.has_cover);
        assert!(moon.last_read_date > Date::new(2020, 2, 29).unwrap());

        let filtered = library_by_recent::Query {
            search: Some("moon"),
            offset: 0,
        }
        .run(&pool)
        .await
        .unwrap();
        assert_eq!(filtered.len(), 1);

        let hist: Vec<ReadEntry> = history_page::Query {
            limit: 50,
            offset: 0,
        }
        .run(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(ReadEntry::from)
        .collect();
        assert!(
            hist.iter()
                .any(|r| r.read_date == Date::new(2020, 2, 29).unwrap())
        );

        let fave = fave_book::Query.run(&pool).await.unwrap().unwrap();
        assert_eq!(
            (fave.title.as_str(), fave.read_count),
            ("Goodnight Moon", 2)
        );
        let author = fave_author::Query.run(&pool).await.unwrap().unwrap();
        assert_eq!(author.author, "Margaret Wise Brown");

        let info = book_info::Query { book_id: orphan }
            .run(&pool)
            .await
            .unwrap()
            .unwrap();
        assert!(!info.has_cover && info.isbn.is_none());
        assert!(
            book_info::Query {
                book_id: uuid::Uuid::nil()
            }
            .run(&pool)
            .await
            .unwrap()
            .is_none()
        );

        let cands = merge_candidates::Query { book_id: a }
            .run(&pool)
            .await
            .unwrap();
        assert_eq!(cands.len(), 1);

        // LEFT JOIN: the never-read book still matches, with read_count 0.
        let hits = search_books::Query {
            q: "Never",
            q_stripped: "Never",
        }
        .run(&pool)
        .await
        .unwrap();
        let never = hits.iter().find(|h| h.book_id == orphan).unwrap();
        assert_eq!(never.read_count, 0);
        assert!(!never.has_cover);

        assert!(
            weekly_most_read_book::Query
                .run(&pool)
                .await
                .unwrap()
                .is_some()
        );
        let day = weekly_busiest_day::Query.run(&pool).await.unwrap().unwrap();
        assert_ne!(day.day_name, "");
        assert!(
            weekly_days_with_reads::Query
                .run(&pool)
                .await
                .unwrap()
                .count
                >= 1
        );
        assert_eq!(
            weekly_new_unique_books::Query
                .run(&pool)
                .await
                .unwrap()
                .count,
            1
        );
        assert!(weekly_reads::Query.run(&pool).await.unwrap().count >= 1);
    }

    #[test]
    fn jiff_date_round_trips_edges() {
        for (y, m, d) in [(1, 1, 1), (2024, 2, 29), (9999, 12, 31)] {
            let n = NaiveDate::from_ymd_opt(y, m, d).unwrap();
            assert_eq!(jiff_date(n).to_string(), n.to_string());
        }
    }
}
