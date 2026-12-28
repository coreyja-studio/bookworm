//! Secrets read from setec, for running on attic.
//!
//! `SETEC_SERVER` is the only switch. When it is set, even to an empty value,
//! both values in [`AppSecrets`] come from setec and both are required: the
//! matching environment variables are never read, and a missing, empty or
//! malformed secret stops the boot with an error that names it and never shows
//! its value. Without `SETEC_SERVER` (Fly, local development, tests, CI)
//! [`load_from_env`] returns `None` and the app reads environment variables.
//!
//! Values are read once, at boot, so a rotated value needs a restart. The
//! [`Refresher`] keeps the tailnet node alive and ends the process when that
//! node is dead, so that Docker restarts it.
//!
//! The fields are `SecretBytes`, not `String`: a `String` that isn't valid
//! UTF-8 fails inside `cja-secret`, whose refresher logs that error together
//! with the raw bytes. Decoding here keeps the value out of every message.

use crate::weekly_email;
use cja_secret::{
    Refresher, Secret, SecretStore, Secrets, SetecConfig,
    setec::{SecretBytes, Url},
};
use color_eyre::{
    Report,
    eyre::{WrapErr as _, eyre},
};
use lettre::transport::smtp::authentication::Credentials;
use sqlx::postgres::PgConnectOptions;

/// Query parameters sqlx-postgres 0.9.1 recognises. It logs the value of
/// any other, so those are refused before it parses the URL. Compare this
/// list with its `options/parse.rs` on every sqlx bump.
const DATABASE_URL_PARAMS: [&str; 18] = [
    "sslmode",
    "ssl-mode",
    "sslrootcert",
    "ssl-root-cert",
    "ssl-ca",
    "sslcert",
    "ssl-cert",
    "sslkey",
    "ssl-key",
    "statement-cache-capacity",
    "host",
    "hostaddr",
    "port",
    "dbname",
    "user",
    "password",
    "application_name",
    "options",
];

#[derive(Clone, Secrets)]
struct AppSecrets {
    /// Replaces `DATABASE_URL`.
    #[secret("attic/bookworm/database-url")]
    database_url: Secret<SecretBytes>,
    /// Replaces `SMTP_USERNAME` and `SMTP_PASSWORD`: `MailPace` uses one token
    /// for both.
    #[secret("attic/bookworm/mailpace-token")]
    mailpace_token: Secret<SecretBytes>,
}

/// The validated values. No `Debug`: `PgConnectOptions` would print the
/// password.
pub(crate) struct BootSecrets {
    pub(crate) database: PgConnectOptions,
    pub(crate) smtp_credentials: Credentials,
}

/// Loads the secrets from setec when `SETEC_SERVER` is set; `None` otherwise.
/// Checks the email settings first, so that a bad one fails without joining
/// the tailnet.
pub(crate) async fn load_from_env() -> cja::Result<Option<(BootSecrets, Refresher)>> {
    if std::env::var_os("SETEC_SERVER").is_none() {
        return Ok(None);
    }
    weekly_email::check_settings(&|key: &str| std::env::var(key))?;
    let config = SetecConfig::from_env().wrap_err("Invalid setec config")?;
    let store = SecretStore::connect(config)
        .await
        .wrap_err("Failed to connect to setec")?;
    load(store).await.map(Some)
}

async fn load(store: SecretStore) -> cja::Result<(BootSecrets, Refresher)> {
    let (secrets, refresher) = store
        .load::<AppSecrets>()
        .await
        .wrap_err("Failed to load secrets from setec")?;

    let database =
        parse_database_url(&required_value(&secrets.database_url)?).ok_or_else(|| {
            malformed(
                &secrets.database_url,
                "a postgres:// URL that names its database and has only parameters sqlx supports",
            )
        })?;

    let token = required_value(&secrets.mailpace_token)?;
    if token.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return Err(malformed(
            &secrets.mailpace_token,
            "a single-line token without spaces",
        ));
    }

    let boot = BootSecrets {
        database,
        smtp_credentials: Credentials::new(token.clone(), token),
    };
    Ok((boot, refresher))
}

/// A secret's value, trimmed of surrounding whitespace.
fn required_value(secret: &Secret<SecretBytes>) -> cja::Result<String> {
    let current = secret.current();
    // The UTF-8 error is dropped on purpose: it describes the value.
    let value = std::str::from_utf8(current.expose())
        .map_err(|_| eyre!("setec secret {} is not valid UTF-8", secret.name()))?
        .trim();
    if value.is_empty() {
        return Err(eyre!("setec secret {} is empty", secret.name()));
    }
    Ok(value.to_owned())
}

/// Takes no source error, because parser errors can quote the value.
fn malformed(secret: &Secret<SecretBytes>, expected: &str) -> Report {
    eyre!(
        "setec secret {} is malformed: expected {expected}",
        secret.name()
    )
}

/// `None` unless `value` names its database and is safe to give to sqlx.
///
/// sqlx starts from `PG*` variables and local defaults and overrides only what
/// the URL supplies, so it accepts `postgres:garbage` and would migrate
/// whatever database those defaults name.
fn parse_database_url(value: &str) -> Option<PgConnectOptions> {
    let url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "postgres" | "postgresql") || !url.has_authority() {
        return None;
    }
    // sqlx applies the query after the path, so the last `dbname` wins.
    let names_database = url
        .query_pairs()
        .filter(|(key, _)| key == "dbname")
        .last()
        .map_or_else(
            || !url.path().trim_start_matches('/').is_empty(),
            |(_, database)| !database.is_empty(),
        );
    let only_known_params = url
        .query_pairs()
        .all(|(key, _)| DATABASE_URL_PARAMS.contains(&key.as_ref()));
    if !names_database || !only_known_params {
        return None;
    }
    // Last, because sqlx's parser is what logs.
    value.parse().ok()
}

#[cfg(test)]
mod tests;
