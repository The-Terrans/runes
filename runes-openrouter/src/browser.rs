//! OpenRouter's public-client OAuth flow. Only the challenge, never the verifier, goes to the browser.

use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::Url;
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::Result;

pub fn random() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "Cannot generate secure random bytes")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, verifier.as_bytes()))
}

pub struct Grant {
    pub code: String,
    pub verifier: String,
}

pub async fn authorize(show: impl FnOnce(String)) -> Result<Grant> {
    let failed = "Cannot open OpenRouter login callback";
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| failed)?;
    let port = listener.local_addr().map_err(|_| failed)?.port();
    let verifier = random()?;
    let state = random()?;
    // OpenRouter omits state on denial, so bind even a denial to this attempt's path.
    let path = format!("/callback/{}", random()?);
    let mut url = Url::parse("https://openrouter.ai/auth").unwrap();
    url.query_pairs_mut().extend_pairs([
        ("callback_url", format!("http://localhost:{port}{path}")),
        ("code_challenge", challenge(&verifier)),
        ("code_challenge_method", "S256".into()),
        ("key_label", "runes".into()),
        ("state", state.clone()),
    ]);
    show(url.into());
    loop {
        let (mut socket, _) = listener.accept().await.map_err(|_| failed)?;
        // Don't let a browser's idle preconnection hold the callback open indefinitely.
        let attempt = receive(&mut socket, &path, &state);
        if let Ok(Some(code)) = tokio::time::timeout(Duration::from_secs(2), attempt).await {
            return Ok(Grant {
                code: code?,
                verifier,
            });
        }
    }
}

async fn receive(socket: &mut TcpStream, path: &str, state: &str) -> Option<Result<String>> {
    let mut line = String::new();
    BufReader::new(socket.take(16384))
        .read_line(&mut line)
        .await
        .ok()?;
    let target = line.strip_prefix("GET ")?.split_once(" HTTP/")?.0;
    let result = parse(target, path, state);
    let (status, message) = if matches!(result, Some(Ok(_))) {
        (
            "200 OK",
            "Return to runes to check whether login succeeded.",
        )
    } else {
        (
            "400 Bad Request",
            "OpenRouter authorization was not completed.",
        )
    };
    let response = format!("HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{message}", message.len());
    let _ = socket.write_all(response.as_bytes()).await;
    result
}

fn parse(target: &str, path: &str, expected: &str) -> Option<Result<String>> {
    if target.split_once('?')?.0 != path {
        return None;
    }
    let url = Url::parse(&format!("http://localhost{target}")).ok()?;
    let mut fields = std::collections::HashMap::new();
    for (k, v) in url.query_pairs() {
        if fields.insert(k, v).is_some() {
            return None;
        }
    }
    if fields.get("state").is_some_and(|v| v != expected) {
        return None;
    }
    if fields.contains_key("error") {
        return Some(Err("OpenRouter login declined"));
    }
    fields.get("state")?;
    let code = fields.get("code")?.trim();
    (!code.is_empty()).then(|| Ok(code.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc7636_challenge_and_attempt_binding() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let check = |target| parse(target, "/here", "right");
        assert!(check("/else?code=x&state=right").is_none());
        assert!(check("/here?code=x").is_none());
        assert!(check("/here?code=x&state=wrong").is_none());
        assert!(check("/here?code=x&state=right&code=y").is_none());
        assert!(check("/here?error=access_denied").unwrap().is_err());
        assert_eq!(
            check("/here?state=right&code=one%2Btwo").unwrap().unwrap(),
            "one+two"
        );
    }
}
