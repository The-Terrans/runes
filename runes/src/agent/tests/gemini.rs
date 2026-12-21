//! Whole turns against a fake Gemini server (the fake provider ignores the path).

use super::*;
use crate::config::Kind;
use crate::models::Known;

fn chunk(parts: Value) -> Frame {
    frame(json!({"candidates": [{"content": {"role": "model", "parts": parts}}]}))
}

fn done(prompt: u64) -> Frame {
    frame(json!({"candidates": [{"finishReason": "STOP"}],
                 "usageMetadata": {"promptTokenCount": prompt, "candidatesTokenCount": 5}}))
}

async fn agent(
    url: &str,
    model: &str,
    name: &str,
    history: Vec<Msg>,
) -> (Agent, mpsc::UnboundedReceiver<Event>, PathBuf) {
    let dir = tmp(name);
    let mut cfg = Config::openai(url, "AIza", model);
    cfg.provider = "gemini".into();
    cfg.kind = Kind::Gemini;
    cfg.models = Known::lookup(Kind::Gemini, url, "AIza", model, None);
    let session = Session::create_in(&dir.join("sessions"), &cfg.spec(), &dir)
        .await
        .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    (
        Agent::new(Some(cfg), history, dir.clone(), session, Host::empty(tx)),
        rx,
        dir,
    )
}

#[tokio::test]
async fn a_multi_step_tool_turn_sends_each_signature_back_on_its_part() {
    let replies = vec![
        vec![
            chunk(
                json!([{"functionCall": {"name": "read", "args": {"path": "note.txt"}, "id": "fc1"},
                          "thoughtSignature": "SIG1"}]),
            ),
            done(100),
        ],
        vec![
            chunk(
                json!([{"functionCall": {"name": "read", "args": {"path": "note.txt"}},
                          "thoughtSignature": "SIG2"}]),
            ),
            done(150),
        ],
        vec![
            chunk(json!([{"text": "It says hi."}])),
            chunk(json!([{"text": "", "thoughtSignature": "SIG3"}])),
            done(200),
        ],
    ];
    let models = json!({"name": "models/gemini-3-pro", "inputTokenLimit": 1048576,
                        "outputTokenLimit": 65536, "thinking": true});
    let (url, seen) = fake_provider_with_models(replies, Some(models)).await;
    let (mut agent, mut rx, dir) = agent(&url, "gemini-3-pro", "gemini-steps", Vec::new()).await;
    std::fs::write(dir.join("note.txt"), "hi\n").unwrap();

    agent.prompt("read it twice", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut rx)), Outcome::Done);

    let seen = seen.lock().unwrap().clone();
    assert!(
        seen[0].get("generationConfig").is_none(),
        "no thinking or limit settings"
    );
    assert!(seen[0]["systemInstruction"]["parts"][0]["text"]
        .as_str()
        .unwrap()
        .contains("runes"));
    assert!(seen[0]["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"].is_object());

    let contents = seen[2]["contents"].as_array().unwrap();
    assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "SIG1");
    assert_eq!(contents[1]["parts"][0]["functionCall"]["id"], "fc1");
    assert_eq!(contents[2]["parts"][0]["functionResponse"]["name"], "read");
    assert_eq!(contents[2]["parts"][0]["functionResponse"]["id"], "fc1");
    // The second call came without an id: one was made up, and the result matches it.
    let made_up = contents[3]["parts"][0]["functionCall"]["id"]
        .as_str()
        .unwrap();
    assert!(made_up.starts_with("read_"), "{made_up}");
    assert_eq!(contents[3]["parts"][0]["thoughtSignature"], "SIG2");
    assert_eq!(contents[4]["parts"][0]["functionResponse"]["id"], made_up);

    // The final text's signature is saved for the next turn.
    let (resumed, msgs) = Session::resume(agent.session.path()).await.unwrap();
    let last = msgs.last().unwrap();
    assert_eq!(last.extra, Some(json!({"thoughtSignature": "SIG3"})));
    assert_eq!(resumed.history().last_usage.unwrap().prompt_tokens, 200);
}

#[tokio::test]
async fn another_model_gets_no_signatures_and_the_placeholder_instead() {
    let call = ToolCall {
        id: "fc1".into(),
        kind: "function".into(),
        function: provider::Function {
            name: "read".into(),
            arguments: r#"{"path":"a"}"#.into(),
        },
        extra: Some(json!({"thoughtSignature": "SIG1"})),
    };
    let from_3_pro = Msg {
        provider: Some("gemini".into()),
        model: Some("gemini-3-pro".into()),
        extra: Some(json!({"thoughtSignature": "TEXT"})),
        ..Msg::assistant("Reading.".into(), vec![call])
    };
    let history = vec![Msg::user("read a"), from_3_pro, Msg::tool("fc1", "A")];
    let (url, seen) = fake_provider(vec![vec![chunk(json!([{"text": "A."}])), done(10)]]).await;
    let (mut agent, mut rx, _) = agent(&url, "gemini-3-flash", "gemini-switch", history).await;

    agent.prompt("and?", never_cancel()).await;
    assert_eq!(outcome(&drain(&mut rx)), Outcome::Done);
    let parts = seen.lock().unwrap()[0]["contents"][1]["parts"].clone();
    assert_eq!(
        parts[0],
        json!({"text": "Reading."}),
        "text signature dropped"
    );
    assert_eq!(
        parts[1]["thoughtSignature"], "skip_thought_signature_validator",
        "Google's placeholder for a call this model didn't write"
    );
}
