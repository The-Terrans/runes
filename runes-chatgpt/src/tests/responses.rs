use super::*;
use runes_protocol::Msg;

fn request(messages: Vec<Msg>) -> Request {
    Request {
        provider: "chatgpt".into(),
        model: "example".into(),
        messages,
        tools: vec![
            json!({"type":"function","function":{"name":"read","parameters":{"type":"object"}}}),
        ],
    }
}

#[tokio::test]
async fn a_streamed_call_round_trips_with_its_signature_and_usage() {
    let item = json!({"type":"function_call", "name":"read", "id":"fc_1", "call_id":"c1", "arguments":"{\"path\":\"a\"}"});
    let events = [
        json!({"type":"response.output_text.delta","delta":"café"}),
        json!({"type":"response.function_call_arguments.delta","delta":"{\"path\":"}),
        json!({"type":"response.output_item.done","item":{"type":"reasoning","id":"r1","encrypted_content":"opaque"}}),
        json!({"type":"response.output_item.done","item":item}),
        json!({"type":"response.completed","response":{"usage":{"input_tokens":21,"output_tokens":5}}}),
    ];
    let body: String = events
        .iter()
        .map(|e| format!("data: {e}\r\n\r\n"))
        .collect();
    let (fixture, server) = mock(vec![Step {
        path: "/responses",
        contains: "Bearer old-access",
        status: 200,
        body,
    }])
    .await;
    signed_in(&fixture.0, service::now() + 3600).await;
    let mut messages = vec![Msg::system("instructions"), Msg::user("hello")];
    let data = wire::body(request(messages.clone())).unwrap();
    assert_eq!(data["instructions"], "instructions");
    assert_eq!(data["input"][0]["type"], "additional_tools");
    assert_eq!(data["input"][0]["tools"][0]["name"], "read");
    assert_eq!(data["store"], false);
    assert_eq!(data["stream"], true);
    let response = fixture.0.open(&data).await.unwrap();
    let mut text = String::new();
    let result = stream::read(response, |e| {
        if let Update::Text(t) = e {
            text.push_str(t)
        }
    })
    .await
    .unwrap();
    assert_eq!(text, "café");
    assert_eq!(result.usage.unwrap().total(), 26);
    assert_eq!(result.calls.len(), 1);
    messages.push(Msg {
        extra: result.extra,
        ..Msg::assistant(text, result.calls)
    });
    messages.push(Msg::tool("c1", "contents"));
    let replay = wire::body(request(messages)).unwrap();
    let input = &replay["input"];
    assert_eq!(input[2]["encrypted_content"], "opaque");
    assert_eq!(input[4]["id"], "fc_1");
    assert_eq!(input[4]["call_id"], "c1");
    assert_eq!(
        input[5],
        json!({"type":"function_call_output","call_id":"c1","output":"contents"})
    );
    server.await.unwrap();
}

#[test]
fn incomplete_calls_never_reach_the_agent() {
    let data = json!({"output":[{"type":"function_call", "arguments":"{"}]});
    assert!(wire::finish(&data, false).is_err());
    let (_, reply) = wire::finish(&data, true).unwrap();
    assert!(reply.calls.is_empty() && reply.cut_off.is_some());
}

#[tokio::test]
async fn a_dropped_stream_is_not_a_completed_reply() {
    let (fixture, server) = mock(vec![Step {
        path: "/responses",
        contains: "Bearer old-access",
        status: 200,
        body: "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n".into(),
    }])
    .await;
    signed_in(&fixture.0, service::now() + 3600).await;
    let response = fixture.0.open(&json!({})).await.unwrap();
    assert!(stream::read(response, |_| {}).await.is_err());
    server.await.unwrap();
}
