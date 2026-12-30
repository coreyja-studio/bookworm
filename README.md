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

A cja bump updates the rev of `cja` and both `cja-secret` entries in `Cargo.toml`, this README and `.github/workflows/_rust-checks.yml` together.

## Configuration

Settings are environment variables. Secrets come from one of two places, and `SETEC_SERVER` is the only switch.

**Without `SETEC_SERVER`** (local development, tests and CI), secrets are environment variables too. The SMTP settings are read when the weekly email is sent, so a missing one fails only that send.

**With `SETEC_SERVER`** (attic), the app reads these two secrets from [setec](https://github.com/tailscale/setec) at boot. Both are required, and the variables they replace are ignored:

| setec name | replaces |
| --- | --- |
| `attic/bookworm/database-url` | `DATABASE_URL` |
| `attic/bookworm/mailpace-token` | `SMTP_USERNAME` and `SMTP_PASSWORD` (MailPace uses one token for both) |

- A missing, empty or malformed secret stops the boot with an error that names it.
- `database-url` must name its database and may use only parameters sqlx supports. Neon's `channel_binding` fails the boot, because sqlx would log its value.
- Every other setting stays an environment variable. `SMTP_HOST` and `WEEKLY_EMAIL_RECIPIENTS`, and `SMTP_FROM` if it is set, are also checked at boot. The email reads them only when it sends, and it skips weeks without reads, so a wrong value could otherwise go unnoticed for months.
- Values are read once. Restart the app after rotating a secret.

### Running on attic

Bookworm runs on attic. The image's default command, `/app/start.sh`, and `fly.toml` are kept only for going back to Fly. On attic:

- Run `/app/bookworm` directly. It needs no volume, `tailscaled` or `TS_AUTHKEY`.
- Set `SETEC_TRANSPORT=tailnet` and the settings `cja-tailnet` reads: `TS_WIF_PROVIDER`, `TS_WIF_CLIENT_ID`, `TS_TAG` and `TS_HOSTNAME`. The app joins the tailnet in-process, only to read setec, and still serves plain HTTP on `PORT` (3000 by default).
- Cap the tailnet crates' logging. Otherwise they write several lines a second, which also go to PostHog:

  ```sh
  RUST_LOG=info,kameo=warn,ts_runtime=warn,ts_control=warn,ts_derp=warn,ts_netcheck=warn,ts_netmon=warn,ts_netstack_smoltcp=warn
  ```

- Give the container at least 60 seconds to stop (`stop_grace_period`). Docker's default is 10, and shutdown can take 38.
