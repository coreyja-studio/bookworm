# Reylo queries (spike)

`src/queries.rs` holds the queries that used to need manual sqlx
nullability overrides (`as "x!"`), plus the date queries.
[Reylo](https://github.com/reylosql/reylo) infers nullability and
cardinality from the live schema and runs them on the same sqlx pool.
Everything else stays on `sqlx::query!`.

Reylo is pinned to git main (`fe922a63`) for its unreleased `jiff` feature:
`date`/`time`/`timestamp`/`timestamptz` come back as plain
`jiff::civil::{Date, Time, DateTime}` and `jiff::Timestamp`, and bind the same
way. No `cja::jiff_sqlx` wrappers and no chrono.

## Local dev

The socket URL works, percent-encoded:
`postgres://coreyja@%2Fvar%2Frun%2Fpostgresql/bookworm_dev`.

## Offline cache

`reylo/.cache/` is committed (like `.sqlx/`). The Docker build sets
`SQLX_OFFLINE=true`, which Reylo honours too (so does `REYLO_OFFLINE=1`).
Regenerate after changing a query or the schema:

```sh
rm -rf reylo/.cache/queries && cargo clean -p bookworm && REYLO_REQUIRE_LIVE=1 cargo check --all-targets
```

(`cargo clean -p` is required: deleting the cache alone does not re-expand the
macros.) Keep `reylo/.cache/.gitignore` as `!*`; reylo's default ignores it.
