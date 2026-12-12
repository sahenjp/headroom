//! Verify the signed identity only. The access token and its claims remain opaque.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
    signature,
};
use serde::{de::DeserializeOwned, Deserialize};
use subtle::ConstantTimeEq;

use crate::{Error, Result};

pub(super) const ISSUER: &str = "https://auth.openai.com";
pub(super) const JWKS: &str = "https://auth.openai.com/.well-known/jwks.json";

pub(super) fn random() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::InvalidConfiguration)?;
    Ok(B64.encode(bytes))
}

pub(super) fn digest(bytes: &[u8]) -> String {
    B64.encode(digest::digest(&digest::SHA256, bytes).as_ref())
}

#[derive(Deserialize)]
struct Header {
    kid: String,
    alg: String,
    crit: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: String,
    sub: String,
    exp: u64,
    iat: u64,
    nbf: Option<u64>,
    nonce: String,
    azp: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    kid: Option<String>,
    kty: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

fn decode(encoded: &str) -> Result<Vec<u8>> {
    B64.decode(encoded).map_err(|_| Error::InvalidIdentity)
}

fn parse<T: DeserializeOwned>(encoded: &str) -> Result<T> {
    serde_json::from_slice(&decode(encoded)?).map_err(|_| Error::InvalidIdentity)
}

pub(super) fn verify(
    token: &str,
    jwks: Jwks,
    client: &str,
    nonce: &str,
    now: u64,
) -> Result<String> {
    let (signed, sig) = token.rsplit_once('.').ok_or(Error::InvalidIdentity)?;
    let (encoded, payload) = signed.split_once('.').ok_or(Error::InvalidIdentity)?;
    let h: Header = parse(encoded)?;
    if h.alg != "RS256" || h.kid.trim().is_empty() || h.crit.is_some() {
        return Err(Error::InvalidIdentity);
    }
    let mut matching = jwks.keys.iter().filter(|k| k.kid.as_ref() == Some(&h.kid));
    let key = matching.next().ok_or(Error::InvalidIdentity)?;
    if matching.next().is_some()
        || key.kty != "RSA"
        || key.alg.as_ref().is_some_and(|s| s != "RS256")
        || key.usage.as_ref().is_some_and(|s| s != "sig")
    {
        return Err(Error::InvalidIdentity);
    }
    let rsa = signature::RsaPublicKeyComponents {
        n: decode(key.n.as_deref().ok_or(Error::InvalidIdentity)?)?,
        e: decode(key.e.as_deref().ok_or(Error::InvalidIdentity)?)?,
    };
    rsa.verify(
        &signature::RSA_PKCS1_2048_8192_SHA256,
        signed.as_bytes(),
        &decode(sig)?,
    )
    .map_err(|_| Error::InvalidIdentity)?;
    let c: Claims = parse(payload)?;
    if c.iss != ISSUER
        || c.aud != client
        || c.azp.as_ref().is_some_and(|v| v != client)
        || c.sub.trim().is_empty()
        || c.exp <= now
        || c.iat > now.saturating_add(5)
        || c.iat >= c.exp
        || c.nbf.is_some_and(|v| v > now)
        || !bool::from(c.nonce.as_bytes().ct_eq(nonce.as_bytes()))
    {
        return Err(Error::InvalidIdentity);
    }
    // Never retain raw subject, profile attributes or access-token claims.
    Ok(digest(format!("{ISSUER}\0{client}\0{}", c.sub).as_bytes()))
}
