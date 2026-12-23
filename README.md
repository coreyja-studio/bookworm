# Bookworm

Book tracking app for 1000 Books Before Kindergarten.

## Development

The pinned cja crate owns the framework SQL (jobs, crons, sessions, dead letters). Boot, tests and CI apply cja's migrations together with `migrations/` in version order. Create new app migrations with `sqlx migrate add`.

`DATABASE_URL` comes from `.mise.toml` (`postgres:///bookworm_dev`). It must point at a direct Postgres endpoint, not a transaction-mode pooler, because the boot migration lock needs a dedicated session.

Since sqlx 0.9, a userless socket URL like `postgres:///bookworm_dev` can fail on the Byte VM with `Peer authentication failed for user "anonymous"`. The explicit-user form `postgres://<user>@%2Fvar%2Frun%2Fpostgresql/bookworm_dev` works when the short form fails.

The frontend build comes first: `src/lib.rs` embeds `ts/dist/*.js` with `include_str!`, so no Rust target compiles without it.

```sh
pnpm install --frozen-lockfile && pnpm run build
cargo install sqlx-cli --version 0.9.0 --no-default-features --features postgres,rustls,sqlx-toml --locked
cargo install --locked --git https://github.com/coreyja/cja --rev 4b5b3a28bdb1da6e4dea3248af6ee0f52b22bb07 cja-cli
sqlx database create && cja migrate run && cja migrate status
cargo test --all-targets
```

A cja bump updates the rev in `Cargo.toml`, this README and `.github/workflows/_rust-checks.yml` together.
