use std::collections::HashMap;

use axum::{
    extract::{DefaultBodyLimit, Form, Multipart, Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Redirect},
    routing::{get, post},
};
use cja::{
    color_eyre::{
        self,
        eyre::{Context as _, eyre},
    },
    server::cookies::CookieKey,
};
use lettre::transport::smtp::authentication::Credentials;
use maud::{DOCTYPE, Markup, PreEscaped, html};
use serde::{Deserialize, Serialize};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

pub use cja::Result;

// Merged cja + app migrations for #[sqlx::test(migrator = "bookworm::MIGRATOR")]. Tests only; boot uses migrate().
cja::combined_migrator!();

fn utc_today() -> cja::jiff::civil::Date {
    cja::jiff::Timestamp::now()
        .to_zoned_datetime(cja::jiff::tz::TimeZone::UTC)
        .date()
}

fn kindergarten_days(today: cja::jiff::civil::Date) -> (i64, i64, i64) {
    let birthday = cja::jiff::civil::Date::new(2025, 1, 18).expect("valid birthday");
    let start = cja::jiff::civil::Date::new(2030, 9, 1).expect("valid kindergarten date");
    (
        i64::from((start - today).get_days()).max(0),
        i64::from((start - birthday).get_days()),
        i64::from((today - birthday).get_days()).max(0),
    )
}

#[cfg(test)]
mod date_tests {
    use super::kindergarten_days;
    use cja::jiff::civil::Date;

    #[test]
    fn kindergarten_countdown_bounds() {
        assert_eq!(
            kindergarten_days(Date::new(2026, 1, 5).unwrap()),
            (1700, 2052, 352)
        );
        assert_eq!(
            kindergarten_days(Date::new(2030, 9, 2).unwrap()),
            (0, 2052, 2053)
        );
    }
}

pub mod observability;
mod secrets;
mod weekly_email;
pub use weekly_email::send_weekly_email;

#[derive(Clone)]
pub struct AppState {
    db: sqlx::PgPool,
    cookie_key: CookieKey,
    http_client: reqwest::Client,
    imgproxy_url: Option<String>,
    app_base_url: Option<String>,
    /// The SMTP login from setec. `None` means the weekly email reads
    /// `SMTP_USERNAME` and `SMTP_PASSWORD` when it sends.
    smtp_credentials: Option<Credentials>,
}

impl AppState {
    /// Reads secrets from setec when `SETEC_SERVER` is set, and from the
    /// environment otherwise. The refresher exists only in setec mode and must
    /// run under the supervisor.
    pub async fn from_env() -> color_eyre::Result<(Self, Option<cja_secret::Refresher>)> {
        if let Some((boot, refresher)) = secrets::load_from_env().await? {
            return Ok((Self::from_boot_secrets(boot).await?, Some(refresher)));
        }
        let db = setup_db_pool().await?;
        let cookie_key = CookieKey::from_env_or_generate()?;
        Ok((Self::new(db, cookie_key, None)?, None))
    }

    /// Validates `COOKIE_KEY`, connects and migrates, then builds the state.
    async fn from_boot_secrets(boot: secrets::BootSecrets) -> color_eyre::Result<Self> {
        let cookie_key = CookieKey::from_env_or_generate()?;
        let db = connect_db_pool(boot.database).await?;
        Self::new(db, cookie_key, Some(boot.smtp_credentials))
    }

    fn new(
        db: PgPool,
        cookie_key: CookieKey,
        smtp_credentials: Option<Credentials>,
    ) -> color_eyre::Result<Self> {
        let http_client = reqwest::Client::builder()
            .user_agent("Byte/1.0 (contact: corey@coreyja.com)")
            .build()?;
        let imgproxy_url = std::env::var("IMGPROXY_URL").ok();
        let app_base_url = std::env::var("APP_BASE_URL").ok();
        Ok(Self {
            db,
            cookie_key,
            http_client,
            imgproxy_url,
            app_base_url,
            smtp_credentials,
        })
    }

    #[must_use]
    pub fn for_testing(db: sqlx::PgPool) -> Self {
        let cookie_key = CookieKey::from_env_or_generate()
            .expect("CookieKey should be available in test environment");
        let http_client = reqwest::Client::builder()
            .user_agent("Byte/1.0 (contact: corey@coreyja.com)")
            .build()
            .expect("reqwest client should build");
        Self {
            db,
            cookie_key,
            http_client,
            imgproxy_url: None,
            app_base_url: None,
            smtp_credentials: None,
        }
    }

    fn cover_url(&self, book_id: uuid::Uuid, width: u32) -> String {
        if let (Some(imgproxy), Some(base)) = (&self.imgproxy_url, &self.app_base_url) {
            let source = format!("{base}/books/{book_id}/cover");
            format!(
                "{imgproxy}/unsafe/rs:fit:{width}:0/plain/{}",
                urlencoding::encode(&source)
            )
        } else {
            format!("/books/{book_id}/cover")
        }
    }
}

impl cja::app_state::AppState for AppState {
    fn version(&self) -> &'static str {
        observability::git_sha().unwrap_or(env!("CARGO_PKG_VERSION"))
    }

    fn db(&self) -> &sqlx::PgPool {
        &self.db
    }

    fn cookie_key(&self) -> &CookieKey {
        &self.cookie_key
    }
}

/// Pool options used at boot: five connections, each pinned to `America/New_York`.
#[must_use]
pub fn db_pool_options() -> PgPoolOptions {
    PgPoolOptions::new()
        .max_connections(5)
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::query("SET timezone = 'America/New_York'")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
}

/// Apply cja's framework migrations and the app's under cja's boot lock.
pub async fn migrate(pool: &PgPool) -> cja::Result<()> {
    cja::db::migrate_all(pool, &sqlx::migrate!()).await
}

/// Connect the boot pool and migrate it.
// skip_all: PgConnectOptions' Debug output can include the password.
#[tracing::instrument(skip_all, err)]
pub async fn connect_db_pool(options: PgConnectOptions) -> cja::Result<PgPool> {
    let pool = db_pool_options()
        .connect_with(options)
        .await
        .wrap_err("failed to connect to the database")?;
    migrate(&pool).await?;
    Ok(pool)
}

#[tracing::instrument(err)]
pub async fn setup_db_pool() -> cja::Result<PgPool> {
    let database_url = std::env::var("DATABASE_URL").wrap_err("DATABASE_URL must be set")?;
    let options: PgConnectOptions = database_url.parse().wrap_err("invalid DATABASE_URL")?;
    connect_db_pool(options).await
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn routes(app_state: AppState) -> axum::Router {
    axum::Router::new()
        .route("/", get(home))
        .route("/log", get(log_form).post(log_read))
        .route("/library", get(library))
        .route("/log/reread", post(log_reread))
        .route("/library/reread", post(library_reread))
        .route("/library/delete", post(library_delete))
        .route("/history", get(history))
        .route("/progress", get(progress))
        .route("/stats", get(stats))
        .route("/api/search", get(book_search))
        .route("/api/isbn/{isbn}", get(isbn_lookup))
        .route("/books/{book_id}", get(book_detail))
        .route("/books/{book_id}/read-again", post(book_read_again))
        .route("/books/{book_id}/edit", post(edit_book))
        .route("/books/{book_id}/update-isbn", post(update_book_isbn))
        .route("/books/{book_id}/cover", get(book_cover))
        .route("/books/{book_id}/upload-cover", post(upload_cover))
        .route("/books/{book_id}/merge", get(merge_form).post(merge_books))
        .route("/manifest.webmanifest", get(manifest))
        .route("/icon.svg", get(icon_svg))
        .layer(DefaultBodyLimit::max(20 * 1024 * 1024))
        .with_state(app_state)
}

async fn manifest() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/manifest+json")],
        include_str!("static/manifest.json"),
    )
}

async fn icon_svg() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_str!("static/icon.svg"),
    )
}

// ---------------------------------------------------------------------------
// Handler structs
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct LogReadInput {
    title: String,
    author: String,
    isbn: Option<String>,
    cover_url: Option<String>,
}

#[derive(Deserialize)]
struct LibraryParams {
    page: Option<u32>,
    q: Option<String>,
    sort: Option<String>,
    reread: Option<String>,
    deleted: Option<String>,
}

#[derive(Deserialize)]
struct ProgressParams {
    mode: Option<String>,
}

#[derive(Deserialize)]
struct HistoryParams {
    page: Option<u32>,
}

#[allow(dead_code)]
struct LibraryEntry {
    book_id: uuid::Uuid,
    title: String,
    author: String,
    read_count: i64,
    last_read_date: cja::jiff::civil::Date,
    has_cover: bool,
}

#[allow(dead_code)]
struct ReadEntry {
    book_id: uuid::Uuid,
    title: String,
    author: String,
    read_date: cja::jiff::civil::Date,
    has_cover: bool,
}

struct FaveBook {
    title: String,
    author: String,
    read_count: i64,
}

struct FaveAuthor {
    author: String,
    book_count: i64,
}

#[derive(Deserialize)]
struct RereadInput {
    book_id: uuid::Uuid,
}

#[derive(Deserialize)]
struct DeleteInput {
    book_id: uuid::Uuid,
}

#[derive(Deserialize)]
struct MergeInput {
    source_book_id: uuid::Uuid,
}

#[derive(Deserialize)]
struct UpdateIsbnInput {
    isbn: String,
    cover_url: Option<String>,
}

#[derive(Deserialize)]
struct EditBookInput {
    title: String,
    author: String,
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn home() -> Redirect {
    Redirect::to("/log")
}

#[allow(clippy::too_many_lines)]
async fn log_form(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Markup {
    let logged = params.get("logged").is_some_and(|v| v == "true");

    let total_reads: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) as "count!" FROM reads WHERE deleted_at IS NULL"#)
            .fetch_one(&state.db)
            .await
            .unwrap_or_else(|e| {
                tracing::error!("Failed: {e}");
                0
            });

    let unique_books: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(DISTINCT book_id) as "count!" FROM reads WHERE deleted_at IS NULL"#
    )
    .fetch_one(&state.db)
    .await
    .unwrap_or_else(|e| {
        tracing::error!("Failed: {e}");
        0
    });

    let recent = sqlx::query_as!(
        ReadEntry,
        r#"SELECT b.book_id, b.title, b.author, r.read_date,
               (b.cover_image IS NOT NULL OR b.cover_url IS NOT NULL) as "has_cover!"
           FROM reads r JOIN books b ON b.book_id = r.book_id
           WHERE r.deleted_at IS NULL
           ORDER BY r.created_at DESC LIMIT 3"#
    )
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    let content = html! {
        @if logged {
            div class="toast fixed bottom-4 left-1/2 -translate-x-1/2 bg-accent-green text-white px-4 py-2 rounded-xl shadow-lg z-50" {
                "Book logged! 📖"
            }
        }

        // Fuzzy search bar — primary way to find and re-log existing books
        div id="search-area" class="mb-4" {
            div class="bg-white rounded-2xl border border-card-border p-4 shadow-sm" {
                div class="flex items-center gap-2 mb-2" {
                    h2 class="font-heading text-xl font-bold flex-1" { "Find a Book" }
                    button type="button" id="scan-btn"
                        class="text-2xl hover:scale-110 transition-transform haptic-medium" { "📷" }
                }
                input type="text" id="search-input" autocomplete="off"
                    placeholder="Search by title or author..."
                    class="w-full bg-accent-bg-orange rounded-xl px-4 py-3 border-none focus:ring-2 focus:ring-accent-orange focus:outline-none";
            }
            div id="search-results" class="hidden mt-2 bg-white rounded-2xl border border-card-border p-2 shadow-sm space-y-1 max-h-80 overflow-y-auto" {}
        }

        div id="log-form-card" class="bg-white rounded-2xl border border-card-border p-6 shadow-sm" {
            h2 class="font-heading text-xl font-bold mb-4" { "Or Log a New Book" }
            form method="post" action="/log" class="space-y-4" {
                div {
                    label for="title" class="block text-xs font-bold text-subtext uppercase tracking-wide mb-1" { "TITLE" }
                    input type="text" name="title" id="title" required
                        placeholder="e.g., Goodnight Moon"
                        class="w-full bg-accent-bg-orange rounded-xl px-4 py-3 border-none focus:ring-2 focus:ring-accent-orange focus:outline-none";
                }
                div {
                    label for="author" class="block text-xs font-bold text-subtext uppercase tracking-wide mb-1" { "AUTHOR" }
                    input type="text" name="author" id="author"
                        placeholder="e.g., Margaret Wise Brown"
                        class="w-full bg-accent-bg-orange rounded-xl px-4 py-3 border-none focus:ring-2 focus:ring-accent-orange focus:outline-none";
                }
                p class="text-accent-orange text-sm" { "Already logged this one? It'll count as a re-read!" }
                input type="hidden" name="isbn" id="isbn" value="";
                input type="hidden" name="cover_url" id="cover_url" value="";
                button type="submit"
                    class="bg-gradient-to-r from-accent-orange to-accent-red text-white font-bold py-3 px-6 rounded-xl shadow-lg hover:shadow-xl transition active:scale-95 w-full haptic-heavy" {
                    "Log Book #" (total_reads + 1)
                }
            }
        }

        @if !recent.is_empty() {
            div class="mt-6" {
                h3 class="font-heading text-lg font-bold mb-3" { "Recently Added" }
                div class="space-y-2" {
                    @for (i, entry) in recent.iter().enumerate() {
                        @let colors = ["red", "orange", "yellow", "green", "blue", "purple", "pink", "teal"];
                        @let color = colors[i % colors.len()];
                        div class="bg-white rounded-xl border border-card-border p-3 flex items-center gap-3 haptic-light" {
                            @if entry.has_cover {
                                a href=(format!("/books/{}", entry.book_id)) {
                                    img src=(state.cover_url(entry.book_id, 256)) alt=(entry.title) class="w-8 h-12 object-cover rounded shrink-0" loading="lazy";
                                }
                            } @else {
                                a href=(format!("/books/{}", entry.book_id)) {
                                    span class=(format!("bg-accent-{color} text-white rounded-full w-8 h-8 flex items-center justify-center text-xs font-bold shrink-0")) {
                                        "#"
                                    }
                                }
                            }
                            a href=(format!("/books/{}", entry.book_id)) class="flex-1 min-w-0 block" {
                                div class="font-bold truncate" { (entry.title) }
                                @if !entry.author.is_empty() {
                                    div class="text-subtext text-sm truncate" { "by " (entry.author) }
                                }
                            }
                            form method="post" action="/log/reread" {
                                input type="hidden" name="book_id" value=(entry.book_id);
                                button type="submit" class="text-accent-orange text-sm font-bold hover:underline shrink-0 haptic-medium" { "Re-read" }
                            }
                        }
                    }
                }
            }
        }

        div id="scanner-modal" class="hidden fixed inset-0 bg-black/80 z-50 flex items-center justify-center p-4" {
            div class="bg-white rounded-2xl p-6 max-w-md w-full" {
                div class="flex justify-between items-center mb-4" {
                    h2 class="font-heading text-xl font-bold" { "Scan ISBN Barcode" }
                    button type="button" id="scan-close"
                        class="text-subtext hover:text-ink text-2xl font-bold" { "\u{00d7}" }
                }
                div id="scanner-container" class="w-full" style="min-height:300px" {}
                p id="scan-status" class="text-sm text-subtext mt-3 text-center" {
                    "Point your camera at the book's barcode"
                }
            }
        }
        script { (PreEscaped(include_str!("../ts/dist/scanner.js"))) }
        script { (PreEscaped(include_str!("../ts/dist/search.js"))) }
    };
    layout("Log a Read", "add", &content, total_reads, unique_books)
}

async fn log_read(State(state): State<AppState>, Form(input): Form<LogReadInput>) -> Redirect {
    let title = input.title.trim().to_string();
    let author = input.author.trim().to_string();

    if title.is_empty() {
        return Redirect::to("/log");
    }

    let isbn = input
        .isbn
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cover_url = input
        .cover_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // ISBN is the authoritative book identifier when present.
    // Check for an existing book by ISBN first to avoid unique constraint violations
    // when the user edits the title after scanning (title no longer matches, but ISBN does).
    let existing_by_isbn = if let Some(isbn_val) = isbn {
        sqlx::query_scalar!(r#"SELECT book_id FROM books WHERE isbn = $1"#, isbn_val)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let book = if let Some(book_id) = existing_by_isbn {
        // Book found by ISBN — update title/author/cover (user may have corrected them)
        // Preserve existing author if the new value is empty (API may not return one)
        sqlx::query_scalar!(
            r#"UPDATE books SET title = $1,
                   author = COALESCE(NULLIF($2, ''), author),
                   cover_url = COALESCE($3, cover_url)
               WHERE book_id = $4 RETURNING book_id"#,
            title,
            author,
            cover_url,
            book_id
        )
        .fetch_one(&state.db)
        .await
    } else {
        // No ISBN match — upsert by title (handles books without ISBNs)
        // Preserve existing author on conflict if the new value is empty
        sqlx::query_scalar!(
            r#"INSERT INTO books (title, author, isbn, cover_url)
               VALUES ($1, $2, $3, $4)
               ON CONFLICT ((LOWER(title))) DO UPDATE
                 SET isbn = COALESCE(EXCLUDED.isbn, books.isbn),
                     author = COALESCE(NULLIF(EXCLUDED.author, ''), books.author),
                     cover_url = COALESCE(EXCLUDED.cover_url, books.cover_url)
               RETURNING book_id"#,
            title,
            author,
            isbn,
            cover_url,
        )
        .fetch_one(&state.db)
        .await
    };

    match book {
        Ok(book_id) => {
            if let Err(e) = sqlx::query!("INSERT INTO reads (book_id) VALUES ($1)", book_id)
                .execute(&state.db)
                .await
            {
                tracing::error!("Failed to insert read: {e}");
                return Redirect::to("/log");
            }
            Redirect::to("/log?logged=true")
        }
        Err(e) => {
            tracing::error!("Failed to upsert book: {e}");
            Redirect::to("/log")
        }
    }
}

async fn log_reread(State(state): State<AppState>, Form(input): Form<RereadInput>) -> Redirect {
    if let Err(e) = sqlx::query!("INSERT INTO reads (book_id) VALUES ($1)", input.book_id)
        .execute(&state.db)
        .await
    {
        tracing::error!("Failed to insert re-read: {e}");
    }
    Redirect::to("/log?logged=true")
}

#[allow(clippy::too_many_lines, clippy::cast_possible_wrap)]
async fn library(State(state): State<AppState>, Query(params): Query<LibraryParams>) -> Markup {
    let page = params.page.unwrap_or(0);
    let offset = i64::from(page) * 50;
    let search = params.q.clone();

    let sort_recent = params.sort.as_deref() == Some("recent");

    let rows = if sort_recent {
        sqlx::query_as!(
            LibraryEntry,
            r#"SELECT b.book_id, b.title, b.author,
                   COUNT(r.read_id) as "read_count!",
                   MAX(r.read_date) as "last_read_date!",
                   BOOL_OR(b.cover_image IS NOT NULL OR b.cover_url IS NOT NULL) as "has_cover!"
               FROM books b
               JOIN reads r ON r.book_id = b.book_id
               WHERE r.deleted_at IS NULL
                 AND ($1::TEXT IS NULL OR b.title ILIKE '%' || $1 || '%' OR b.author ILIKE '%' || $1 || '%')
               GROUP BY b.book_id, b.title, b.author
               ORDER BY MAX(r.read_date) DESC, MAX(r.created_at) DESC
               LIMIT 50 OFFSET $2"#,
            search.as_deref(),
            offset
        )
        .fetch_all(&state.db)
        .await
    } else {
        sqlx::query_as!(
            LibraryEntry,
            r#"SELECT b.book_id, b.title, b.author,
                   COUNT(r.read_id) as "read_count!",
                   MAX(r.read_date) as "last_read_date!",
                   BOOL_OR(b.cover_image IS NOT NULL OR b.cover_url IS NOT NULL) as "has_cover!"
               FROM books b
               JOIN reads r ON r.book_id = b.book_id
               WHERE r.deleted_at IS NULL
                 AND ($1::TEXT IS NULL OR b.title ILIKE '%' || $1 || '%' OR b.author ILIKE '%' || $1 || '%')
               GROUP BY b.book_id, b.title, b.author
               ORDER BY LOWER(b.title) ASC
               LIMIT 50 OFFSET $2"#,
            search.as_deref(),
            offset
        )
        .fetch_all(&state.db)
        .await
    }
    .unwrap_or_else(|e| {
        tracing::error!("Failed to fetch library: {e}");
        Vec::new()
    });

    let total_reads: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) as "count!" FROM reads WHERE deleted_at IS NULL"#)
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);

    let unique_books: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(DISTINCT book_id) as "count!" FROM reads WHERE deleted_at IS NULL"#
    )
    .fetch_one(&state.db)
    .await
    .unwrap_or(0);

    let has_next = rows.len() == 50;
    let has_prev = page > 0;
    let colors = [
        "red", "orange", "yellow", "green", "blue", "purple", "pink", "teal",
    ];

    let content = html! {
        @if params.reread.is_some() {
            div class="toast fixed bottom-4 left-1/2 -translate-x-1/2 bg-accent-green text-white px-4 py-2 rounded-xl shadow-lg z-50" {
                "Re-read logged! 📖"
            }
        }
        @if params.deleted.is_some() {
            div class="toast fixed bottom-4 left-1/2 -translate-x-1/2 bg-accent-red text-white px-4 py-2 rounded-xl shadow-lg z-50" {
                "Book removed from library"
            }
        }

        form method="get" action="/library" class="mb-4" {
            input type="text" name="q" value=(params.q.as_deref().unwrap_or(""))
                placeholder="🔍 Search books..."
                class="w-full bg-white rounded-xl border border-card-border px-4 py-3 focus:ring-2 focus:ring-accent-orange focus:outline-none";
            @if sort_recent {
                input type="hidden" name="sort" value="recent";
            }
        }

        div class="flex justify-end mb-3" {
            @let q_param = params.q.as_deref().map_or(String::new(), |q| format!("&q={}", urlencoding::encode(q)));
            @if sort_recent {
                a href=(format!("/library?sort=alpha{q_param}")) class="text-sm text-accent-orange font-bold haptic-light" { "Sort: Recent ▼" }
            } @else {
                a href=(format!("/library?sort=recent{q_param}")) class="text-sm text-accent-orange font-bold haptic-light" { "Sort: A→Z ▼" }
            }
        }

        @if rows.is_empty() {
            div class="text-center text-subtext py-12" {
                "No books yet — go log some! 📚"
            }
        } @else {
            div class="space-y-3" {
                @for (i, row) in rows.iter().enumerate() {
                    @let color = colors[i % colors.len()];
                    div class="bg-white rounded-xl border border-card-border p-4 haptic-light" {
                        div class="flex items-start gap-3" {
                            @if row.has_cover {
                                img src=(state.cover_url(row.book_id, 320)) alt=(row.title) class="w-10 h-14 object-cover rounded shrink-0 mt-0.5" loading="lazy";
                            } @else {
                                span class=(format!("bg-accent-{color} text-white rounded-full w-8 h-8 flex items-center justify-center text-xs font-bold shrink-0 mt-0.5")) {
                                    "#" (offset + i as i64 + 1)
                                }
                            }
                            a href=(format!("/books/{}", row.book_id)) class="flex-1 min-w-0 block" {
                                div class="flex items-center gap-2" {
                                    span class="font-bold line-clamp-2" { (row.title) }
                                    @if row.read_count > 1 {
                                        span class="bg-accent-bg-purple text-accent-purple rounded-full px-2 py-0.5 text-xs font-bold shrink-0" {
                                            "×" (row.read_count)
                                        }
                                    }
                                }
                                @if !row.author.is_empty() {
                                    div class="text-subtext text-sm" { "by " (row.author) }
                                }
                                div class="text-subtext text-xs mt-1" { "Last read: " (row.last_read_date) }
                            }
                            div class="flex items-center gap-2 shrink-0" {
                                form method="post" action="/library/reread" {
                                    input type="hidden" name="book_id" value=(row.book_id);
                                    button type="submit" class="text-accent-orange text-sm font-bold hover:underline haptic-medium" { "Re-read" }
                                }
                            }
                        }
                    }
                }
            }
        }

        div class="flex justify-between mt-6" {
            @let extra = {
                use std::fmt::Write;
                let mut s = String::new();
                if let Some(q) = params.q.as_deref() { let _ = write!(s, "&q={}", urlencoding::encode(q)); }
                if sort_recent { s.push_str("&sort=recent"); }
                s
            };
            @if has_prev {
                a href=(format!("/library?page={}{}", page - 1, extra)) class="text-accent-orange font-bold haptic-light" { "← Previous" }
            } @else {
                span {}
            }
            @if has_next {
                a href=(format!("/library?page={}{}", page + 1, extra)) class="text-accent-orange font-bold haptic-light" { "Next →" }
            }
        }
    };
    layout(
        "Amelia's Library",
        "library",
        &content,
        total_reads,
        unique_books,
    )
}

async fn library_reread(State(state): State<AppState>, Form(input): Form<RereadInput>) -> Redirect {
    if let Err(e) = sqlx::query!("INSERT INTO reads (book_id) VALUES ($1)", input.book_id)
        .execute(&state.db)
        .await
    {
        tracing::error!("Failed to insert re-read: {e}");
    }
    Redirect::to("/library?reread=true")
}

async fn library_delete(State(state): State<AppState>, Form(input): Form<DeleteInput>) -> Redirect {
    if let Err(e) = sqlx::query!(
        "UPDATE reads SET deleted_at = NOW() WHERE book_id = $1 AND deleted_at IS NULL",
        input.book_id
    )
    .execute(&state.db)
    .await
    {
        tracing::error!("Failed to soft-delete reads: {e}");
    }
    Redirect::to("/library?deleted=true")
}

#[allow(clippy::too_many_lines)]
async fn history(State(state): State<AppState>, Query(params): Query<HistoryParams>) -> Markup {
    let page = params.page.unwrap_or(0);
    let per_page: i64 = 50;
    let offset = i64::from(page) * per_page;

    let rows = sqlx::query_as!(
        ReadEntry,
        r#"SELECT b.book_id, b.title, b.author, r.read_date,
               (b.cover_image IS NOT NULL OR b.cover_url IS NOT NULL) as "has_cover!"
           FROM reads r
           JOIN books b ON b.book_id = r.book_id
           WHERE r.deleted_at IS NULL
           ORDER BY r.read_date DESC, r.created_at DESC
           LIMIT $1 OFFSET $2"#,
        per_page,
        offset
    )
    .fetch_all(&state.db)
    .await
    .unwrap_or_else(|e| {
        tracing::error!("Failed to fetch history: {e}");
        Vec::new()
    });

    let total_reads: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) as "count!" FROM reads WHERE deleted_at IS NULL"#)
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);

    let unique_books: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(DISTINCT book_id) as "count!" FROM reads WHERE deleted_at IS NULL"#
    )
    .fetch_one(&state.db)
    .await
    .unwrap_or(0);

    let has_next = i64::try_from(rows.len()).unwrap_or(0) == per_page;
    let has_prev = page > 0;
    let colors = [
        "red", "orange", "yellow", "green", "blue", "purple", "pink", "teal",
    ];

    // Group reads by date for visual clarity, tracking a global index for colors
    let mut grouped: Vec<(cja::jiff::civil::Date, Vec<(usize, &ReadEntry)>)> = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if let Some(last) = grouped.last_mut()
            && last.0 == row.read_date
        {
            last.1.push((i, row));
            continue;
        }
        grouped.push((row.read_date, vec![(i, row)]));
    }

    let content = html! {
        @if rows.is_empty() {
            div class="text-center text-subtext py-12" {
                "No reads yet — go log some! 📚"
            }
        } @else {
            div class="space-y-2" {
                @for (date, reads) in &grouped {
                    div class="text-subtext text-sm font-bold mt-4 first:mt-0" {
                        (date.strftime("%A, %B %-d, %Y"))
                    }
                    @for (i, row) in reads {
                        @let color = colors[i % colors.len()];
                        div class="bg-white rounded-xl border border-card-border p-4 haptic-light" {
                            a href=(format!("/books/{}", row.book_id)) class="flex items-center gap-3" {
                                @if row.has_cover {
                                    img src=(state.cover_url(row.book_id, 320)) alt=(row.title) class="w-10 h-14 object-cover rounded shrink-0" loading="lazy";
                                } @else {
                                    span class=(format!("bg-accent-{color} text-white rounded-full w-8 h-8 flex items-center justify-center text-xs font-bold shrink-0")) {
                                        "📖"
                                    }
                                }
                                div class="flex-1 min-w-0" {
                                    div class="font-bold line-clamp-1" { (row.title) }
                                    @if !row.author.is_empty() {
                                        div class="text-subtext text-sm" { "by " (row.author) }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        div class="flex justify-between mt-6" {
            @if has_prev {
                a href=(format!("/history?page={}", page - 1)) class="text-accent-orange font-bold haptic-light" { "← Newer" }
            } @else {
                span {}
            }
            @if has_next {
                a href=(format!("/history?page={}", page + 1)) class="text-accent-orange font-bold haptic-light" { "Older →" }
            }
        }
    };

    layout(
        "Reading History",
        "history",
        &content,
        total_reads,
        unique_books,
    )
}

#[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
async fn progress(State(state): State<AppState>, Query(params): Query<ProgressParams>) -> Markup {
    let total_reads: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) as "count!" FROM reads WHERE deleted_at IS NULL"#)
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);

    let unique_books: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(DISTINCT book_id) as "count!" FROM reads WHERE deleted_at IS NULL"#
    )
    .fetch_one(&state.db)
    .await
    .unwrap_or(0);

    // Default to total reads; once milestone hit, default to unique books
    let milestone_reached = total_reads >= 1000;
    let show_reads = match params.mode.as_deref() {
        Some("reads") => true,
        Some("books") => false,
        _ => !milestone_reached,
    };

    let progress_count = if show_reads {
        total_reads
    } else {
        unique_books
    };
    let progress_label = if show_reads {
        "total reads"
    } else {
        "unique books"
    };
    let percentage = std::cmp::min((progress_count * 100) / 1000, 100);
    let (days_left, total_days, days_elapsed) = kindergarten_days(utc_today());
    let timeline_pct = (days_elapsed as f64 / total_days as f64 * 100.0).min(100.0);
    let remaining = (1000 - progress_count).max(0);
    let months_left = days_left as f64 / 30.44;
    let per_month = if months_left > 0.0 {
        remaining as f64 / months_left
    } else {
        0.0
    };
    let per_week = if days_left > 0 {
        remaining as f64 / (days_left as f64 / 7.0)
    } else {
        0.0
    };

    let milestones: [(i64, &str, &str); 5] = [
        (100, "🌟", "red"),
        (250, "🔥", "orange"),
        (500, "🚀", "yellow"),
        (750, "💎", "blue"),
        (1000, "🏆", "purple"),
    ];

    let active_tab = "bg-ink text-white";
    let inactive_tab = "bg-white text-subtext hover:bg-gray-50";

    let content = html! {
        div class="flex justify-center mb-6" {
            div class="inline-flex rounded-full border border-card-border overflow-hidden text-sm font-bold" {
                a href="/progress?mode=books"
                    class=(format!("haptic-medium px-4 py-2 transition-colors {}", if show_reads { inactive_tab } else { active_tab })) {
                    "Unique Books"
                }
                a href="/progress?mode=reads"
                    class=(format!("haptic-medium px-4 py-2 transition-colors {}", if show_reads { active_tab } else { inactive_tab })) {
                    "Total Reads"
                }
            }
        }

        div class="text-center mb-6" {
            div class="font-heading text-6xl font-extrabold text-accent-green" {
                (percentage) "%"
            }
            div class="text-subtext text-sm mt-1" {
                (progress_count) " of 1,000 " (progress_label)
            }
        }

        div class="bg-white rounded-2xl border border-card-border p-6 shadow-sm mb-6" {
            h3 class="font-heading text-lg font-bold mb-3" { "Countdown to Kindergarten" }
            div class="bg-accent-bg-blue rounded-full h-4 relative overflow-hidden" {
                div class="h-full rounded-full" style=(format!("width: {timeline_pct:.1}%; background: linear-gradient(to right, #FF6B6B, #FFa040, #FFD036, #5CD08E, #50B4F0, #A882F0)")) {}
                div class="absolute top-1/2 -translate-y-1/2 -translate-x-1/2 text-sm" style=(format!("left: {timeline_pct:.1}%")) { "📖" }
            }
            div class="flex justify-between mt-2 text-xs text-subtext" {
                span { "Jan 2025" }
                span { "Sep 2030" }
            }
        }

        div class="grid grid-cols-3 gap-3 mb-6" {
            div class="bg-white rounded-xl border border-card-border p-4 text-center" {
                div class="font-heading text-2xl font-bold text-accent-blue" { (days_left) }
                div class="text-xs text-subtext" { "Days Left" }
            }
            div class="bg-white rounded-xl border border-card-border p-4 text-center" {
                div class="font-heading text-2xl font-bold text-accent-orange" { (format!("{per_month:.1}")) }
                div class="text-xs text-subtext" { @if show_reads { "Reads/Month" } @else { "Books/Month" } }
            }
            div class="bg-white rounded-xl border border-card-border p-4 text-center" {
                div class="font-heading text-2xl font-bold text-accent-purple" { (format!("{per_week:.1}")) }
                div class="text-xs text-subtext" { @if show_reads { "Reads/Week" } @else { "Books/Week" } }
            }
        }

        div class="flex flex-wrap justify-center gap-3 mb-6" {
            @for (threshold, emoji, color) in &milestones {
                @let earned = progress_count >= *threshold;
                @let opacity = if earned { "" } else { " opacity-30" };
                div class=(format!("bg-accent-bg-{color} rounded-xl px-4 py-2 text-center{opacity}")) {
                    div class="text-2xl" { (*emoji) }
                    div class="text-xs font-bold text-ink" { (threshold) }
                }
            }
        }

        div class="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-5 gap-4 mt-6" {
            @for i in 0..10usize {
                (checkbox_grid(i, progress_count))
            }
        }
    };
    layout("Progress", "progress", &content, total_reads, unique_books)
}

#[allow(clippy::cast_possible_wrap)]
fn checkbox_grid(block_index: usize, unique_books: i64) -> Markup {
    let start = (block_index * 100) as i64;
    let filled = std::cmp::min((unique_books - start).max(0), 100);
    let is_complete = filled >= 100;
    let colors = [
        "red", "orange", "yellow", "green", "blue", "purple", "pink", "teal",
    ];
    let color = colors[block_index % colors.len()];

    let container_class = if is_complete {
        format!("rounded-xl p-3 border-2 border-accent-{color} bg-accent-bg-{color}")
    } else {
        "rounded-xl p-3 border-2 border-dashed border-card-border bg-white".to_string()
    };

    html! {
        div class=(container_class) {
            div class="flex justify-between items-center mb-2" {
                span class="text-xs font-bold text-subtext" {
                    (start + 1) "-" (start + 100)
                }
                @if is_complete { span { "⭐" } }
            }
            div class="grid grid-cols-10 gap-0.5" {
                @for i in 0..100i64 {
                    @let cell_class = if i < filled {
                        format!("w-full aspect-square rounded-sm bg-accent-{color}")
                    } else {
                        "w-full aspect-square rounded-sm bg-gray-100".to_string()
                    };
                    div class=(cell_class) {}
                }
            }
        }
    }
}

#[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
async fn stats(State(state): State<AppState>) -> Markup {
    let total_reads: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) as "count!" FROM reads WHERE deleted_at IS NULL"#)
            .fetch_one(&state.db)
            .await
            .unwrap_or_else(|e| {
                tracing::error!("Failed to fetch total reads: {e}");
                0
            });

    let unique_books: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(DISTINCT book_id) as "count!" FROM reads WHERE deleted_at IS NULL"#
    )
    .fetch_one(&state.db)
    .await
    .unwrap_or_else(|e| {
        tracing::error!("Failed to fetch unique books: {e}");
        0
    });

    let reads_this_week: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) as "count!" FROM reads WHERE read_date >= CURRENT_DATE - INTERVAL '7 days' AND deleted_at IS NULL"#
    )
    .fetch_one(&state.db)
    .await
    .unwrap_or_else(|e| {
        tracing::error!("Failed to fetch reads this week: {e}");
        0
    });

    let fave_book = sqlx::query_as!(
        FaveBook,
        r#"SELECT b.title, b.author, COUNT(r.read_id) as "read_count!"
           FROM reads r JOIN books b ON b.book_id = r.book_id
           WHERE r.deleted_at IS NULL
           GROUP BY b.book_id, b.title, b.author
           ORDER BY COUNT(r.read_id) DESC, MAX(r.read_date) DESC
           LIMIT 1"#
    )
    .fetch_optional(&state.db)
    .await
    .unwrap_or(None);

    let fave_author = sqlx::query_as!(
        FaveAuthor,
        r#"SELECT b.author, COUNT(DISTINCT b.book_id) as "book_count!"
           FROM reads r JOIN books b ON b.book_id = r.book_id
           WHERE r.deleted_at IS NULL AND b.author != ''
           GROUP BY b.author
           ORDER BY COUNT(DISTINCT b.book_id) DESC
           LIMIT 1"#
    )
    .fetch_optional(&state.db)
    .await
    .unwrap_or(None);

    let reads_per_day = reads_this_week as f64 / 7.0;
    let total_rereads = (total_reads - unique_books).max(0);
    // Pre-milestone: track total reads; post-milestone: track unique books
    let tracking_count = if total_reads >= 1000 {
        unique_books
    } else {
        total_reads
    };
    let milestones: [(i64, &str); 5] = [
        (100, "🌟"),
        (250, "🔥"),
        (500, "🚀"),
        (750, "💎"),
        (1000, "🏆"),
    ];
    let milestones_reached = milestones
        .iter()
        .filter(|(n, _)| tracking_count >= *n)
        .count();
    let (days_left, _, _) = kindergarten_days(utc_today());
    let books_remaining = (1000 - tracking_count).max(0);
    let months_left = days_left as f64 / 30.44;
    let books_per_month_needed = if months_left > 0.0 {
        books_remaining as f64 / months_left
    } else {
        0.0
    };

    let content = html! {
        div class="text-center mb-8" {
            div class="font-heading text-7xl font-extrabold" style="background: linear-gradient(to right, #FF6B6B, #FFD036, #A882F0); -webkit-background-clip: text; -webkit-text-fill-color: transparent; background-clip: text;" {
                (total_reads)
            }
            div class="text-subtext text-sm mt-1" { "Total Reads" }
        }

        div class="grid grid-cols-2 gap-4 mb-6" {
            div class="bg-white rounded-2xl border border-card-border p-6 text-center" {
                div class="font-heading text-3xl font-bold text-accent-blue" { (reads_this_week) }
                div class="text-subtext text-sm mt-1" { "This Week" }
            }
            div class="bg-white rounded-2xl border border-card-border p-6 text-center" {
                div class="font-heading text-3xl font-bold text-accent-orange" { (format!("{reads_per_day:.1}")) }
                div class="text-subtext text-sm mt-1" { "Per Day" }
            }
        }

        div class="bg-white rounded-2xl border border-card-border p-6 mb-4" {
            h3 class="font-heading text-lg font-bold mb-2" { "Amelia's Fave ❤️" }
            @if let Some(fave) = &fave_book {
                div class="font-bold" { (fave.title) }
                @if !fave.author.is_empty() {
                    div class="text-subtext text-sm" { "by " (fave.author) }
                }
                div class="text-subtext text-sm" { "❤️ Read " (fave.read_count) " times" }
            } @else {
                div class="text-subtext" { "Start reading to find a favorite!" }
            }
        }

        div class="bg-white rounded-2xl border border-card-border p-6 mb-4" {
            h3 class="font-heading text-lg font-bold mb-2" { "Favorite Author 📝" }
            @if let Some(author) = &fave_author {
                div class="font-bold" { (author.author) }
                div class="text-subtext text-sm" { (author.book_count) " books" }
            } @else {
                div class="text-subtext" { "No authors yet" }
            }
        }

        div class="grid grid-cols-2 gap-4 mb-6" {
            div class="bg-white rounded-2xl border border-card-border p-6 text-center" {
                div class="font-heading text-2xl font-bold text-accent-purple" {
                    (milestones_reached) "/5"
                }
                div class="text-subtext text-sm mt-1" { "Milestones" }
                div class="text-lg mt-1" {
                    @for (n, emoji) in &milestones {
                        @let opacity = if tracking_count >= *n { "" } else { " opacity-30" };
                        span class=(format!("inline-block{opacity}")) { (*emoji) }
                    }
                }
            }
            div class="bg-white rounded-2xl border border-card-border p-6 text-center" {
                div class="font-heading text-2xl font-bold text-accent-teal" { (total_rereads) }
                div class="text-subtext text-sm mt-1" { "Re-reads" }
            }
        }

        div class={
            @let (bg, border) = if days_left == 0 && tracking_count >= 1000 {
                ("bg-accent-bg-green", "border-accent-green")
            } else if days_left == 0 {
                ("bg-accent-bg-red", "border-accent-red")
            } else if books_per_month_needed < 15.0 {
                ("bg-accent-bg-green", "border-accent-green")
            } else if books_per_month_needed < 25.0 {
                ("bg-accent-bg-yellow", "border-accent-yellow")
            } else {
                ("bg-accent-bg-red", "border-accent-red")
            };
            (format!("{bg} rounded-2xl border {border} p-6 text-center"))
        } {
            @if days_left == 0 && tracking_count >= 1000 {
                div class="font-heading text-xl font-bold" { "Goal reached! 🏆" }
            } @else if days_left == 0 {
                div class="font-heading text-xl font-bold" { "Goal period ended" }
            } @else if books_per_month_needed < 15.0 {
                div class="font-heading text-xl font-bold" { "On track! 🎉" }
                div class="text-subtext text-sm mt-1" { (format!("{books_per_month_needed:.1}")) " books/month needed" }
            } @else if books_per_month_needed < 25.0 {
                div class="font-heading text-xl font-bold" { "Keep it up! 📚" }
                div class="text-subtext text-sm mt-1" { (format!("{books_per_month_needed:.1}")) " books/month needed" }
            } @else {
                div class="font-heading text-xl font-bold" { "Time to read more! 🏃" }
                div class="text-subtext text-sm mt-1" { (format!("{books_per_month_needed:.1}")) " books/month needed" }
            }
        }
    };
    layout("Stats", "stats", &content, total_reads, unique_books)
}

// ---------------------------------------------------------------------------
// Book detail
// ---------------------------------------------------------------------------

#[allow(dead_code)]
struct BookInfo {
    title: String,
    author: String,
    isbn: Option<String>,
    cover_url: Option<String>,
    has_cover: bool,
}

struct BookReadDate {
    read_date: cja::jiff::civil::Date,
}

#[allow(clippy::too_many_lines)]
async fn book_detail(State(state): State<AppState>, Path(book_id): Path<uuid::Uuid>) -> Markup {
    let book = sqlx::query_as!(
        BookInfo,
        r#"SELECT title, author, isbn, cover_url,
               (cover_image IS NOT NULL OR cover_url IS NOT NULL) as "has_cover!"
           FROM books WHERE book_id = $1"#,
        book_id
    )
    .fetch_optional(&state.db)
    .await
    .unwrap_or_else(|e| {
        tracing::error!("Failed to fetch book: {e}");
        None
    });

    let total_reads: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) as "count!" FROM reads WHERE deleted_at IS NULL"#)
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);

    let unique_books: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(DISTINCT book_id) as "count!" FROM reads WHERE deleted_at IS NULL"#
    )
    .fetch_one(&state.db)
    .await
    .unwrap_or(0);

    let Some(book) = book else {
        let content = html! {
            div class="text-center py-12" {
                div class="text-4xl mb-4" { "📖" }
                h1 class="font-heading text-2xl font-bold mb-2" { "Book Not Found" }
                p class="text-subtext mb-4" { "This book doesn't exist in the library." }
                a href="/library" class="text-accent-orange font-bold hover:underline" { "← Back to Library" }
            }
        };
        return layout("Not Found", "library", &content, total_reads, unique_books);
    };

    let reads = sqlx::query_as!(
        BookReadDate,
        r#"SELECT read_date FROM reads
           WHERE book_id = $1 AND deleted_at IS NULL
           ORDER BY read_date DESC, created_at DESC"#,
        book_id
    )
    .fetch_all(&state.db)
    .await
    .unwrap_or_else(|e| {
        tracing::error!("Failed to fetch reads for book: {e}");
        Vec::new()
    });

    let read_count = reads.len();
    let first_read = reads.last().map(|r| r.read_date);
    let last_read = reads.first().map(|r| r.read_date);

    let content = html! {
        a href="/library" class="text-accent-orange font-bold text-sm hover:underline inline-block mb-4" {
            "← Back to Library"
        }

        div class="bg-white rounded-2xl border border-card-border p-6 shadow-sm mb-6" {
            div class="flex gap-4" {
                // Book cover
                div class="shrink-0" {
                    @if book.has_cover {
                        img src=(state.cover_url(book_id, 512)) alt=(book.title)
                            class="w-24 h-36 object-cover rounded-xl shadow-sm" loading="lazy";
                    } @else {
                        div class="w-24 h-36 bg-accent-bg-purple rounded-xl flex items-center justify-center" {
                            span class="text-4xl" { "📖" }
                        }
                    }
                }

                // Title and author (display mode)
                div id="book-info-display" class="flex-1 min-w-0" {
                    div class="flex items-start gap-2" {
                        h1 class="font-heading text-2xl font-bold leading-tight line-clamp-3 flex-1" { (book.title) }
                        button type="button" onclick="document.getElementById('book-info-display').classList.add('hidden'); document.getElementById('book-info-edit').classList.remove('hidden');"
                            class="text-subtext hover:text-accent-orange text-sm shrink-0 mt-1" { "✏️" }
                    }
                    @if !book.author.is_empty() {
                        p class="text-subtext mt-1" { "by " (book.author) }
                    }
                    @if let Some(isbn) = &book.isbn {
                        p class="text-subtext text-xs mt-2" { "ISBN: " (isbn) }
                    }
                }
                // Title and author (edit mode)
                div id="book-info-edit" class="hidden flex-1 min-w-0" {
                    form method="post" action=(format!("/books/{}/edit", book_id)) class="space-y-2" {
                        div {
                            label class="block text-xs font-bold text-subtext uppercase tracking-wide mb-1" { "TITLE" }
                            input type="text" name="title" value=(book.title) required
                                class="w-full bg-accent-bg-orange rounded-xl px-3 py-2 text-sm border-none focus:ring-2 focus:ring-accent-orange focus:outline-none";
                        }
                        div {
                            label class="block text-xs font-bold text-subtext uppercase tracking-wide mb-1" { "AUTHOR" }
                            input type="text" name="author" value=(book.author)
                                class="w-full bg-accent-bg-orange rounded-xl px-3 py-2 text-sm border-none focus:ring-2 focus:ring-accent-orange focus:outline-none";
                        }
                        div class="flex gap-2" {
                            button type="submit"
                                class="bg-accent-orange text-white font-bold px-4 py-2 rounded-xl text-sm hover:bg-accent-red transition-colors haptic-medium" {
                                "Save"
                            }
                            button type="button" onclick="document.getElementById('book-info-edit').classList.add('hidden'); document.getElementById('book-info-display').classList.remove('hidden');"
                                class="text-subtext font-bold px-4 py-2 rounded-xl text-sm hover:text-ink transition-colors" {
                                "Cancel"
                            }
                        }
                    }
                }
            }

            // Read Again button
            form method="post" action=(format!("/books/{}/read-again", book_id)) class="mt-4" {
                button type="submit"
                    class="bg-gradient-to-r from-accent-orange to-accent-red text-white font-bold py-3 px-6 rounded-xl shadow-lg hover:shadow-xl transition active:scale-95 w-full haptic-heavy" {
                    "Read Again 📖"
                }
            }

            // Add/Update ISBN section
            @if book.isbn.is_none() {
                div class="mt-4 border-t border-card-border pt-4" {
                    div class="flex justify-between items-center mb-2" {
                        h3 class="font-bold text-sm" { "Add Cover via ISBN" }
                        button type="button" id="scan-btn"
                            class="text-xl hover:scale-110 transition-transform haptic-medium" { "📷" }
                    }
                    form method="post" action=(format!("/books/{}/update-isbn", book_id)) id="isbn-form" class="flex gap-2" {
                        input type="text" name="isbn" id="isbn" required
                            placeholder="Enter ISBN..."
                            class="flex-1 bg-accent-bg-orange rounded-xl px-3 py-2 text-sm border-none focus:ring-2 focus:ring-accent-orange focus:outline-none";
                        input type="hidden" name="cover_url" id="cover_url" value="";
                        button type="submit"
                            class="bg-accent-orange text-white font-bold px-4 py-2 rounded-xl text-sm hover:bg-accent-red transition-colors haptic-medium" {
                            "Look Up"
                        }
                    }
                }
            }

            // Upload cover photo
            div class="mt-4 border-t border-card-border pt-4" {
                div class="flex justify-between items-center" {
                    h3 class="font-bold text-sm" {
                        @if book.has_cover { "Replace Cover Photo" } @else { "Add Cover Photo" }
                    }
                }
                form method="post" action=(format!("/books/{}/upload-cover", book_id))
                    enctype="multipart/form-data" class="mt-2 space-y-2" {
                    input type="file" name="cover" accept="image/*" required
                        class="block w-full text-sm text-subtext file:mr-2 file:py-2 file:px-4 file:rounded-xl file:border-0 file:text-sm file:font-bold file:bg-accent-bg-purple file:text-accent-purple hover:file:bg-accent-bg-orange";
                    button type="submit"
                        class="w-full bg-accent-orange text-white font-bold px-4 py-2 rounded-xl text-sm hover:bg-accent-red transition-colors haptic-medium" {
                        "Upload"
                    }
                }
            }

            a href=(format!("/books/{}/merge", book_id))
                class="block text-center text-subtext text-sm mt-2 hover:text-accent-orange" {
                "Merge with another book"
            }
        }

        // Stats cards
        div class="grid grid-cols-3 gap-3 mb-6" {
            div class="bg-white rounded-xl border border-card-border p-4 text-center" {
                div class="font-heading text-2xl font-bold text-accent-purple" { (read_count) }
                div class="text-xs text-subtext" { "Times Read" }
            }
            div class="bg-white rounded-xl border border-card-border p-4 text-center" {
                @if let Some(first) = first_read {
                    div class="font-heading text-sm font-bold text-accent-green" { (first.strftime("%b %-d, %Y")) }
                } @else {
                    div class="font-heading text-sm font-bold text-subtext" { "—" }
                }
                div class="text-xs text-subtext" { "First Read" }
            }
            div class="bg-white rounded-xl border border-card-border p-4 text-center" {
                @if let Some(last) = last_read {
                    div class="font-heading text-sm font-bold text-accent-blue" { (last.strftime("%b %-d, %Y")) }
                } @else {
                    div class="font-heading text-sm font-bold text-subtext" { "—" }
                }
                div class="text-xs text-subtext" { "Last Read" }
            }
        }

        // Reading timeline
        @if !reads.is_empty() {
            div class="bg-white rounded-2xl border border-card-border p-6 shadow-sm" {
                h2 class="font-heading text-lg font-bold mb-4" { "Reading Timeline" }
                div class="space-y-3" {
                    @for (i, read) in reads.iter().enumerate() {
                        @let colors = ["red", "orange", "yellow", "green", "blue", "purple", "pink", "teal"];
                        @let color = colors[i % colors.len()];
                        div class="flex items-center gap-3" {
                            span class=(format!("bg-accent-{color} text-white rounded-full w-8 h-8 flex items-center justify-center text-xs font-bold shrink-0")) {
                                (read_count - i)
                            }
                            div class="flex-1" {
                                div class="font-bold text-sm" { (read.read_date.strftime("%B %-d, %Y")) }
                                @if i == reads.len() - 1 {
                                    span class="text-xs text-accent-green font-bold" { "First read! ⭐" }
                                } @else if i == 0 {
                                    span class="text-xs text-subtext" { "Most recent" }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Delete book
        div class="mt-8 pt-6 border-t border-card-border" {
            form method="post" action="/library/delete" onsubmit="return confirm('Remove this book from your library?')" {
                input type="hidden" name="book_id" value=(book_id);
                button type="submit"
                    class="w-full text-accent-red text-sm hover:underline" {
                    "Remove from library"
                }
            }
        }

        @if book.isbn.is_none() {
            div id="scanner-modal" class="hidden fixed inset-0 bg-black/80 z-50 flex items-center justify-center p-4" {
                div class="bg-white rounded-2xl p-6 max-w-md w-full" {
                    div class="flex justify-between items-center mb-4" {
                        h2 class="font-heading text-xl font-bold" { "Scan ISBN Barcode" }
                        button type="button" id="scan-close"
                            class="text-subtext hover:text-ink text-2xl font-bold" { "\u{00d7}" }
                    }
                    div id="scanner-container" class="w-full" style="min-height:300px" {}
                    p id="scan-status" class="text-sm text-subtext mt-3 text-center" {
                        "Point your camera at the book's barcode"
                    }
                }
            }
            script { (PreEscaped(include_str!("../ts/dist/scanner.js"))) }
        }
    };
    layout(&book.title, "library", &content, total_reads, unique_books)
}

async fn book_cover(
    State(state): State<AppState>,
    Path(book_id): Path<uuid::Uuid>,
) -> impl IntoResponse {
    let row = sqlx::query!(
        r#"SELECT cover_image, cover_image_content_type, cover_url FROM books WHERE book_id = $1"#,
        book_id
    )
    .fetch_optional(&state.db)
    .await
    .unwrap_or(None);

    let Some(row) = row else {
        return StatusCode::NOT_FOUND.into_response();
    };

    // If we have stored bytes, serve them directly
    if let Some(image_bytes) = row.cover_image {
        let content_type = row
            .cover_image_content_type
            .unwrap_or_else(|| "image/jpeg".to_string());
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, content_type),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            image_bytes,
        )
            .into_response();
    }

    // If we have a cover_url, fetch it, cache it, and serve
    let Some(cover_url) = row.cover_url else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let fetch_result = state
        .http_client
        .get(&cover_url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await;

    let response = match fetch_result {
        Ok(resp) if resp.status().is_success() => resp,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };

    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/jpeg")
        .to_string();

    if !content_type.starts_with("image/") {
        return StatusCode::NOT_FOUND.into_response();
    }

    let image_bytes = match response.bytes().await {
        Ok(bytes) => bytes.to_vec(),
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    // Best-effort cache in DB
    if let Err(e) = sqlx::query!(
        "UPDATE books SET cover_image = $1, cover_image_content_type = $2 WHERE book_id = $3",
        &image_bytes,
        &content_type,
        book_id
    )
    .execute(&state.db)
    .await
    {
        tracing::error!("Failed to cache cover image: {e}");
    }

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        image_bytes,
    )
        .into_response()
}

async fn upload_cover(
    State(state): State<AppState>,
    Path(book_id): Path<uuid::Uuid>,
    mut multipart: Multipart,
) -> Redirect {
    let redirect = Redirect::to(&format!("/books/{book_id}"));

    let mut image_data: Option<Vec<u8>> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() == Some("cover") {
            let bytes = match field.bytes().await {
                Ok(b) => b,
                Err(e) => {
                    tracing::error!("Failed to read upload: {e}");
                    return redirect;
                }
            };

            if bytes.is_empty() {
                return redirect;
            }

            image_data = Some(bytes.to_vec());
            break;
        }
    }

    let Some(raw_bytes) = image_data else {
        return redirect;
    };

    // Read EXIF orientation before decoding (EXIF is in the raw bytes)
    let orientation = exif_orientation(&raw_bytes);

    // Decode the image (handles JPEG, PNG, GIF, WebP, etc.)
    // iOS converts HEIC to JPEG when using accept="image/*", but we normalize anyway
    let img = match image::load_from_memory(&raw_bytes) {
        Ok(img) => img,
        Err(e) => {
            tracing::error!("Failed to decode uploaded image: {e}");
            return redirect;
        }
    };

    // Apply EXIF orientation so the image displays correctly
    let img = apply_orientation(img, orientation);

    // Re-encode as JPEG for consistent storage
    let mut jpeg_bytes: Vec<u8> = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut jpeg_bytes);
    if let Err(e) = img.write_to(&mut cursor, image::ImageFormat::Jpeg) {
        tracing::error!("Failed to encode image as JPEG: {e}");
        return redirect;
    }

    if let Err(e) = sqlx::query!(
        "UPDATE books SET cover_image = $1, cover_image_content_type = $2 WHERE book_id = $3",
        &jpeg_bytes,
        "image/jpeg",
        book_id
    )
    .execute(&state.db)
    .await
    {
        tracing::error!("Failed to save uploaded cover: {e}");
    }

    redirect
}

fn exif_orientation(raw_bytes: &[u8]) -> u32 {
    let reader = exif::Reader::new();
    let Ok(exif_data) = reader.read_from_container(&mut std::io::Cursor::new(raw_bytes)) else {
        return 1;
    };
    exif_data
        .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .unwrap_or(1)
}

fn apply_orientation(img: image::DynamicImage, orientation: u32) -> image::DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

async fn book_read_again(
    State(state): State<AppState>,
    Path(book_id): Path<uuid::Uuid>,
) -> Redirect {
    if let Err(e) = sqlx::query!("INSERT INTO reads (book_id) VALUES ($1)", book_id)
        .execute(&state.db)
        .await
    {
        tracing::error!("Failed to insert read: {e}");
    }
    Redirect::to(&format!("/books/{book_id}"))
}

async fn edit_book(
    State(state): State<AppState>,
    Path(book_id): Path<uuid::Uuid>,
    Form(input): Form<EditBookInput>,
) -> Redirect {
    let title = input.title.trim().to_string();
    let author = input.author.trim().to_string();

    if title.is_empty() {
        return Redirect::to(&format!("/books/{book_id}"));
    }

    if let Err(e) = sqlx::query!(
        "UPDATE books SET title = $1, author = $2 WHERE book_id = $3",
        title,
        author,
        book_id
    )
    .execute(&state.db)
    .await
    {
        tracing::error!("Failed to update book: {e}");
    }
    Redirect::to(&format!("/books/{book_id}"))
}

async fn update_book_isbn(
    State(state): State<AppState>,
    Path(book_id): Path<uuid::Uuid>,
    Form(input): Form<UpdateIsbnInput>,
) -> Redirect {
    let isbn = input.isbn.trim().replace('-', "");
    if isbn.is_empty() {
        return Redirect::to(&format!("/books/{book_id}"));
    }

    // Use cover_url from form (scanner provides it), or look it up server-side
    let cover_url = match input
        .cover_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(url) => Some(url.to_string()),
        None => {
            // Look up cover from ISBN APIs
            if let Some(result) = lookup_open_library(&state.http_client, &isbn).await {
                result.cover_url
            } else if let Some(result) = lookup_google_books(&state.http_client, &isbn).await {
                result.cover_url
            } else {
                None
            }
        }
    };

    if let Err(e) = sqlx::query!(
        "UPDATE books SET isbn = $1, cover_url = COALESCE($2, cover_url) WHERE book_id = $3",
        isbn,
        cover_url.as_deref(),
        book_id
    )
    .execute(&state.db)
    .await
    {
        tracing::error!("Failed to update book ISBN: {e}");
    }
    Redirect::to(&format!("/books/{book_id}"))
}

// ---------------------------------------------------------------------------
// Merge books
// ---------------------------------------------------------------------------

#[allow(dead_code)]
struct MergeCandidate {
    book_id: uuid::Uuid,
    title: String,
    author: String,
    read_count: i64,
}

#[allow(clippy::too_many_lines)]
async fn merge_form(State(state): State<AppState>, Path(book_id): Path<uuid::Uuid>) -> Markup {
    let book = sqlx::query_as!(
        BookInfo,
        r#"SELECT title, author, isbn, cover_url,
               (cover_image IS NOT NULL OR cover_url IS NOT NULL) as "has_cover!"
           FROM books WHERE book_id = $1"#,
        book_id
    )
    .fetch_optional(&state.db)
    .await
    .unwrap_or(None);

    let total_reads: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) as "count!" FROM reads WHERE deleted_at IS NULL"#)
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);

    let unique_books: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(DISTINCT book_id) as "count!" FROM reads WHERE deleted_at IS NULL"#
    )
    .fetch_one(&state.db)
    .await
    .unwrap_or(0);

    let Some(book) = book else {
        let content = html! {
            div class="text-center py-12" {
                h1 class="font-heading text-2xl font-bold mb-2" { "Book Not Found" }
                a href="/library" class="text-accent-orange font-bold hover:underline" { "← Back to Library" }
            }
        };
        return layout("Not Found", "library", &content, total_reads, unique_books);
    };

    let candidates = sqlx::query_as!(
        MergeCandidate,
        r#"SELECT b.book_id, b.title, b.author,
               COUNT(r.read_id) as "read_count!"
           FROM books b
           JOIN reads r ON r.book_id = b.book_id
           WHERE b.book_id != $1 AND r.deleted_at IS NULL
           GROUP BY b.book_id, b.title, b.author
           ORDER BY b.title ASC"#,
        book_id
    )
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    let content = html! {
        a href=(format!("/books/{}", book_id)) class="text-accent-orange font-bold text-sm hover:underline inline-block mb-4" {
            "← Back to " (book.title)
        }

        div class="bg-white rounded-2xl border border-card-border p-6 shadow-sm mb-6" {
            h2 class="font-heading text-xl font-bold mb-2" { "Merge Books" }
            p class="text-subtext text-sm mb-4" {
                "Merge another book's reads into " strong { (book.title) }
                ". The other book will be deleted and all its reads will be moved here."
            }

            @if candidates.is_empty() {
                p class="text-subtext text-center py-8" { "No other books to merge with." }
            } @else {
                div class="space-y-2" {
                    @for candidate in &candidates {
                        form method="post" action=(format!("/books/{}/merge", book_id))
                            onsubmit=(format!("return confirm('Merge \"{}\" into \"{}\"? This cannot be undone.')",
                                candidate.title.replace('\'', "\\'").replace('"', "&quot;"),
                                book.title.replace('\'', "\\'").replace('"', "&quot;"))) {
                            input type="hidden" name="source_book_id" value=(candidate.book_id);
                            button type="submit" class="w-full text-left bg-accent-bg-orange rounded-xl p-4 hover:bg-accent-bg-red transition-colors" {
                                div class="flex items-center justify-between" {
                                    div {
                                        div class="font-bold" { (candidate.title) }
                                        @if !candidate.author.is_empty() {
                                            div class="text-subtext text-sm" { "by " (candidate.author) }
                                        }
                                        div class="text-subtext text-xs" { (candidate.read_count) " read(s)" }
                                    }
                                    span class="text-accent-orange font-bold text-sm shrink-0" { "Merge →" }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    layout(
        "Merge Books",
        "library",
        &content,
        total_reads,
        unique_books,
    )
}

async fn merge_books(
    State(state): State<AppState>,
    Path(book_id): Path<uuid::Uuid>,
    Form(input): Form<MergeInput>,
) -> Redirect {
    // Move all reads from source book to target book
    if let Err(e) = sqlx::query!(
        "UPDATE reads SET book_id = $1 WHERE book_id = $2",
        book_id,
        input.source_book_id
    )
    .execute(&state.db)
    .await
    {
        tracing::error!("Failed to move reads during merge: {e}");
        return Redirect::to(&format!("/books/{book_id}"));
    }

    // Delete the source book
    if let Err(e) = sqlx::query!("DELETE FROM books WHERE book_id = $1", input.source_book_id)
        .execute(&state.db)
        .await
    {
        tracing::error!("Failed to delete source book during merge: {e}");
    }

    Redirect::to(&format!("/books/{book_id}"))
}

// ---------------------------------------------------------------------------
// Fuzzy Book Search
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct SearchParams {
    q: String,
}

#[derive(Serialize)]
struct SearchResult {
    book_id: uuid::Uuid,
    title: String,
    author: String,
    read_count: i64,
    has_cover: bool,
}

async fn book_search(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> axum::Json<Vec<SearchResult>> {
    let q = params.q.trim().to_string();
    if q.is_empty() {
        return axum::Json(Vec::new());
    }

    // Use pg_trgm similarity for fuzzy matching on title and author.
    // Also compare with punctuation stripped so "cats" matches "Cat's".
    // Results are ranked by best similarity score (title or author).
    let q_stripped = q.replace(|c: char| !c.is_alphanumeric() && c != ' ', "");
    let results = sqlx::query_as!(
        SearchResult,
        r#"SELECT b.book_id, b.title, b.author,
               COUNT(r.read_id) as "read_count!",
               BOOL_OR(b.cover_image IS NOT NULL OR b.cover_url IS NOT NULL) as "has_cover!"
           FROM books b
           LEFT JOIN reads r ON r.book_id = b.book_id AND r.deleted_at IS NULL
           WHERE b.title % $1 OR b.author % $1
              OR b.title ILIKE '%' || $1 || '%'
              OR b.author ILIKE '%' || $1 || '%'
              OR REGEXP_REPLACE(b.title, '[^a-zA-Z0-9 ]', '', 'g') ILIKE '%' || $2 || '%'
              OR REGEXP_REPLACE(b.author, '[^a-zA-Z0-9 ]', '', 'g') ILIKE '%' || $2 || '%'
           GROUP BY b.book_id, b.title, b.author
           ORDER BY GREATEST(similarity(b.title, $1), similarity(b.author, $1)) DESC
           LIMIT 10"#,
        q,
        q_stripped
    )
    .fetch_all(&state.db)
    .await
    .unwrap_or_else(|e| {
        tracing::error!("Fuzzy search failed: {e}");
        Vec::new()
    });

    axum::Json(results)
}

// ---------------------------------------------------------------------------
// ISBN Lookup
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct IsbnResult {
    title: String,
    author: String,
    cover_url: Option<String>,
    isbn: String,
}

async fn isbn_lookup(
    State(state): State<AppState>,
    axum::extract::Path(isbn): axum::extract::Path<String>,
) -> std::result::Result<axum::Json<IsbnResult>, axum::http::StatusCode> {
    let isbn = isbn.trim().replace('-', "");
    if !isbn.chars().all(|c| c.is_ascii_digit() || c == 'X')
        || (isbn.len() != 10 && isbn.len() != 13)
    {
        return Err(axum::http::StatusCode::BAD_REQUEST);
    }

    // Check local DB first so user edits persist across re-scans
    if let Ok(Some(book)) = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT title, author, cover_url FROM books WHERE isbn = $1",
    )
    .bind(&isbn)
    .fetch_optional(&state.db)
    .await
    {
        return Ok(axum::Json(IsbnResult {
            title: book.0,
            author: book.1,
            cover_url: book.2,
            isbn: isbn.clone(),
        }));
    }

    if let Some(result) = lookup_open_library(&state.http_client, &isbn).await {
        return Ok(axum::Json(result));
    }

    if let Some(result) = lookup_google_books(&state.http_client, &isbn).await {
        return Ok(axum::Json(result));
    }

    Err(axum::http::StatusCode::NOT_FOUND)
}

async fn lookup_open_library(client: &reqwest::Client, isbn: &str) -> Option<IsbnResult> {
    let ol_url = format!("https://openlibrary.org/isbn/{isbn}.json");
    let ol_resp: serde_json::Value = client
        .get(&ol_url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;

    let title = ol_resp["title"]
        .as_str()
        .unwrap_or("Unknown Title")
        .to_string();

    let author = {
        let edition_author = get_author_from_keys(client, &ol_resp["authors"]).await;
        if edition_author.is_empty() {
            if let Some(work_key) = ol_resp["works"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|w| w["key"].as_str())
            {
                let work_url = format!("https://openlibrary.org{work_key}.json");
                async {
                    let resp = client
                        .get(&work_url)
                        .timeout(std::time::Duration::from_secs(10))
                        .send()
                        .await
                        .ok()?;
                    let val: serde_json::Value = resp.json().await.ok()?;
                    let authors = val["authors"].as_array()?;
                    let first = authors.first()?;
                    let author_key = first["author"]["key"]
                        .as_str()
                        .or_else(|| first["key"].as_str())?;
                    let author_url = format!("https://openlibrary.org{author_key}.json");
                    let author_resp = client
                        .get(&author_url)
                        .timeout(std::time::Duration::from_secs(10))
                        .send()
                        .await
                        .ok()?;
                    let author_val: serde_json::Value = author_resp.json().await.ok()?;
                    author_val["name"].as_str().map(String::from)
                }
                .await
                .unwrap_or_default()
            } else {
                String::new()
            }
        } else {
            edition_author
        }
    };

    let cover_url = ol_resp["covers"]
        .as_array()
        .filter(|a| !a.is_empty())
        .map(|_| format!("https://covers.openlibrary.org/b/isbn/{isbn}-M.jpg"));

    Some(IsbnResult {
        title,
        author,
        cover_url,
        isbn: isbn.to_string(),
    })
}

async fn lookup_google_books(client: &reqwest::Client, isbn: &str) -> Option<IsbnResult> {
    let url = format!("https://www.googleapis.com/books/v1/volumes?q=isbn:{isbn}");
    let resp: serde_json::Value = client
        .get(&url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;

    let item = resp["items"].as_array()?.first()?;
    let info = &item["volumeInfo"];

    let title = info["title"].as_str()?.to_string();

    let author = info["authors"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|a| a.as_str())
        .unwrap_or("")
        .to_string();

    let cover_url = info["imageLinks"]["thumbnail"]
        .as_str()
        .map(|u| u.replace("http://", "https://"));

    Some(IsbnResult {
        title,
        author,
        cover_url,
        isbn: isbn.to_string(),
    })
}

async fn get_author_from_keys(
    client: &reqwest::Client,
    authors_value: &serde_json::Value,
) -> String {
    let Some(authors) = authors_value.as_array() else {
        return String::new();
    };
    let Some(first) = authors.first() else {
        return String::new();
    };
    let Some(key) = first["key"].as_str() else {
        return String::new();
    };
    let author_url = format!("https://openlibrary.org{key}.json");
    let name = async {
        let resp = client
            .get(&author_url)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .ok()?;
        let val: serde_json::Value = resp.json().await.ok()?;
        val["name"].as_str().map(String::from)
    }
    .await;
    name.unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

fn layout(
    title: &str,
    active_tab: &str,
    content: &Markup,
    total_reads: i64,
    unique_books: i64,
) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover";
                title { (title) " | Bookworm" }

                // PWA manifest
                link rel="manifest" href="/manifest.webmanifest";

                // Theme and branding
                meta name="theme-color" content="#3D2C1E";
                meta name="background-color" content="#FFF6EC";
                meta name="description" content="Track reads for the 1,000 Books Before Kindergarten challenge";

                // iOS PWA support
                meta name="apple-mobile-web-app-capable" content="yes";
                meta name="apple-mobile-web-app-status-bar-style" content="default";
                meta name="apple-mobile-web-app-title" content="Bookworm";
                link rel="apple-touch-icon" href="/icon.svg";

                // Favicon
                link rel="icon" href="/icon.svg" type="image/svg+xml";

                // Disable phone number detection
                meta name="format-detection" content="telephone=no";

                // Fonts and styles
                link rel="preconnect" href="https://fonts.googleapis.com";
                link rel="preconnect" href="https://fonts.gstatic.com" crossorigin="";
                link href="https://fonts.googleapis.com/css2?family=Baloo+2:wght@700;800&family=Nunito:wght@600;700;800;900&display=swap" rel="stylesheet";
                style {
                    (PreEscaped(include_str!("../ts/dist/styles.css")))
                    (PreEscaped("@keyframes slideUp { from { transform: translateY(100%); opacity: 0; } to { transform: translateY(0); opacity: 1; } }"))
                    (PreEscaped("@keyframes fadeOut { from { opacity: 1; } to { opacity: 0; } }"))
                    (PreEscaped(".toast { animation: slideUp 0.3s ease-out, fadeOut 0.3s ease-in 2.7s forwards; }"))
                    (PreEscaped("@view-transition { navigation: auto; }"))
                    (PreEscaped("::view-transition-old(*),::view-transition-new(*){animation:none}"))
                }
                script {
                    (PreEscaped(include_str!("../ts/dist/haptics.js")))
                }
                script {
                    (PreEscaped(include_str!("../ts/dist/scroll-restore.js")))
                }
            }
            body class="bg-cream text-ink font-body font-semibold min-h-screen flex flex-col" {
                (nav_header(active_tab, total_reads, unique_books))
                main class="flex-1 max-w-lg mx-auto px-4 py-6 w-full" {
                    (content)
                }
                (footer())
            }
        }
    }
}

fn nav_header(active_tab: &str, total_reads: i64, unique_books: i64) -> Markup {
    // Once we hit 1000 total reads, switch to tracking unique books
    let milestone_reached = total_reads >= 1000;
    let (count, to_go, label) = if milestone_reached {
        (unique_books, 1000 - unique_books, "unique books")
    } else {
        (total_reads, 1000 - total_reads, "reads")
    };
    let pct = std::cmp::min((count * 100) / 1000, 100);

    let tabs = [
        ("add", "📚", "Add", "/log"),
        ("library", "📋", "Library", "/library"),
        ("history", "🕐", "History", "/history"),
        ("progress", "🎯", "Progress", "/progress"),
        ("stats", "⭐", "Stats", "/stats"),
    ];

    html! {
        nav class="bg-white rounded-b-3xl shadow-sm pb-2" {
            div class="max-w-lg mx-auto px-4 pt-4" {
                div class="text-center text-xs font-bold text-subtext uppercase tracking-widest mb-1" {
                    "✨ 1,000 BOOKS BEFORE KINDERGARTEN ✨"
                }
                div class="font-heading text-4xl font-extrabold text-center" {
                    (rainbow_title())
                }
                div class="flex justify-between text-sm text-subtext mt-2" {
                    span { (count) " " (label) }
                    @if count >= 1000 {
                        span { "Goal reached! 🎉" }
                    } @else {
                        span { (to_go) " to go!" }
                    }
                }
                div class="bg-accent-bg-orange rounded-full h-3 mt-1 overflow-hidden" {
                    div class="h-full rounded-full" style=(format!("width: {pct}%; background: linear-gradient(to right, #FF6B6B, #FFa040, #FFD036, #5CD08E, #50B4F0, #A882F0)")) {}
                }
                div class="flex justify-center gap-1 mt-3" {
                    @for (name, emoji, label, href) in &tabs {
                        @let is_active = *name == active_tab;
                        @let tab_color = match *name {
                            "add" => "red",
                            "library" => "blue",
                            "history" => "purple",
                            "progress" => "green",
                            "stats" => "yellow",
                            _ => "orange",
                        };
                        a href=(*href) class={
                            @if is_active {
                                (format!("haptic-medium rounded-xl border border-accent-{tab_color} bg-accent-bg-{tab_color} px-3 py-1 text-center"))
                            } @else {
                                "haptic-medium px-3 py-1 text-subtext text-center"
                            }
                        } {
                            div { (*emoji) }
                            div class="text-xs" { (*label) }
                        }
                    }
                }
            }
        }
    }
}

fn rainbow_title() -> Markup {
    let text = "Bookworm";
    let colors = [
        "#FF6B6B", "#FFa040", "#FFD036", "#5CD08E", "#50B4F0", "#A882F0", "#FF82B8", "#40D0C8",
    ];
    html! {
        @for (i, ch) in text.chars().enumerate() {
            span style=(format!("color: {}", colors[i % colors.len()])) { (ch) }
        }
        " 🐛"
    }
}

fn footer() -> Markup {
    html! {
        footer class="mt-auto shrink-0" {
            div class="max-w-lg mx-auto px-4 py-4 text-center text-sm text-subtext" {
                "Bookworm 🐛 — Tracking reads for Amelia"
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Weekly Email
// ---------------------------------------------------------------------------

pub struct WeeklyStats {
    pub total_reads_this_week: i64,
    pub total_reads_all_time: i64,
    pub unique_books_all_time: i64,
    pub new_unique_books_this_week: i64,
    pub most_read_book: Option<(String, i64)>,
    pub busiest_day: Option<(String, i64)>,
    pub days_with_reads: i64,
}

pub async fn gather_weekly_stats(pool: &PgPool) -> Result<WeeklyStats> {
    let total_reads_this_week: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(*) as "count!" FROM reads
           WHERE read_date > CURRENT_DATE - INTERVAL '7 days' AND deleted_at IS NULL"#
    )
    .fetch_one(pool)
    .await?;

    let total_reads_all_time: i64 =
        sqlx::query_scalar!(r#"SELECT COUNT(*) as "count!" FROM reads WHERE deleted_at IS NULL"#)
            .fetch_one(pool)
            .await?;

    let unique_books_all_time: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(DISTINCT book_id) as "count!" FROM reads WHERE deleted_at IS NULL"#
    )
    .fetch_one(pool)
    .await?;

    let new_unique_books_this_week: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(DISTINCT r.book_id) as "count!"
           FROM reads r
           WHERE r.read_date > CURRENT_DATE - INTERVAL '7 days'
             AND r.deleted_at IS NULL
             AND NOT EXISTS (
                 SELECT 1 FROM reads r2
                 WHERE r2.book_id = r.book_id
                   AND r2.read_date <= CURRENT_DATE - INTERVAL '7 days'
                   AND r2.deleted_at IS NULL
             )"#
    )
    .fetch_one(pool)
    .await?;

    let most_read_book = sqlx::query!(
        r#"SELECT b.title as "title!", COUNT(*) as "count!"
           FROM reads r JOIN books b ON b.book_id = r.book_id
           WHERE r.read_date > CURRENT_DATE - INTERVAL '7 days'
             AND r.deleted_at IS NULL
           GROUP BY b.book_id, b.title
           ORDER BY COUNT(*) DESC
           LIMIT 1"#
    )
    .fetch_optional(pool)
    .await?
    .map(|row| (row.title, row.count));

    let busiest_day = sqlx::query!(
        r#"SELECT TRIM(TO_CHAR(read_date, 'Day')) as "day_name!", COUNT(*) as "count!"
           FROM reads
           WHERE read_date > CURRENT_DATE - INTERVAL '7 days' AND deleted_at IS NULL
           GROUP BY read_date
           ORDER BY COUNT(*) DESC
           LIMIT 1"#
    )
    .fetch_optional(pool)
    .await?
    .map(|row| (row.day_name, row.count));

    let days_with_reads: i64 = sqlx::query_scalar!(
        r#"SELECT COUNT(DISTINCT read_date) as "count!"
           FROM reads
           WHERE read_date > CURRENT_DATE - INTERVAL '7 days' AND deleted_at IS NULL"#
    )
    .fetch_one(pool)
    .await?;

    Ok(WeeklyStats {
        total_reads_this_week,
        total_reads_all_time,
        unique_books_all_time,
        new_unique_books_this_week,
        most_read_book,
        busiest_day,
        days_with_reads,
    })
}

#[must_use]
#[allow(clippy::too_many_lines)]
pub fn build_weekly_email_html(stats: &WeeklyStats) -> Markup {
    let milestones = [100, 250, 500, 750, 1000];
    let crossed_milestones: Vec<i64> = milestones
        .iter()
        .copied()
        .filter(|&m| {
            stats.unique_books_all_time >= m
                && stats.unique_books_all_time - stats.new_unique_books_this_week < m
        })
        .collect();

    html! {
        div style="font-family: 'Nunito', 'Helvetica Neue', Arial, sans-serif; max-width: 500px; margin: 0 auto; background: #FFF6EC; border-radius: 16px; padding: 32px 24px; color: #3D2C1E;" {
            // Header
            div style="text-align: center; margin-bottom: 24px;" {
                div style="font-size: 28px; font-weight: 800; margin-bottom: 4px;" {
                    "Bookworm Weekly Wrap-Up 🐛📚"
                }
                div style="font-size: 13px; color: #9B7B62; text-transform: uppercase; letter-spacing: 2px;" {
                    "✨ 1,000 Books Before Kindergarten ✨"
                }
            }

            // Total reads hero
            div style="text-align: center; background: white; border-radius: 16px; padding: 24px; margin-bottom: 16px; border: 1px solid #FFE4C8;" {
                div style="font-size: 48px; font-weight: 800; color: #5CD08E;" {
                    (stats.total_reads_this_week)
                }
                div style="font-size: 16px; color: #9B7B62; font-weight: 600;" {
                    "reads this week"
                }
                div style="font-size: 13px; color: #9B7B62; margin-top: 8px;" {
                    (stats.total_reads_all_time) " all time"
                }
            }

            // Most-read book
            @if let Some((ref title, count)) = stats.most_read_book {
                div style="background: white; border-radius: 12px; padding: 16px; margin-bottom: 12px; border: 1px solid #FFE4C8;" {
                    div style="font-size: 12px; color: #9B7B62; text-transform: uppercase; letter-spacing: 1px; margin-bottom: 4px;" {
                        "📖 Most-Read Book"
                    }
                    div style="font-size: 18px; font-weight: 700;" {
                        (title)
                    }
                    div style="font-size: 14px; color: #9B7B62;" {
                        "Read " (count) " time" @if count != 1 { "s" } " this week"
                    }
                }
            }

            // Busiest day
            @if let Some((ref day_name, count)) = stats.busiest_day {
                div style="background: white; border-radius: 12px; padding: 16px; margin-bottom: 12px; border: 1px solid #FFE4C8;" {
                    div style="font-size: 12px; color: #9B7B62; text-transform: uppercase; letter-spacing: 1px; margin-bottom: 4px;" {
                        "🗓️ Busiest Reading Day"
                    }
                    div style="font-size: 18px; font-weight: 700;" {
                        (day_name)
                    }
                    div style="font-size: 14px; color: #9B7B62;" {
                        (count) " read" @if count != 1 { "s" }
                    }
                }
            }

            // New unique books
            div style="background: white; border-radius: 12px; padding: 16px; margin-bottom: 12px; border: 1px solid #FFE4C8;" {
                div style="font-size: 12px; color: #9B7B62; text-transform: uppercase; letter-spacing: 1px; margin-bottom: 4px;" {
                    "🆕 New Books This Week"
                }
                div style="font-size: 24px; font-weight: 800; color: #50B4F0;" {
                    (stats.new_unique_books_this_week)
                }
            }

            // Running total toward 1,000
            div style="background: white; border-radius: 12px; padding: 16px; margin-bottom: 12px; border: 1px solid #FFE4C8;" {
                div style="font-size: 12px; color: #9B7B62; text-transform: uppercase; letter-spacing: 1px; margin-bottom: 4px;" {
                    "📚 Unique Books"
                }
                div style="font-size: 24px; font-weight: 800; color: #A882F0;" {
                    (stats.unique_books_all_time) " / 1,000"
                }
            }

            // Reading streak
            div style="background: white; border-radius: 12px; padding: 16px; margin-bottom: 12px; border: 1px solid #FFE4C8;" {
                div style="font-size: 12px; color: #9B7B62; text-transform: uppercase; letter-spacing: 1px; margin-bottom: 4px;" {
                    "📅 Reading Days"
                }
                div style="font-size: 18px; font-weight: 700;" {
                    (stats.days_with_reads) " of 7 days with reading"
                }
                @if stats.days_with_reads == 7 {
                    div style="font-size: 14px; color: #5CD08E; font-weight: 700; margin-top: 4px;" {
                        "🔥 Perfect week!"
                    }
                }
            }

            // Milestone callouts
            @for milestone in &crossed_milestones {
                div style="background: linear-gradient(135deg, #FFF6EC, #FFF0F6); border-radius: 12px; padding: 16px; margin-bottom: 12px; border: 2px solid #A882F0; text-align: center;" {
                    div style="font-size: 32px; margin-bottom: 4px;" { "🌟" }
                    div style="font-size: 18px; font-weight: 800; color: #A882F0;" {
                        "Milestone: " (milestone) " unique books!"
                    }
                    div style="font-size: 14px; color: #9B7B62;" {
                        "What an amazing achievement! 🎉"
                    }
                }
            }

            // Footer
            div style="text-align: center; margin-top: 24px; font-size: 13px; color: #9B7B62;" {
                "Bookworm 🐛 — Tracking reads for Amelia"
            }
        }
    }
}

// bookworm has no background jobs, but the Eyes boot manifest is generic over a
// `JobRegistry`. Provide an empty registry so the manifest can report an
// (empty) job list at startup. The `impl_job_registry!` macro requires at least
// one job type, so implement the trait by hand.
pub struct Jobs;

#[async_trait::async_trait]
impl cja::jobs::registry::JobRegistry<AppState> for Jobs {
    async fn run_job(
        &self,
        job: &cja::jobs::worker::JobFromDB,
        _app_state: AppState,
        _cancellation_token: cja::jobs::CancellationToken,
        _slot: cja::jobs::worker::ConcurrencySlot,
    ) -> cja::Result<()> {
        Err(eyre!("Unknown job type: {}", job.name))
    }

    fn job_names() -> &'static [&'static str] {
        &[]
    }

    fn max_runtime(&self, _name: &str) -> std::time::Duration {
        cja::jobs::DEFAULT_MAX_RUNTIME
    }

    fn concurrency(&self, _name: &str) -> cja::jobs::Concurrency {
        cja::jobs::Concurrency::Unlimited
    }
}

#[must_use]
pub fn cron_registry() -> cja::cron::CronRegistry<AppState> {
    let mut registry = cja::cron::CronRegistry::new();
    registry
        .register_with_cron(
            "weekly_reading_email",
            Some("Send weekly reading wrap-up email every Sunday at 6 PM ET"),
            "0 0 18 * * Sun *",
            |app_state: AppState, _context: String| {
                Box::pin(async move {
                    send_weekly_email(app_state)
                        .await
                        .map_err(|e| std::io::Error::other(format!("{e:#}")))
                })
            },
        )
        .expect("valid cron expression");
    registry
}

pub async fn run_cron(
    app_state: AppState,
    registry: cja::cron::CronRegistry<AppState>,
    timezone: cja::jiff::tz::TimeZone,
    shutdown_token: cja::jobs::CancellationToken,
) -> Result<()> {
    cja::cron::Worker::new_with_timezone(
        app_state,
        registry,
        timezone,
        std::time::Duration::from_mins(1),
    )
    .run(shutdown_token)
    .await;
    Ok(())
}
