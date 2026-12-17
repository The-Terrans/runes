//! Offline tests: synthetic credentials, temporary HOME equivalents and loopback services only.

mod login;
mod responses;

use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::*;

struct Fixture(Provider);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0.store.0);
    }
}

struct Step {
    path: &'static str,
    contains: &'static str,
    status: u16,
    body: String,
}

fn step(path: &'static str, contains: &'static str, body: Value) -> Step {
    Step {
        path,
        contains,
        status: 200,
        body: body.to_string(),
    }
}

async fn mock(steps: Vec<Step>) -> (Fixture, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Service::local(format!("http://{}", listener.local_addr().unwrap()));
    let dir = std::env::temp_dir().join(format!("runes-chatgpt-{}", identity::random().unwrap()));
    let store = Store(dir);
    let task = tokio::spawn(async move {
        for step in steps {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut headers).await.unwrap() > 0);
            }
            let len = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .map(|s| s.parse().unwrap())
                .unwrap_or(0);
            let mut body = vec![0; len];
            reader.read_exact(&mut body).await.unwrap();
            assert_eq!(headers.split_whitespace().nth(1), Some(step.path));
            assert!(
                headers.contains(step.contains)
                    || String::from_utf8_lossy(&body).contains(step.contains)
            );
            let response = format!(
                "HTTP/1.1 {} mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                step.status,
                step.body.len(),
                step.body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    (Fixture(Provider { service, store }), task)
}

fn token() -> Value {
    json!({"access_token":"new-access", "refresh_token":"rotated", "token_type":"Bearer",
        "scope":"openid chatgpt.tokens.use.direct", "expires_in":3600})
}

async fn signed_in(provider: &Provider, expires: u64) {
    let mut state = provider.store.lock().await.unwrap();
    state.account.host = identity::host_id().unwrap();
    state.account.client_id = Some("issued".into());
    state.account.session = Some(store::Session {
        access: "old-access".into(),
        refresh: "original".into(),
        expires,
        scope: "chatgpt.tokens.use.direct".into(),
    });
    state.save().unwrap();
}

#[tokio::test]
async fn refresh_is_serialized_across_process_locks_and_rotation_survives_restart() {
    let (fixture, server) = mock(vec![
        step(
            "/api/accounts/oauth/token",
            "refresh_token=original",
            token(),
        ),
        step("/responses", "Bearer new-access", json!({})),
        step("/responses", "Bearer new-access", json!({})),
        step("/api/accounts/oauth/revoke", "token=rotated", json!({})),
    ])
    .await;
    let provider = &fixture.0;
    signed_in(provider, 0).await;
    let body = json!({});
    let (a, b) = tokio::join!(provider.open(&body), provider.open(&body));
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(
        provider.store.read().unwrap().session.unwrap().refresh,
        "rotated"
    );
    assert_eq!(provider.logout(true).await.unwrap()["revoked"], true);
    assert!(provider.store.read().unwrap().session.is_none());
    assert_eq!(
        provider.logout(true).await.unwrap()["already_signed_out"],
        true
    );
    server.await.unwrap();
}

#[tokio::test]
async fn refresh_retries_a_401_only_once_and_never_echoes_the_response() {
    let (fixture, server) = mock(vec![
        Step {
            status: 401,
            ..step("/responses", "Bearer old-access", json!("sensitive"))
        },
        step("/api/accounts/oauth/token", "client_id=issued", token()),
        Step {
            status: 401,
            ..step("/responses", "Bearer new-access", json!("sensitive"))
        },
    ])
    .await;
    signed_in(&fixture.0, service::now() + 3600).await;
    assert_eq!(fixture.0.open(&json!({})).await.unwrap_err(), LOGIN);
    server.await.unwrap();
}

#[tokio::test]
async fn failed_remote_revocation_still_clears_the_local_session() {
    let (fixture, server) = mock(vec![Step {
        status: 503,
        ..step(
            "/api/accounts/oauth/revoke",
            "token_type_hint=refresh_token",
            json!("sensitive"),
        )
    }])
    .await;
    signed_in(&fixture.0, 0).await;
    assert_eq!(
        fixture.0.logout(true).await.unwrap(),
        json!({"revoked":false})
    );
    assert_eq!(fixture.0.open(&json!({})).await.unwrap_err(), LOGIN);
    server.await.unwrap();
}

#[tokio::test]
async fn storage_rejects_unsafe_modes_and_symlinks() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let (fixture, _) = mock(vec![]).await;
    signed_in(&fixture.0, 0).await;
    let store = &fixture.0.store;
    let path = store.0.join("chatgpt.json");
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.read().is_err());
    std::fs::remove_file(&path).unwrap();
    symlink(store.0.join("chatgpt.lock"), &path).unwrap();
    assert!(store.read().is_err());
}
