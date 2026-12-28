use super::*;
use serde_json::Value;
use std::io::Write;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tracing::instrument::WithSubscriber;

#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);
impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Output {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
async fn capture<T>(work: impl std::future::Future<Output = T>) -> (T, Vec<Value>) {
    let output = Output::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_ansi(false)
        .with_writer(output.clone())
        .finish();
    let result = work.with_subscriber(subscriber).await;
    let bytes = output.0.lock().unwrap();
    let events = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (result, events)
}
fn types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| event["fields"]["event_type"].as_str())
        .collect()
}

#[tokio::test]
async fn successful_sends_report_acceptance_without_recipient_details() {
    let transport = lettre::transport::stub::AsyncStubTransport::new_ok();
    let from = "from@example.test".parse().unwrap();
    let recipients = parse_recipients("one@example.test, two@example.test").unwrap();
    let (result, events) = capture(attempt(send_messages(
        &transport,
        &from,
        &recipients,
        "test",
        "<p>test</p>",
    )))
    .await;
    result.unwrap();
    assert_eq!(transport.messages().await.len(), 2);
    assert_eq!(
        types(&events),
        [
            "bookworm.email_started",
            "bookworm.smtp_accepted",
            "bookworm.smtp_accepted",
            "bookworm.email_completed"
        ]
    );
    assert_eq!(events[1]["fields"]["recipient_index"], 1);
    assert_eq!(events[2]["fields"]["recipient_index"], 2);
    assert_eq!(events[3]["fields"]["recipient_count"], 2);
    for event in &events {
        assert_eq!(event["span"]["name"], "bookworm.weekly_email");
    }
    let encoded = serde_json::to_string(&events).unwrap();
    for private in [
        "one@example.test",
        "two@example.test",
        "from@example.test",
        "<p>test</p>",
    ] {
        assert!(!encoded.contains(private));
    }
}

#[derive(Default)]
struct FailAfterFirst(AtomicUsize);
#[async_trait::async_trait]
impl AsyncTransport for FailAfterFirst {
    type Ok = ();
    type Error = std::io::Error;
    async fn send_raw(&self, _: &lettre::address::Envelope, _: &[u8]) -> std::io::Result<()> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(())
        } else {
            Err(std::io::Error::other("stub SMTP rejected message"))
        }
    }
}

#[tokio::test]
async fn partial_failure_records_accepted_messages_and_does_not_claim_completion() {
    let transport = FailAfterFirst::default();
    let from = "from@example.test".parse().unwrap();
    let recipients =
        parse_recipients("one@example.test,two@example.test,three@example.test").unwrap();
    let (result, events) = capture(attempt(send_messages(
        &transport,
        &from,
        &recipients,
        "test",
        "<p>test</p>",
    )))
    .await;
    assert!(result.is_err());
    assert_eq!(
        transport.0.load(Ordering::SeqCst),
        2,
        "stop at first rejection"
    );
    assert_eq!(
        types(&events),
        [
            "bookworm.email_started",
            "bookworm.smtp_accepted",
            "bookworm.email_failed"
        ]
    );
    assert!(
        events[2]["fields"]["error"]
            .as_str()
            .unwrap()
            .contains("stub SMTP rejected message")
    );
}

#[sqlx::test(migrator = "crate::MIGRATOR")]
async fn no_reads_skips_email_without_needing_smtp_configuration(pool: sqlx::PgPool) {
    let (result, events) = capture(send_weekly_email(AppState::for_testing(pool))).await;
    result.unwrap();
    assert_eq!(
        types(&events),
        ["bookworm.email_started", "bookworm.email_skipped"]
    );
    let skip = events
        .iter()
        .find(|event| event["fields"]["event_type"] == "bookworm.email_skipped")
        .unwrap();
    assert_eq!(skip["fields"]["reason"], "no_reads");
}

#[test]
fn empty_and_malformed_recipient_lists_are_errors() {
    for value in ["", " , , ", "not an email"] {
        assert!(parse_recipients(value).is_err());
    }
    assert_eq!(parse_recipients(" , one@example.test, ").unwrap().len(), 1);
}

/// An environment holding only `vars`.
fn env_with(
    vars: &[(&'static str, &str)],
) -> impl Fn(&str) -> std::result::Result<String, VarError> {
    let vars: std::collections::HashMap<String, String> = vars
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    move |name| vars.get(name).cloned().ok_or(VarError::NotPresent)
}

/// The error for otherwise valid settings, with `name` changed. Checks that
/// none of the made-up addresses is in it.
fn settings_error(
    name: &str,
    changed: &std::result::Result<String, VarError>,
) -> color_eyre::Report {
    let valid = env_with(&[
        ("SMTP_HOST", "smtp.example.test"),
        ("WEEKLY_EMAIL_RECIPIENTS", "reader@example.test"),
        ("SMTP_FROM", "Books <books@example.test>"),
    ]);
    check_settings(&valid).expect("the unchanged settings are valid");
    let error = check_settings(&|key: &str| {
        if key == name {
            changed.clone()
        } else {
            valid(key)
        }
    })
    .expect_err("an invalid setting was accepted");
    for text in [format!("{error:#}"), format!("{error:?}")] {
        assert!(!text.contains("example"), "{name} leaked");
    }
    error
}

#[tokio::test]
async fn without_setec_the_login_comes_from_both_variables() {
    let pool = crate::db_pool_options()
        .connect_lazy("postgres://nobody@127.0.0.1:9/none")
        .unwrap();
    let state = AppState::for_testing(pool);
    let env = env_with(&[("SMTP_USERNAME", "name"), ("SMTP_PASSWORD", "pass")]);
    let credentials = smtp_credentials(&state, &env).unwrap();
    assert_eq!(credentials, Credentials::new("name".into(), "pass".into()));

    for (present, missing) in [
        ("SMTP_PASSWORD", "SMTP_USERNAME must be set"),
        ("SMTP_USERNAME", "SMTP_PASSWORD must be set"),
    ] {
        let error = smtp_credentials(&state, &env_with(&[(present, "x")]))
            .expect_err("a missing variable was accepted");
        assert_eq!(error.to_string(), missing);
    }
}

#[test]
fn settings_pass_without_a_from_address() {
    check_settings(&env_with(&[
        ("SMTP_HOST", "smtp.example.test"),
        (
            "WEEKLY_EMAIL_RECIPIENTS",
            "one@example.test, Two <two@example.test>",
        ),
    ]))
    .unwrap();
}

#[test]
fn a_bad_smtp_host_is_named() {
    let malformed = "SMTP_HOST must be a host name without a scheme or port";
    for (value, expected) in [
        ("", "SMTP_HOST must be set"),
        (" \t", "SMTP_HOST must be set"),
        ("smtp.example.test:587", malformed),
        ("smtp://smtp.example.test", malformed),
        ("smtp..example.test", malformed),
        (" smtp.example.test", malformed),
    ] {
        let error = settings_error("SMTP_HOST", &Ok(value.to_owned()));
        assert_eq!(format!("{error:#}"), expected, "{value:?}");
    }
    let error = settings_error("SMTP_HOST", &Err(VarError::NotPresent));
    assert_eq!(format!("{error:#}"), "SMTP_HOST must be set");
}

#[test]
fn bad_recipients_are_named() {
    for (value, expected) in [
        (
            "",
            "WEEKLY_EMAIL_RECIPIENTS must contain at least one address",
        ),
        (
            " , ",
            "WEEKLY_EMAIL_RECIPIENTS must contain at least one address",
        ),
        (
            "reader@example.test, not-an-example",
            "Invalid recipient address in WEEKLY_EMAIL_RECIPIENTS",
        ),
    ] {
        let error = settings_error("WEEKLY_EMAIL_RECIPIENTS", &Ok(value.to_owned()));
        assert_eq!(error.to_string(), expected, "{value:?}");
    }
    let error = settings_error("WEEKLY_EMAIL_RECIPIENTS", &Err(VarError::NotPresent));
    assert_eq!(format!("{error:#}"), "WEEKLY_EMAIL_RECIPIENTS must be set");
}

#[test]
fn a_bad_from_address_is_named() {
    let error = settings_error("SMTP_FROM", &Ok("not-an-example".to_owned()));
    assert_eq!(error.to_string(), "Invalid SMTP_FROM address");
}

#[test]
fn settings_that_are_not_unicode_are_named_and_not_shown() {
    use std::os::unix::ffi::OsStringExt as _;
    let value = std::ffi::OsString::from_vec(b"reader@example.test\xff".to_vec());
    for (name, expected) in [
        ("SMTP_HOST", "SMTP_HOST must be set"),
        (
            "WEEKLY_EMAIL_RECIPIENTS",
            "WEEKLY_EMAIL_RECIPIENTS must be set",
        ),
        ("SMTP_FROM", "Invalid SMTP_FROM address"),
    ] {
        let error = settings_error(name, &Err(VarError::NotUnicode(value.clone())));
        assert_eq!(format!("{error:#}"), expected);
    }
}
