use super::*;
use crate::browser::{Attempt, Grant};

// Signed once with a discarded, test-only RSA key. No user data or usable credentials.
const PUBLIC_N: &str = "07IsKimVsNmZUbj7ughHpVdBd8iSch9XA1mHTgJ2dArRuHrHpvSNMaDXkIJ0Ccgr_jkAJWgKDusIU6Q22pwzaRap4jsnDbrR3IpjOs5-hzGRTmxq1-HfvdzGG55DALC4Kc9-OY__PN0WjACEP2L8FqyErEDUQAoFCj0YLGUZ7_xKQbcaIzlIRKduN10Zlz2tTBDsUBecv16VgU7nZk08QbfXr_7gPQ-8lD5mUhkcoV6Q22miG00k3FITBI98J4RRer89yRBOEFt0qaMuBHStKwSFGMb78N4tsY_7ImYT239VDNPFjweWl_6LlPrLVqA--s4ZI6Xk17zFow9RC7TheQ";
const SIGNED: &str = concat!(
    "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3QifQ.",
    "eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsInN1YiI6Im1vY2siLCJhdWQiOiJpc3N1ZWQiLCJpYXQiOjE3NTAwMDAwMDAsImV4cCI6NDEwMjQ0NDgwMCwibm9uY2UiOiJmaXh0dXJlIn0.",
    "c__vlMxDYiI6SYHrZXOJuzh6AfVS_bewcCSf2aQ44qjLu33o09_vc-4ZXEQNLFX4Fw_jkj0cV4SoP8iC0XDeevSnxhUrlFXDpD_gmQMXU8O_6l5q0vYVeTg5tWFNVpt4dgEdkAmb8ptqlQ3pp_QgDX21v_c5kcYc8DxNmwT_K9JMeYQwrS74uGFy6ficl92hN0wpVZlvifKWOA1AEbn3eFy512lb_mchXxj4nwzULLFbp60AzO_uFD4Rt8j2zIKpE3f1Asym8ENNG12bh5y2c227b0bLvpt0wq3VCUsMU0Ysl_W45Rn_WOfjf4W1TPy8XXPTowFiYBUrPdI8TtHMUQ"
);

fn keys() -> Value {
    json!({"keys":[{"kid":"test", "alg":"RS256", "kty":"RSA", "e":"AQAB", "n":PUBLIC_N}]})
}

#[test]
fn signed_identity_requires_a_valid_signature_nonce_audience_and_expiry() {
    let check = |token: &str, client: &str, nonce: &str, now| {
        identity::verify(token, &keys(), client, nonce, now)
    };
    let now = 1_800_000_000;
    assert_eq!(check(SIGNED, "issued", "fixture", now).unwrap(), "mock");
    assert!(check(&SIGNED.replace(".c__v", ".a__v"), "issued", "fixture", now).is_err());
    assert!(check(SIGNED, "different", "fixture", now).is_err());
    assert!(check(SIGNED, "issued", "different", now).is_err());
    assert!(check(SIGNED, "issued", "fixture", 4_102_444_800).is_err());
}

#[tokio::test]
async fn loopback_login_verifies_grant_filters_models_and_logs_out_offline() {
    let mut tokens = token();
    tokens["id_token"] = json!(SIGNED);
    let (fixture, server) = mock(vec![
        step("/api/accounts/oauth/token", "code_verifier=", tokens),
        step("/.well-known/jwks.json", "GET", keys()),
        step(
            "/models",
            "Bearer new-access",
            json!({"models":[
            {"slug":"example", "visibility":"list", "context_window":12345},
            {"slug":"hidden", "visibility":"hide"}]}),
        ),
    ])
    .await;
    let provider = &fixture.0;
    let mut attempt = Attempt::start().await.unwrap();
    attempt.nonce = "fixture".into();
    let url = reqwest::Url::parse(&attempt.url("host", None)).unwrap();
    let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(query["client_id"], "dynamic_agent_client");
    assert_eq!(query["agent_name_hint"], "runes");
    assert_eq!(
        query["code_challenge"],
        identity::challenge(&attempt.verifier)
    );
    let redirect = format!(
        "{}?state={}&code=test&client_id=issued",
        query["redirect_uri"], query["state"]
    );
    let (result, grant) = tokio::join!(reqwest::get(redirect), attempt.receive(None));
    assert!(result.unwrap().status().is_success());
    let result = provider
        .exchange(grant.unwrap(), &attempt, 0)
        .await
        .unwrap();
    assert_eq!(result, json!({"model_ids":["example"]}));
    let registration = provider.registration();
    assert_eq!(
        registration["providers"][0]["models"][0]["context_tokens"],
        12345
    );
    assert!(!registration.to_string().contains("new-access"));
    assert_eq!(provider.logout(false).await.unwrap(), json!({}));
    let state = provider.store.read().unwrap();
    assert!(state.session.is_none());
    assert_eq!(state.client_id.as_deref(), Some("issued"));
    let url = attempt.url("host", state.client_id.as_deref());
    assert!(url.contains("client_id=issued") && !url.contains("agent_name_hint"));
    server.await.unwrap();
}

#[tokio::test]
async fn failed_grant_cannot_replace_a_working_login() {
    let mut tokens = token();
    tokens["id_token"] = json!(SIGNED);
    tokens["scope"] = json!("openid");
    let (fixture, server) = mock(vec![
        step("/api/accounts/oauth/token", "code_verifier=", tokens),
        step("/.well-known/jwks.json", "GET", keys()),
    ])
    .await;
    let provider = &fixture.0;
    signed_in(provider, 0).await;
    let mut attempt = Attempt::start().await.unwrap();
    attempt.nonce = "fixture".into();
    let grant = Grant {
        client: "issued".into(),
        code: "test".into(),
    };
    assert!(provider.exchange(grant, &attempt, 0).await.is_err());
    assert_eq!(
        provider.store.read().unwrap().session.unwrap().access,
        "old-access"
    );
    server.await.unwrap();
}
