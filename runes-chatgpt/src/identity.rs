//! Public-client PKCE and validation of OpenAI's signed identity token. Access tokens are opaque.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
    signature,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{Result, ISSUER};

const INVALID: &str = "ChatGPT identity verification failed";

fn bytes<const N: usize>() -> Result<[u8; N]> {
    let mut value = [0; N];
    SystemRandom::new()
        .fill(&mut value)
        .map_err(|_| "System random source unavailable")?;
    Ok(value)
}

pub fn random() -> Result<String> {
    Ok(B64.encode(bytes::<32>()?))
}

pub fn host_id() -> Result<String> {
    let mut id = bytes::<16>()?;
    id[6] = (id[6] & 0x0f) | 0x40;
    id[8] = (id[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(id));
    Ok(format!(
        "urn:uuid:{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

pub fn challenge(verifier: &str) -> String {
    B64.encode(digest::digest(&digest::SHA256, verifier.as_bytes()))
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: String,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: Value,
    azp: Option<String>,
    sub: String,
    exp: u64,
    iat: u64,
    nbf: Option<u64>,
    nonce: String,
}

fn decode(input: &str) -> Result<Vec<u8>> {
    B64.decode(input).map_err(|_| INVALID)
}

/// Only keys from the fixed OpenAI JWKS endpoint are trusted, never a URL in a JWT header.
pub fn verify(jwt: &str, keys: &Value, client: &str, nonce: &str, now: u64) -> Result<String> {
    let (signed, sig) = jwt.rsplit_once('.').ok_or(INVALID)?;
    let (header, payload) = signed.split_once('.').ok_or(INVALID)?;
    let h: Header = serde_json::from_slice(&decode(header)?).map_err(|_| INVALID)?;
    if h.alg != "RS256" || h.kid.is_empty() {
        return Err(INVALID);
    }
    let key = keys["keys"]
        .as_array()
        .ok_or(INVALID)?
        .iter()
        .find(|k| {
            k["kid"] == h.kid
                && k["kty"] == "RSA"
                && k["alg"] == "RS256"
                && (k["use"].is_null() || k["use"] == "sig")
        })
        .ok_or(INVALID)?;
    let rsa = signature::RsaPublicKeyComponents {
        n: decode(key["n"].as_str().ok_or(INVALID)?)?,
        e: decode(key["e"].as_str().ok_or(INVALID)?)?,
    };
    rsa.verify(
        &signature::RSA_PKCS1_2048_8192_SHA256,
        signed.as_bytes(),
        &decode(sig)?,
    )
    .map_err(|_| INVALID)?;
    let c: Claims = serde_json::from_slice(&decode(payload)?).map_err(|_| INVALID)?;
    let audience = match &c.aud {
        Value::String(a) => a == client,
        Value::Array(a) => a.iter().any(|v| v == client) && (a.len() == 1 || c.azp.is_some()),
        _ => false,
    };
    if !audience
        || c.azp.is_some_and(|a| a != client)
        || c.iss != ISSUER
        || c.sub.is_empty()
        || c.nonce != nonce
        || now >= c.exp
        || c.iat > now + 60
        || c.nbf.is_some_and(|n| n > now + 60)
    {
        return Err(INVALID);
    }
    Ok(c.sub)
}
