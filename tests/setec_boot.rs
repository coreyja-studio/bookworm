//! Boots the real binary against a fake setec over plain HTTP.
//!
//! Failure messages never include the child's output, which is what these
//! tests check for leaked values.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use cja_secret::setec::Url;
use sqlx::PgPool;
use std::{
    collections::BTreeMap,
    fs::File,
    path::PathBuf,
    process::{ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    time::{Instant, sleep, timeout},
};
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, Request, Respond, ResponseTemplate,
    matchers::{method, path},
};

const DATABASE_URL: &str = "attic/bookworm/database-url";
const MAILPACE_TOKEN: &str = "attic/bookworm/mailpace-token";
const NAMES: [&str; 2] = [DATABASE_URL, MAILPACE_TOKEN];

const VALID_EMAIL_SETTINGS: [(&str, &str); 2] = [
    ("SMTP_HOST", "smtp.example.test"),
    ("WEEKLY_EMAIL_RECIPIENTS", "reader@example.test"),
];

const BOOT_LIMIT: Duration = Duration::from_secs(30);
const STOP_LIMIT: Duration = Duration::from_secs(10);

/// 32 characters that appear nowhere else.
fn canary() -> String {
    Uuid::new_v4().simple().to_string()
}

/// What setec holds, and the strings that must never reach the output.
struct Secrets {
    values: BTreeMap<&'static str, String>,
    canaries: Vec<String>,
}

impl Secrets {
    /// Valid values. The database URL points at a closed port, which is fine
    /// for boots that fail before connecting.
    fn valid() -> Self {
        let (password, token) = (canary(), canary());
        Self {
            values: BTreeMap::from([
                (
                    DATABASE_URL,
                    format!("postgres://reader:{password}@127.0.0.1:9/books"),
                ),
                (MAILPACE_TOKEN, token.clone()),
            ]),
            canaries: vec![password, token],
        }
    }
}

/// setec's `POST /api/get`.
struct FakeSetec {
    values: BTreeMap<&'static str, String>,
    refreshes: Arc<AtomicUsize>,
}

impl Respond for FakeSetec {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: serde_json::Value = request.body_json().expect("setec requests are JSON");
        let name = body["Name"].as_str().expect("setec requests have a Name");
        let Some(value) = self.values.get(name) else {
            return ResponseTemplate::new(404);
        };
        if body["UpdateIfChanged"] == true {
            self.refreshes.fetch_add(1, Ordering::SeqCst);
            return ResponseTemplate::new(304);
        }
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "Value": BASE64.encode(value),
            "Version": 1,
        }))
    }
}

async fn start_setec(secrets: &Secrets) -> (MockServer, Arc<AtomicUsize>) {
    let server = MockServer::start().await;
    let refreshes = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/api/get"))
        .respond_with(FakeSetec {
            values: secrets.values.clone(),
            refreshes: refreshes.clone(),
        })
        .mount(&server)
        .await;
    (server, refreshes)
}

/// The variables that setec mode must ignore.
struct Competing {
    database_url: String,
    username: String,
    password: String,
}

impl Competing {
    /// Valid, so that an app that fell back to them would get past the secret
    /// that a failure case broke.
    fn valid() -> Self {
        Self {
            database_url: format!("postgres://env:{}@127.0.0.1:9/env", canary()),
            username: canary(),
            password: canary(),
        }
    }

    /// An unusable database URL, so that an app that read it could not boot.
    fn unusable() -> Self {
        Self {
            database_url: canary(),
            ..Self::valid()
        }
    }

    fn canaries(&self) -> [&str; 3] {
        [&self.database_url, &self.username, &self.password]
    }
}

/// A running Bookworm, with its output in files so a full pipe can't block it.
struct App {
    label: String,
    child: Child,
    port: u16,
    output: PathBuf,
}

impl App {
    fn start(
        label: &str,
        setec_server: &str,
        email_settings: &[(&str, &str)],
        competing: &Competing,
    ) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port")
            .port();
        let output = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(canary());
        std::fs::create_dir(&output).expect("an output directory");
        let create = |name| File::create(output.join(name)).expect("an output file");
        let child = Command::new(env!("CARGO_BIN_EXE_bookworm"))
            .env_clear()
            .env("SETEC_SERVER", setec_server)
            .env("SETEC_TRANSPORT", "host")
            .env("SETEC_POLL_INTERVAL_SECS", "1")
            .env("JSON_LOGS", "1")
            .env("RUST_LOG", "info,bookworm=trace,cja::tasks=debug")
            .env("PORT", port.to_string())
            .envs(email_settings.iter().copied())
            .env("DATABASE_URL", &competing.database_url)
            .env("SMTP_USERNAME", &competing.username)
            .env("SMTP_PASSWORD", &competing.password)
            .stdin(Stdio::null())
            .stdout(create("stdout"))
            .stderr(create("stderr"))
            .kill_on_drop(true)
            .spawn()
            .expect("the app should start");
        Self {
            label: label.to_owned(),
            child,
            port,
            output,
        }
    }

    fn read(&self, stream: &str) -> String {
        let bytes = std::fs::read(self.output.join(stream)).expect("an output file");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn both_streams(&self) -> String {
        format!("{}\n{}", self.read("stdout"), self.read("stderr"))
    }

    async fn wait(&mut self, limit: Duration) -> ExitStatus {
        if let Ok(status) = timeout(limit, self.child.wait()).await {
            return status.expect("an exit status");
        }
        self.child.kill().await.expect("the app should die");
        panic!("{}: still running after {limit:?}", self.label);
    }

    async fn wait_until(&mut self, what: &str, mut ready: impl AsyncFnMut(u16) -> bool) {
        let deadline = Instant::now() + BOOT_LIMIT;
        while !ready(self.port).await {
            if let Some(status) = self.child.try_wait().expect("an exit status") {
                panic!("{}: exited with {status} before {what}", self.label);
            }
            assert!(
                Instant::now() < deadline,
                "{}: no {what} after {BOOT_LIMIT:?}",
                self.label
            );
            sleep(Duration::from_millis(100)).await;
        }
    }

    fn assert_no_leak<'a>(&self, canaries: impl IntoIterator<Item = &'a str>) {
        let output = self.both_streams();
        for canary in canaries {
            assert!(
                !output.contains(canary),
                "{}: a secret value leaked",
                self.label
            );
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.output);
    }
}

/// Boots with `secrets` and `email_settings`, expects the boot to fail with
/// `expected` in the output, and checks that neither source's values are
/// there. Returns the number of requests setec received.
async fn assert_boot_fails(
    label: &str,
    secrets: &Secrets,
    email_settings: &[(&str, &str)],
    expected: &[&str],
) -> usize {
    let (setec, _) = start_setec(secrets).await;
    let competing = Competing::valid();
    let mut app = App::start(label, &setec.uri(), email_settings, &competing);
    let status = app.wait(BOOT_LIMIT).await;
    assert_eq!(status.code(), Some(1), "{label}: wrong exit status");
    let output = app.both_streams();
    for text in expected {
        assert!(output.contains(text), "{label}: no {text:?} in the output");
    }
    app.assert_no_leak(secrets.canaries.iter().map(String::as_str));
    app.assert_no_leak(competing.canaries());
    app.assert_no_leak(["reader@example.test"]);
    setec
        .received_requests()
        .await
        .expect("wiremock records requests")
        .len()
}

/// A URL for the database behind `pool`: the parent's `DATABASE_URL` with the
/// path replaced, so its host, password and other parameters keep working.
async fn database_url(pool: &PgPool) -> Url {
    let parent = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for tests");
    let mut url = Url::parse(&parent).expect("DATABASE_URL must be a URL");
    // sqlx applies `dbname` after the path, so it would send the app's
    // migrations to the parent database.
    assert!(
        !url.query_pairs().any(|(name, _)| name == "dbname"),
        "DATABASE_URL must name its database in the path, not in `dbname`"
    );
    let (database, user): (String, String) =
        sqlx::query_as("SELECT current_database()::text, current_user::text")
            .fetch_one(pool)
            .await
            .expect("the test pool should answer");
    url.set_path(&database);
    // The child's environment has no PGUSER or USER to fall back on.
    url.query_pairs_mut().append_pair("user", &user);
    url
}

#[sqlx::test(migrations = false)]
async fn boots_from_setec_serves_and_stops_in_time(pool: PgPool) {
    let application_name = canary();
    let mut url = database_url(&pool).await;
    url.query_pairs_mut()
        .append_pair("application_name", &application_name);
    let mut secrets = Secrets::valid();
    secrets.values.insert(DATABASE_URL, url.to_string());
    secrets.canaries.push(application_name);

    let (setec, refreshes) = start_setec(&secrets).await;
    let competing = Competing::unusable();
    let mut app = App::start("success", &setec.uri(), &VALID_EMAIL_SETTINGS, &competing);

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    app.wait_until("stats page", async |port| {
        client
            .get(format!("http://127.0.0.1:{port}/stats"))
            .send()
            .await
            .is_ok_and(|response| response.status() == 200)
    })
    .await;
    // A conditional read can only come from the running refresher.
    app.wait_until("refresh", async |_| refreshes.load(Ordering::SeqCst) > 0)
        .await;
    let migrated: bool = sqlx::query_scalar("SELECT to_regclass('public.reads') IS NOT NULL")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(migrated, "the app used another database");

    let pid = app.child.id().expect("the app is running");
    let signalled = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .await
        .unwrap();
    assert!(signalled.success());
    let status = app.wait(STOP_LIMIT).await;
    assert!(status.success(), "the app stopped with {status}");

    let stdout = app.read("stdout");
    assert!(stdout.contains("Secrets loaded"), "setec was not used");
    // The supervisor also succeeds after aborting a stuck task.
    assert!(stdout.contains("All tasks stopped"), "tasks did not stop");
    assert!(
        !stdout.contains("Shutdown deadline reached"),
        "a task was stuck"
    );
    let refresher_stops = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| {
            event["fields"]["message"] == "Task stopped"
                && event["fields"]["task"] == "secret-refresh"
        })
        .count();
    assert_eq!(refresher_stops, 1, "the refresher was not supervised");
    app.assert_no_leak(secrets.canaries.iter().map(String::as_str));
    app.assert_no_leak(competing.canaries());
}

#[tokio::test]
async fn a_missing_or_blank_secret_stops_the_boot() {
    for name in NAMES {
        let mut secrets = Secrets::valid();
        secrets.values.remove(name);
        let requests = assert_boot_fails(
            &format!("missing {name}"),
            &secrets,
            &VALID_EMAIL_SETTINGS,
            &["Failed to load secrets from setec", name],
        )
        .await;
        assert!(requests > 0, "setec was not asked");
        for blank in ["", " \r\n\t"] {
            let mut secrets = Secrets::valid();
            secrets.values.insert(name, blank.to_owned());
            assert_boot_fails(
                &format!("blank {name}"),
                &secrets,
                &VALID_EMAIL_SETTINGS,
                &[&format!("setec secret {name} is empty")],
            )
            .await;
        }
    }
}

/// sqlx would log the unknown parameter and its value, then fail on `sslmode`.
#[tokio::test]
async fn a_malformed_database_url_stops_the_boot() {
    let canary = canary();
    let mut secrets = Secrets::valid();
    secrets.values.insert(
        DATABASE_URL,
        format!("postgres://u:p@127.0.0.1:9/db?passwrod={canary}&sslmode=invalid"),
    );
    secrets.canaries.extend([canary, "passwrod".to_owned()]);
    assert_boot_fails(
        "malformed database URL",
        &secrets,
        &VALID_EMAIL_SETTINGS,
        &[&format!("setec secret {DATABASE_URL} is malformed")],
    )
    .await;
}

/// The database doesn't exist, so this also fails where Postgres doesn't check
/// passwords. A closed port would be retried for 30 seconds.
#[sqlx::test(migrations = false)]
async fn a_failed_connection_does_not_show_the_password(pool: PgPool) {
    let password = canary();
    let mut url = database_url(&pool).await;
    url.set_password(Some(&password)).unwrap();
    url.set_path(&canary());
    let mut secrets = Secrets::valid();
    secrets.values.insert(DATABASE_URL, url.to_string());
    secrets.canaries.push(password);
    assert_boot_fails(
        "failed connection",
        &secrets,
        &VALID_EMAIL_SETTINGS,
        &["failed to connect to the database"],
    )
    .await;
}

#[tokio::test]
async fn a_bad_email_setting_stops_the_boot_before_setec() {
    let (host, recipients) = (VALID_EMAIL_SETTINGS[0], VALID_EMAIL_SETTINGS[1]);
    let cases: [(&[(&str, &str)], &str); 4] = [
        (&[recipients], "SMTP_HOST must be set"),
        (
            &[("SMTP_HOST", "smtp..example.test"), recipients],
            "SMTP_HOST must be a host name without a scheme or port",
        ),
        (&[host], "WEEKLY_EMAIL_RECIPIENTS must be set"),
        (
            &[
                host,
                ("WEEKLY_EMAIL_RECIPIENTS", "reader@example.test, nobody"),
            ],
            "Invalid recipient address in WEEKLY_EMAIL_RECIPIENTS",
        ),
    ];
    for (settings, expected) in cases {
        let requests = assert_boot_fails(expected, &Secrets::valid(), settings, &[expected]).await;
        assert_eq!(requests, 0, "{expected}: setec was contacted");
    }
}

#[tokio::test]
async fn an_empty_setec_server_does_not_fall_back_to_the_environment() {
    let competing = Competing::valid();
    let mut app = App::start("empty SETEC_SERVER", "", &VALID_EMAIL_SETTINGS, &competing);
    let status = app.wait(BOOT_LIMIT).await;
    assert_eq!(status.code(), Some(1), "wrong exit status");
    assert!(
        app.both_streams().contains("Invalid setec config"),
        "the setec config was not blamed"
    );
    app.assert_no_leak(competing.canaries());
}
