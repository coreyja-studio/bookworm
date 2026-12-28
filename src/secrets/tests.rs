use super::*;
use crate::AppState;
use cja_secret::FakeSetec;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

const DATABASE_URL: &str = "attic/bookworm/database-url";
const MAILPACE_TOKEN: &str = "attic/bookworm/mailpace-token";
const NAMES: [&str; 2] = [DATABASE_URL, MAILPACE_TOKEN];

/// 32 characters that appear nowhere else.
fn canary() -> String {
    Uuid::new_v4().simple().to_string()
}

/// Valid values made from fresh canaries, with one value replaced, or removed
/// when `value` is `None`. Returns the load error after checking that it shows
/// neither the valid canaries nor `extra_canary`.
async fn error_with(name: &str, value: Option<&[u8]>, extra_canary: &str) -> String {
    let (password, token) = (canary(), canary());
    let url = format!("postgres://reader:{password}@db.invalid/books");
    let fake = FakeSetec::default();
    for (valid_name, valid) in [(DATABASE_URL, url.as_str()), (MAILPACE_TOKEN, &token)] {
        if valid_name != name {
            fake.rotate(valid_name, valid.as_bytes());
        } else if let Some(value) = value {
            fake.rotate(name, value);
        }
    }
    let error = load(fake.store())
        .await
        .err()
        .expect("an invalid value was accepted");
    for text in [format!("{error:#}"), format!("{error:?}")] {
        for canary in [password.as_str(), &token, extra_canary] {
            assert!(!text.contains(canary), "a secret value leaked");
        }
    }
    format!("{error:#}")
}

#[test]
fn the_declared_names_are_the_documented_two() {
    assert_eq!(AppSecrets::NAMES, NAMES);
}

#[tokio::test]
async fn valid_values_load_trimmed() {
    let token = canary();
    let fake = FakeSetec::new([
        (
            DATABASE_URL,
            b" postgres://reader@db.invalid/books?sslmode=require\n".as_slice(),
        ),
        (MAILPACE_TOKEN, format!("\t{token}\r\n").as_bytes()),
    ]);
    let (boot, _refresher) = load(fake.store()).await.unwrap();
    assert_eq!(boot.database.get_host(), "db.invalid");
    assert_eq!(boot.database.get_database(), Some("books"));
    assert_eq!(
        boot.smtp_credentials,
        Credentials::new(token.clone(), token)
    );
}

#[tokio::test]
async fn a_missing_secret_is_named() {
    for name in NAMES {
        let text = error_with(name, None, "no extra canary").await;
        assert!(
            text.starts_with("Failed to load secrets from setec"),
            "{text}"
        );
        assert!(text.contains(name), "{name}: {text}");
        assert!(text.contains("not found"), "{text}");
    }
}

#[tokio::test]
async fn a_blank_or_undecodable_secret_is_named() {
    for name in NAMES {
        for blank in ["", " \r\n\t"] {
            assert_eq!(
                error_with(name, Some(blank.as_bytes()), "no extra canary").await,
                format!("setec secret {name} is empty")
            );
        }
        let canary = canary();
        let undecodable = [canary.as_bytes(), b"\xff"].concat();
        assert_eq!(
            error_with(name, Some(&undecodable), &canary).await,
            format!("setec secret {name} is not valid UTF-8")
        );
    }
}

#[tokio::test]
async fn a_token_with_inner_whitespace_or_controls_is_malformed() {
    for separator in ["\n", " ", "\0"] {
        let canary = canary();
        let value = format!("{canary}{separator}{canary}");
        assert_eq!(
            error_with(MAILPACE_TOKEN, Some(value.as_bytes()), &canary).await,
            format!(
                "setec secret {MAILPACE_TOKEN} is malformed: expected a single-line token without spaces"
            )
        );
    }
}

#[tokio::test]
async fn a_malformed_database_url_is_named() {
    let canary = canary();
    for value in [
        canary.clone(),
        format!("postgres:{canary}"),
        format!("mysql://user:{canary}@127.0.0.1/db"),
        format!("postgres://user:{canary}@127.0.0.1"),
        format!("postgres://user:{canary}@127.0.0.1/"),
        format!("postgres://user:{canary}@127.0.0.1//"),
        format!("postgres://user:{canary}@127.0.0.1/db?dbname="),
        format!("postgres://127.0.0.1/db?sslmode={canary}"),
        format!("postgres://127.0.0.1/db?passwrod={canary}"),
        format!("postgres://127.0.0.1/db?pass%77rod={canary}"),
        format!("postgres://127.0.0.1/db?options[x]={canary}"),
    ] {
        assert_eq!(
            error_with(DATABASE_URL, Some(value.as_bytes()), &canary).await,
            format!(
                "setec secret {DATABASE_URL} is malformed: expected a postgres:// URL that names \
                 its database and has only parameters sqlx supports"
            )
        );
    }
}

#[test]
fn tcp_and_socket_database_urls_are_accepted() {
    for value in [
        "postgres://user@127.0.0.1/db?sslmode=require",
        "postgresql://user@127.0.0.1/?dbname=db",
        "postgres://user@%2Fvar%2Frun%2Fpostgresql/db",
        "postgres:///db?host=/var/run/postgresql",
    ] {
        let options = parse_database_url(value).expect(value);
        assert_eq!(options.get_database(), Some("db"), "{value}");
    }
}

/// Follows the token from setec to the email's login through the code that
/// builds the state in production.
#[sqlx::test(migrations = false)]
async fn the_token_becomes_the_email_login(_: PgPoolOptions, database: PgConnectOptions) {
    let token = canary();
    let fake = FakeSetec::new([
        (
            DATABASE_URL,
            b"postgres://reader@db.invalid/books".as_slice(),
        ),
        (MAILPACE_TOKEN, token.as_bytes()),
    ]);
    let (mut boot, _refresher) = load(fake.store()).await.unwrap();
    boot.database = database;
    let state = AppState::from_boot_secrets(boot).await.unwrap();

    let credentials = weekly_email::smtp_credentials(&state, &|key: &str| {
        panic!("setec mode read {key} from the environment")
    })
    .unwrap();
    assert_eq!(credentials, Credentials::new(token.clone(), token));

    // sqlx can't drop the test database while the pool is connected.
    state.db.close().await;
}
