//! The Eyes websocket transport uses rustls's process-wide provider, which the
//! binary has to install because two providers are linked.

use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt as _, net::TcpListener, process::Command, time::timeout};
use uuid::Uuid;

/// The first byte of a TLS handshake record.
const TLS_HANDSHAKE: u8 = 0x16;

#[tokio::test]
async fn the_eyes_websocket_starts_tls() {
    for transport in ["websocket", "ws", "WebSocket"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // sqlx retries the closed database port for 30 seconds, which keeps
        // the app alive without a database.
        let mut app = Command::new(env!("CARGO_BIN_EXE_bookworm"))
            .env_clear()
            .env("JSON_LOGS", "1")
            .env("EYES_TRANSPORT", transport)
            .env("EYES_ORG_ID", Uuid::new_v4().to_string())
            .env("EYES_APP_ID", Uuid::new_v4().to_string())
            .env("EYES_URL", format!("https://127.0.0.1:{port}"))
            .env("DATABASE_URL", "postgres://nobody@127.0.0.1:9/none")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // Without a provider the connection closes before sending anything.
        let first_byte = timeout(Duration::from_secs(20), async {
            let (mut connection, _) = listener.accept().await?;
            connection.read_u8().await
        })
        .await
        .unwrap_or_else(|_| panic!("{transport}: nothing was sent"))
        .unwrap_or_else(|error| panic!("{transport}: no TLS handshake: {error}"));
        assert_eq!(first_byte, TLS_HANDSHAKE, "{transport}");
        app.kill().await.unwrap();
    }
}
