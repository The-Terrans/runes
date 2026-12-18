use super::*;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use runes_protocol::ui::CommandInfo;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[tokio::test]
async fn login_routes_as_a_command_and_discards_the_link_on_completion() {
    let (client, server) = UnixStream::pair().unwrap();
    let (client, mut incoming) = Client::start(client);
    let mut ui = Loop {
        client,
        sent: HashMap::new(),
        quit_by: None,
    };
    let mut app = App::new();
    app.commands.push(CommandInfo {
        name: "login".into(),
        from: "runes".into(),
        description: "Sign in".into(),
        args: Some("[provider]".into()),
    });
    let (reader, mut writer) = server.into_split();
    let mut lines = BufReader::new(reader).lines();
    for provider in ["", "mock"] {
        app.paste(&format!("/login {provider}"));
        let action = app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        ui.act(&mut app, action);
        let line = lines.next_line().await.unwrap().unwrap();
        let cmd: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(cmd["method"], "command");
        assert_eq!(cmd["params"], json!({"name":"login", "args":provider}));
        let id = cmd["id"].as_u64().unwrap();
        assert!(app.busy.is_some());
        let url = "https://example.org/login?state=private";
        for request in [id + 10, id] {
            let msg = json!({"jsonrpc":"2.0", "method":"ui/login_url",
                "params":{"id":request, "provider":"mock", "url":url}});
            writer
                .write_all(format!("{msg}\n").as_bytes())
                .await
                .unwrap();
            ui.on_incoming(&mut app, incoming.recv().await.unwrap());
            assert_eq!(
                app.entries
                    .iter()
                    .any(|e| matches!(e, Entry::LoginUrl(text) if text.contains(url))),
                request == id
            );
        }
        assert_eq!(
            app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Action::Cancel
        );
        ui.on_incoming(
            &mut app,
            Incoming::Reply {
                id,
                result: if provider.is_empty() {
                    Err("login cancelled".into())
                } else {
                    Ok(json!({"text":"Signed in to mock."}))
                },
            },
        );
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::LoginUrl(_))));
        assert!(app.busy.is_none());
    }
}
