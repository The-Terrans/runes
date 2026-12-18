//! End-to-end provider tests use a loopback OpenRouter substitute and private temp directories.

mod chat;
mod login;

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
    status: u16,
    response: String,
}

async fn mock(steps: Vec<Step>) -> (Fixture, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Service::local(format!("http://{}", listener.local_addr().unwrap()));
    let dir = std::env::temp_dir().join(format!("runes-openrouter-{}", browser::random().unwrap()));
    let store = Store(dir);
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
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
            assert_eq!(headers.split_whitespace().nth(1), Some(step.path));
            if step.path == "/auth/keys" {
                assert!(!headers.contains("authorization:"));
            } else {
                assert!(headers.contains("authorization: Bearer mock-user-key"));
            }
            let len = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .map(|s| s.parse().unwrap())
                .unwrap_or(0);
            let mut body = vec![0; len];
            reader.read_exact(&mut body).await.unwrap();
            requests.push(if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            });
            let reply = format!(
                "HTTP/1.1 {} fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                step.status,
                step.response.len(),
                step.response
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
        requests
    });
    let provider = Provider {
        service,
        store,
        login_progress: true,
    };
    (Fixture(provider), task)
}

fn record() -> Record {
    Record {
        revision: 0,
        key: Some("mock-user-key".into()),
        models: vec![runes_protocol::provider::Model {
            id: "vendor/model:free".into(),
            info: Default::default(),
        }],
    }
}

#[tokio::test]
async fn a_late_login_cannot_undo_logout() {
    let (fixture, _) = mock(vec![]).await;
    let store = &fixture.0.store;
    let pending = record();
    assert!(!store.update(None).await.unwrap());
    assert!(store.update(Some(pending)).await.is_err());
    assert!(store.read().unwrap().key.is_none());
}

#[tokio::test]
async fn private_files_reject_unsafe_modes_and_symlinks() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let (fixture, _) = mock(vec![]).await;
    let store = &fixture.0.store;
    store.update(Some(record())).await.unwrap();
    let path = store.0.join("openrouter.json");
    assert_eq!(
        store.0.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.read().is_err());
    std::fs::remove_file(&path).unwrap();
    symlink(store.0.join("openrouter.lock"), path).unwrap();
    assert!(store.read().is_err());
}
