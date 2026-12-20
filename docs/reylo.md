# Reylo queries (spike)

`src/queries.rs` holds the queries that used to need manual sqlx
nullability overrides (`as "x!"`). [Reylo](https://github.com/reylosql/reylo)
infers nullability and cardinality from the live schema and runs them on the
same sqlx pool. Everything else stays on `sqlx::query!`.

## Local dev

Reylo cannot use the passwordless socket URL in `.mise.toml`
(`postgres:///bookworm_dev` → "password missing"). Use a TCP URL with a
password, e.g. `postgres://user:pass@localhost/bookworm_dev`.

## Offline cache

`reylo/.cache/` is committed (like `.sqlx/`). The Docker build sets no
`DATABASE_URL`, so reylo builds from it. Regenerate after changing a query or
the schema:

```sh
rm -rf reylo/.cache && cargo clean -p bookworm && cargo check --all-targets
```

(`cargo clean -p` is required: deleting the cache alone does not re-expand the
macros.) Keep `reylo/.cache/.gitignore` as `!*`; reylo's default ignores it.

A build with `DATABASE_URL` set to an unreachable server fails even with a
cache. There is no `SQLX_OFFLINE` equivalent; unset the URL instead.
