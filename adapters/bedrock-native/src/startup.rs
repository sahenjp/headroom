//! Restricted subset of the v0.46.0 native startup flags. Only this
//! standalone signer owns the signing region; the fixed proxy never does.
use super::{configure, runtime_url, ErrMsg, Signer, Url};
use std::collections::BTreeMap;
use std::ffi::OsString;

const REGION: &str = "HEADROOM_PROXY_BEDROCK_REGION";
const ENDPOINT: &str = "HEADROOM_PROXY_BEDROCK_ENDPOINT";
const CRC: &str = "HEADROOM_PROXY_BEDROCK_VALIDATE_EVENTSTREAM_CRC";
const INVALID: &str = "invalid signer arguments; see --help";
pub(super) const HELP: &str = "\
Usage: headroom-bedrock-native [OPTIONS]
  --bedrock-region REGION                 Explicit signing region
  --bedrock-endpoint URL                  Assert the fixed regional HTTPS origin
  --bedrock-validate-eventstream-crc true Require CRC validation (always on)
Flags override matching HEADROOM_PROXY_* variables. Explicit native opt-in,
model allowlist, gateway token and credentials are still required via environment.";

// Parse before reading any environment values. Never echo arguments in errors.
pub(super) async fn load(
    args: impl IntoIterator<Item = OsString>,
    read: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<Signer>, ErrMsg> {
    let mut options = BTreeMap::new();
    let mut args = args
        .into_iter()
        .map(|v| v.into_string().map_err(|_| INVALID));
    while let Some(arg) = args.next() {
        let arg = arg?;
        if matches!(arg.as_str(), "-h" | "--help") && options.is_empty() && args.next().is_none() {
            return Ok(None);
        }
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name, value.to_owned()),
            None => (arg.as_str(), args.next().ok_or(INVALID)??),
        };
        let key = match name {
            "--bedrock-region" => REGION,
            "--bedrock-endpoint" => ENDPOINT,
            "--bedrock-validate-eventstream-crc" => CRC,
            _ => return Err(INVALID),
        };
        if value.is_empty() || value.starts_with('-') || options.insert(key, value).is_some() {
            return Err(INVALID);
        }
    }
    configure(|key| {
        options.get(key).cloned().or_else(|| {
            let value = read(key)?.into_string();
            match key {
                // Invalid Unicode must fail validation, not mean "unset".
                REGION | ENDPOINT | CRC => Some(value.unwrap_or_default()),
                _ => value.ok(),
            }
        })
    })
    .await
    .map(Some)
}

pub(super) fn runtime(read: &impl Fn(&str) -> Option<String>) -> Result<(String, Url), ErrMsg> {
    let region = read(REGION).ok_or("set the Bedrock region")?;
    let endpoint = runtime_url(&region)?;
    if let Some(pin) = read(ENDPOINT) {
        // Never parse the input as a destination. Route to the derived URL only.
        let fixed = endpoint.as_str();
        if pin != fixed && Some(pin.as_str()) != fixed.strip_suffix('/') {
            return Err("expected the fixed regional Bedrock endpoint");
        }
    }
    if read(CRC).is_some_and(|v| v != "true") {
        return Err("Bedrock EventStream CRC validation must be true");
    }
    Ok((region, endpoint))
}
