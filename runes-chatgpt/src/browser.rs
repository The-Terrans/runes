//! A fresh loopback listener per attempt. Neither the code nor callback URL leaves this process.

use std::time::Duration;

use reqwest::Url;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::{identity, Result, API, ISSUER};

const DYNAMIC: &str = "dynamic_agent_client";
const PATH: &str = "/auth/callback";
const INVALID: &str = "Invalid ChatGPT callback";

pub struct Attempt {
    pub verifier: String,
    pub nonce: String,
    pub redirect: String,
    state: String,
    listener: TcpListener,
}

pub struct Grant {
    pub code: String,
    pub client: String,
}

impl Attempt {
    pub async fn start() -> Result<Self> {
        let failed = "Cannot open local ChatGPT login callback";
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| failed)?;
        let addr = listener.local_addr().map_err(|_| failed)?;
        Ok(Self {
            listener,
            redirect: format!("http://{addr}{PATH}"),
            state: identity::random()?,
            nonce: identity::random()?,
            verifier: identity::random()?,
        })
    }

    pub fn url(&self, host: &str, client: Option<&str>) -> String {
        let mut url = Url::parse(&format!("{ISSUER}/api/accounts/authorize")).unwrap();
        url.query_pairs_mut().extend_pairs([
            ("response_type", "code"),
            ("client_id", client.unwrap_or(DYNAMIC)),
            ("ext_agent_host_id", host),
            ("redirect_uri", &self.redirect),
            ("resource", API),
            (
                "scope",
                "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
            ),
            ("code_challenge_method", "S256"),
            ("code_challenge", &identity::challenge(&self.verifier)),
            ("state", &self.state),
            ("nonce", &self.nonce),
        ]);
        if client.is_none() {
            url.query_pairs_mut()
                .append_pair("agent_name_hint", "runes");
        }
        url.into()
    }

    pub async fn receive(&self, client: Option<&str>) -> Result<Grant> {
        loop {
            let (mut socket, _) = self.listener.accept().await.map_err(|_| INVALID)?;
            // A browser may open a spare connection without sending any HTTP request.
            let result =
                tokio::time::timeout(Duration::from_secs(2), self.callback(&mut socket, client))
                    .await;
            let Ok(Some(outcome)) = result else { continue };
            return outcome;
        }
    }

    async fn callback(
        &self,
        socket: &mut TcpStream,
        client: Option<&str>,
    ) -> Option<Result<Grant>> {
        let mut line = String::new();
        let mut reader = BufReader::new(socket.take(16384));
        reader.read_line(&mut line).await.ok()?;
        let target = line.strip_prefix("GET ")?.split_once(" HTTP/")?.0;
        let result = parse(target, &self.state, client);
        let (status, body) = match &result {
            Some(Ok(_)) => (
                "200 OK",
                "Return to runes to check whether login succeeded.",
            ),
            _ => ("400 Bad Request", "Login not completed. Return to runes."),
        };
        let response = format!("HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let _ = socket.write_all(response.as_bytes()).await;
        result
    }
}

/// Wrong-state requests (including errors) do not finish the pending attempt.
fn parse(target: &str, state: &str, previous: Option<&str>) -> Option<Result<Grant>> {
    if target.split_once('?')?.0 != PATH {
        return None;
    }
    let url = Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
    let mut fields = std::collections::HashMap::new();
    for (k, v) in url.query_pairs() {
        if fields.insert(k, v).is_some() {
            return None;
        }
    }
    if fields.get("state")? != state {
        return None;
    }
    if fields.contains_key("error") {
        return Some(Err("ChatGPT login declined"));
    }
    let client = fields
        .get("client_id")
        .map(|s| s.as_ref())
        .or(previous)
        .unwrap_or_default();
    let code = fields.get("code").map(|s| s.as_ref()).unwrap_or_default();
    if client.trim().is_empty()
        || client == DYNAMIC
        || previous.is_some_and(|id| id != client)
        || code.is_empty()
    {
        return Some(Err(INVALID));
    }
    Some(Ok(Grant {
        code: code.to_owned(),
        client: client.to_owned(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_expected_callback_can_finish_the_attempt() {
        let check = |query: &str| parse(&format!("{PATH}?{query}"), "ok", Some("issued"));
        assert!(check("error=denied&state=wrong").is_none());
        assert!(check("code=c&state=ok&state=other").is_none());
        assert!(check("state=ok&error=denied").unwrap().is_err());
        assert!(check("state=ok&code=c&client_id=other").unwrap().is_err());
        assert_eq!(check("state=ok&code=c").unwrap().unwrap().client, "issued");
    }
}
