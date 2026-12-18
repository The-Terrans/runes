use super::*;

fn params() -> Value {
    json!({"provider":"openrouter", "model":"vendor/model:free", "messages":[
        {"role":"system","content":"instructions"},
        {"role":"assistant","content":"previous","provider":"foreign","model":"other","extra":{"reasoning_details":["private"]}},
        {"role":"user","content":"read the file"}
    ],"tools":[{"type":"function","function":{"name":"read","parameters":{"type":"object"}}}]})
}

fn frames(events: &[Value]) -> String {
    let mut data: String = events.iter().map(|v| format!("data: {v}\n\n")).collect();
    data.push_str("data: [DONE]\n\n");
    data
}

#[tokio::test]
async fn fragmented_tool_calls_and_reasoning_round_trip() {
    let response = frames(&[
        json!({"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","data":"opaque"}],"tool_calls":[
            {"index":1,"id":"b","function":{"name":"read","arguments":"{}"}},
            {"index":0,"id":"a","function":{"name":"re","arguments":"{\"path\":"}}
        ]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"ad","arguments":"\"file\"}"}}]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":42,"completion_tokens":9}}),
    ]);
    let (fixture, server) = mock(vec![Step {
        path: "/chat/completions",
        status: 200,
        response,
    }])
    .await;
    let p = &fixture.0;
    p.store.update(Some(record())).await.unwrap();
    let result = p
        .request(false, 7, "provider/stream", params())
        .await
        .unwrap();
    let requests = server.await.unwrap();
    let first = &requests[0];
    assert_eq!(first["model"], "vendor/model:free");
    assert_eq!(first["tools"][0]["function"]["name"], "read");
    assert_eq!(first["stream"], true);
    assert!(!first.to_string().contains("private"));
    assert_eq!(result["calls"][0]["id"], "a");
    assert_eq!(result["calls"][1]["id"], "b");
    assert_eq!(
        result["calls"][0]["function"],
        json!({"name":"read","arguments":"{\"path\":\"file\"}"})
    );
    assert_eq!(result["usage"]["completion_tokens"], 9);
    let mut second = params();
    second["messages"] = json!([
        {"role":"assistant", "provider":"openrouter", "model":"vendor/model:free", "extra":result["extra"], "tool_calls":result["calls"]},
        {"role":"tool","tool_call_id":"a","content":"result"}
    ]);
    let replay = wire::body(serde_json::from_value(second).unwrap());
    assert_eq!(
        replay["messages"][0]["reasoning_details"][0]["data"],
        "opaque"
    );
    assert_eq!(replay["messages"][1]["tool_call_id"], "a");
    assert!(replay["messages"][0].get("provider").is_none());
}

#[tokio::test]
async fn errors_and_truncation_do_not_execute_partial_calls_or_leak_the_body() {
    let bad = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"read","arguments":"{"}}]}}]});
    let done = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
    let cutoff = json!({"choices":[{"delta":{},"finish_reason":"length"}]});
    let cases = [
        (401, "private".into()),
        (402, "private".into()),
        (200, frames(&[json!({"error":{"message":"private"}})])),
        (200, format!("data: {bad}\n\n")),
        (200, frames(&[bad.clone(), done])),
        (200, frames(&[bad, cutoff])),
    ];
    let (fixture, server) = mock(
        cases
            .into_iter()
            .map(|(status, response)| Step {
                path: "/chat/completions",
                status,
                response,
            })
            .collect(),
    )
    .await;
    let p = &fixture.0;
    p.store.update(Some(record())).await.unwrap();
    for id in 0..5 {
        let err = p
            .request(false, id, "provider/stream", params())
            .await
            .unwrap_err();
        assert!(!err.contains("private"));
        if id == 0 {
            assert_eq!(err, LOGIN);
        }
        if id == 1 {
            assert!(err.contains("credits"));
        }
    }
    let result = p
        .request(false, 6, "provider/stream", params())
        .await
        .unwrap();
    assert_eq!(result["calls"], json!([]));
    assert!(result["cut_off"].is_string());
    server.await.unwrap();
}

#[test]
fn trailing_usage_chunks_with_empty_delta_fields_are_accepted_but_late_content_is_rejected() {
    let mut reply = wire::Reply::default();
    let mut text = String::new();
    let mut send = |u: wire::Update<'_>| {
        if let wire::Update::Text(s) = u {
            text.push_str(s);
        }
    };
    reply
        .apply(
            json!({"choices":[{"delta":{"role":"assistant","content":"Hi"},"finish_reason":""}]}),
            &mut send,
        )
        .unwrap();
    reply
        .apply(
            json!({"choices":[{"delta":{"role":"assistant","content":"!"},"finish_reason":"stop"}]}),
            &mut send,
        )
        .unwrap();
    // OpenRouter often sends assistant role + empty content/null reasoning on the trailing usage chunk.
    reply
        .apply(
            json!({"choices":[{"delta":{"role":"assistant","content":"","reasoning":null},"finish_reason":null}],
                   "usage":{"prompt_tokens":15,"completion_tokens":4}}),
            &mut send,
        )
        .unwrap();
    // Usage-only tail with omitted choices and repeated finish_reason are also harmless.
    reply
        .apply(
            json!({"choices":[{"delta":{"role":"assistant","content":""},"finish_reason":"stop"}]}),
            &mut send,
        )
        .unwrap();
    reply
        .apply(
            json!({"usage":{"prompt_tokens":15,"completion_tokens":5}}),
            &mut send,
        )
        .unwrap();

    // Late content or conflicting finish_reason after finish must still fail.
    assert!(reply
        .apply(
            json!({"choices":[{"delta":{"content":"late"},"finish_reason":null}]}),
            &mut send,
        )
        .is_err());
    assert!(reply
        .apply(
            json!({"choices":[{"delta":{},"finish_reason":"content_filter"}]}),
            &mut send,
        )
        .is_err());

    assert_eq!(text, "Hi!");
    let done = reply.finish().unwrap();
    assert_eq!(done.usage.unwrap().total(), 20);
}
