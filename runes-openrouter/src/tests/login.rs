use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::digest;

/// The mock browser follows only the loopback callback; never contact the real login service.
async fn browser_login(
    provider: &Provider,
    approve: bool,
    expected_stages: &[&str],
) -> (Result<Value>, String) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut url = Some(tx);
    let mut stages = expected_stages.iter();
    let login = provider.login(7, |line| {
        let msg: Value = serde_json::from_str(&line).unwrap();
        if let Some(tx) = url.take() {
            assert_eq!(msg["method"], "provider/login_url");
            assert_eq!(msg["params"]["id"], 7);
            tx.send(msg["params"]["url"].as_str().unwrap().to_owned())
                .unwrap();
        } else {
            let stage = stages.next().expect("unexpected login notification");
            assert_eq!(
                msg,
                json!({"jsonrpc":"2.0", "method":"provider/login_progress",
                       "params":{"id":7,"stage":stage}})
            );
        }
    });
    let browser = async {
        let url = reqwest::Url::parse(&rx.await.unwrap()).unwrap();
        assert_eq!(url.origin().ascii_serialization(), "https://openrouter.ai");
        assert_eq!(url.path(), "/auth");
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["code_challenge_method"], "S256");
        assert!(!query.contains_key("code_verifier"));
        let mut callback = reqwest::Url::parse(&query["callback_url"]).unwrap();
        assert_eq!(callback.host_str(), Some("localhost"));
        callback.set_host(Some("127.0.0.1")).unwrap();
        if approve {
            callback
                .query_pairs_mut()
                .append_pair("code", "temporary")
                .append_pair("state", &query["state"]);
        } else {
            callback
                .query_pairs_mut()
                .append_pair("error", "access_denied");
        }
        let response = reqwest::get(callback).await.unwrap();
        assert_eq!(response.status().is_success(), approve);
        query["code_challenge"].to_string()
    };
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(login, browser)
    })
    .await
    .unwrap();
    assert_eq!(stages.next(), None, "missing login notification");
    result
}

#[tokio::test]
async fn pkce_catalog_and_logout_do_not_expose_the_key() {
    let (fixture, server) = mock(vec![
        Step { path:"/auth/keys",status:200,response:json!({"key":"mock-user-key"}).to_string() },
        Step { path:"/models/user",status:200,response:json!({"data":[
            {"id":"vendor/model:free","context_length":64000,"top_provider":{"max_completion_tokens":8192},"supported_parameters":["tools"]},
            {"id":"vendor/chat","supported_parameters":["temperature"]},
            {"id":"vendor/model:free"}, {"id":"bad\nname"}, {"id":"openrouter/free"}
        ]}).to_string() },
    ]).await;
    let p = &fixture.0;
    let (result, challenge) = browser_login(
        p,
        true,
        &[
            "callback_validated",
            "exchanging_code_for_key",
            "fetching_models",
            "filtering_models",
            "saving_credentials",
        ],
    )
    .await;
    assert_eq!(
        result.unwrap(),
        json!({"model_ids":["vendor/model:free","openrouter/free"]})
    );
    let calls = server.await.unwrap();
    let exchange = &calls[0];
    assert_eq!(exchange["code"], "temporary");
    assert_eq!(exchange["code_challenge_method"], "S256");
    let verifier = exchange["code_verifier"].as_str().unwrap();
    assert_eq!(
        URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, verifier.as_bytes())),
        challenge
    );
    let init = p.registration();
    assert!(!init.to_string().contains("mock-user-key"));
    let first = &init["providers"][0]["models"][0];
    assert_eq!(first["context_tokens"], 64000);
    assert_eq!(first["output_tokens"], 8192);
    let params = json!({"provider":"openrouter"});
    assert!(p
        .request(false, 1, "provider/logout", params.clone())
        .await
        .is_err());
    for _ in 0..2 {
        assert_eq!(
            p.request(true, 2, "provider/logout", params.clone())
                .await
                .unwrap(),
            json!({})
        );
    }
    assert!(p.store.read().unwrap().key.is_none());
    assert!(p.registration()["providers"][0].get("models").is_none());
    let result = p
        .request(
            false,
            3,
            "provider/stream",
            json!({"provider":"openrouter","model":"vendor/model:free","messages":[],"tools":[]}),
        )
        .await;
    assert_eq!(result.unwrap_err(), LOGIN);
}

#[tokio::test]
async fn older_engines_receive_only_the_login_url_before_the_result() {
    let (mut fixture, server) = mock(vec![
        Step {
            path: "/auth/keys",
            status: 200,
            response: json!({"key":"mock-user-key"}).to_string(),
        },
        Step {
            path: "/models/user",
            status: 200,
            response: json!({"data":[{"id":"vendor/model"}]}).to_string(),
        },
    ])
    .await;
    fixture.0.login_progress = false;
    assert!(browser_login(&fixture.0, true, &[]).await.0.is_ok());
    server.await.unwrap();
}

#[tokio::test]
async fn denial_or_exchange_error_preserves_the_previous_key() {
    let (fixture, server) = mock(vec![Step {
        path: "/auth/keys",
        status: 400,
        response: "sensitive error detail".into(),
    }])
    .await;
    let p = &fixture.0;
    p.store.update(Some(record())).await.unwrap();
    assert!(browser_login(p, false, &[]).await.0.is_err());
    let error = browser_login(p, true, &["callback_validated", "exchanging_code_for_key"])
        .await
        .0
        .unwrap_err();
    assert!(!error.contains("sensitive"));
    assert_eq!(
        p.store.read().unwrap().key.as_deref(),
        Some("mock-user-key")
    );
    server.await.unwrap();
    let result = p
        .request(
            true,
            1,
            "provider/logout",
            json!({"provider":"openrouter","revoke":true}),
        )
        .await
        .unwrap();
    assert_eq!(result["revoked"], false);
    assert!(p.store.read().unwrap().key.is_none());
}
