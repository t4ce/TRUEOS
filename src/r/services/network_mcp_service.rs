//! Network tool logic for the kernel-resident network MCP.
//!
//! Every operation lowers to an existing bounded kernel HTTP/TLS or TRUEOSFS
//! API. This module owns policy and response shaping only.

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use base64::Engine;
use serde_json::{Value, json};
use spin::Mutex;

use crate::disc::block;
use crate::r::fs::trueosfs;
use crate::r::fs::trueosfs::authorized::{self, Actor};
use crate::r::net::https::{self, HttpsJsonClient};

const MAX_URL_LEN: usize = 4096;
const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const MAX_TIMEOUT_MS: u64 = 90_000;
const DEFAULT_FETCH_BYTES: u64 = 256 * 1024;
const MAX_FETCH_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_POST_BYTES: u64 = 256 * 1024;
const MAX_POST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_POST_REQUEST_BYTES: usize = 256 * 1024;
const DEFAULT_DOWNLOAD_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;

static POST_CLIENT: Mutex<Option<HttpsJsonClient>> = Mutex::new(None);

pub async fn execute(name: &str, args: &Value) -> Result<String, String> {
    match name {
        "fetch" => fetch(args).await,
        "post_json" => post_json(args).await,
        "download" => download(args).await,
        "probe" => probe(),
        _ => Err(format!("unknown network tool: {name}")),
    }
}

fn probe() -> Result<String, String> {
    Ok(json!({
        "healthy": true,
        "service": "network-mcp",
        "transports": ["http", "https"],
        "redirects": "bounded",
        "methods": ["GET", "POST_JSON"],
        "max_fetch_bytes": MAX_FETCH_BYTES,
        "max_download_bytes": MAX_DOWNLOAD_BYTES
    })
    .to_string())
}

async fn fetch(args: &Value) -> Result<String, String> {
    let url = required_string(args, "url", MAX_URL_LEN)?;
    let timeout_ms = bounded_u64(args, "timeout_ms", DEFAULT_TIMEOUT_MS, 1, MAX_TIMEOUT_MS)?;
    let max_bytes = bounded_u64(
        args,
        "max_bytes",
        DEFAULT_FETCH_BYTES,
        1,
        MAX_FETCH_BYTES,
    )?;
    let response = https::get_bytes_response_shared(
        &url,
        timeout_ms as u32,
        max_bytes as usize,
    )
    .await?;
    let (encoding, body) = encoded_body(&response.body);
    Ok(json!({
        "url": url,
        "final_url": response.final_url,
        "bytes": response.body.len(),
        "encoding": encoding,
        "body": body
    })
    .to_string())
}

async fn post_json(args: &Value) -> Result<String, String> {
    let url = required_string(args, "url", MAX_URL_LEN)?;
    let body = args
        .get("body")
        .ok_or_else(|| String::from("missing body"))?;
    let bytes = serde_json::to_vec(body).map_err(|_| String::from("cannot encode JSON body"))?;
    if bytes.len() > MAX_POST_REQUEST_BYTES {
        return Err(format!(
            "JSON request body exceeds {MAX_POST_REQUEST_BYTES} bytes"
        ));
    }
    let bearer = optional_string(args, "bearer", MAX_URL_LEN)?;
    let timeout_ms = bounded_u64(args, "timeout_ms", DEFAULT_TIMEOUT_MS, 1, MAX_TIMEOUT_MS)?;
    let max_bytes = bounded_u64(
        args,
        "max_bytes",
        DEFAULT_POST_BYTES,
        1,
        MAX_POST_BYTES,
    )?;

    let mut client = POST_CLIENT
        .lock()
        .take()
        .unwrap_or_else(HttpsJsonClient::new);
    let response = client
        .post_json(
            &url,
            &bytes,
            bearer.as_deref(),
            timeout_ms as u32,
            max_bytes as usize,
        )
        .await;
    *POST_CLIENT.lock() = Some(client);
    let response = response?;
    let (encoding, response_body) = encoded_body(&response.body);
    Ok(json!({
        "url": url,
        "status": response.status,
        "location": response.location,
        "content_type": response.content_type,
        "bytes": response.body.len(),
        "encoding": encoding,
        "body": response_body
    })
    .to_string())
}

async fn download(args: &Value) -> Result<String, String> {
    let url = required_string(args, "url", MAX_URL_LEN)?;
    let path = required_string(args, "path", 1024)?;
    let overwrite = args
        .get("overwrite")
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| String::from("overwrite must be a boolean"))
        })
        .transpose()?
        .unwrap_or(false);
    let timeout_ms = bounded_u64(args, "timeout_ms", DEFAULT_TIMEOUT_MS, 1, MAX_TIMEOUT_MS)?;
    let max_bytes = bounded_u64(
        args,
        "max_bytes",
        DEFAULT_DOWNLOAD_BYTES,
        1,
        MAX_DOWNLOAD_BYTES,
    )?;
    let response = https::get_bytes_response_shared(
        &url,
        timeout_ms as u32,
        max_bytes as usize,
    )
    .await?;
    let disk = trueosfs::primary_root_handle()
        .ok_or_else(|| String::from("TRUEOSFS primary root is unavailable"))?;
    let existing = authorized::node_info(Actor::Host, disk, &path)
        .await
        .map_err(fs_error)?;
    if existing.is_some_and(|node| node.kind == trueosfs::NodeKind::Directory) {
        return Err(String::from("destination is a directory"));
    }
    if existing.is_some() && !overwrite {
        return Err(String::from("destination already exists"));
    }
    if let Some((parent, _)) = path.trim_matches('/').rsplit_once('/')
        && !parent.is_empty()
        && !matches!(
            authorized::create_dir_all(Actor::Host, disk, parent).await,
            Ok(true)
        )
    {
        return Err(String::from("cannot create destination directory"));
    }
    if !matches!(
        authorized::write(
            Actor::Host,
            disk,
            &path,
            &response.body,
            trueosfs::ContentTypeId::BLOB,
            true,
        )
        .await,
        Ok(true)
    ) {
        return Err(String::from("TRUEOSFS did not commit the downloaded file"));
    }
    Ok(json!({
        "url": url,
        "final_url": response.final_url,
        "path": path,
        "bytes": response.body.len(),
        "overwritten": existing.is_some()
    })
    .to_string())
}

fn encoded_body(bytes: &[u8]) -> (&'static str, String) {
    match core::str::from_utf8(bytes) {
        Ok(text) => ("utf8", String::from(text)),
        Err(_) => (
            "base64",
            base64::engine::general_purpose::STANDARD.encode(bytes),
        ),
    }
}

fn required_string(args: &Value, name: &str, max_len: usize) -> Result<String, String> {
    let value = args
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing {name}"))?;
    if value.is_empty() || value.len() > max_len {
        return Err(format!("{name} must contain 1..={max_len} bytes"));
    }
    Ok(String::from(value))
}

fn optional_string(
    args: &Value,
    name: &str,
    max_len: usize,
) -> Result<Option<String>, String> {
    let Some(value) = args.get(name) else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .ok_or_else(|| format!("{name} must be a string"))?;
    if value.is_empty() || value.len() > max_len {
        return Err(format!("{name} must contain 1..={max_len} bytes"));
    }
    Ok(Some(String::from(value)))
}

fn bounded_u64(
    args: &Value,
    name: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, String> {
    let value = match args.get(name) {
        Some(value) => value
            .as_u64()
            .ok_or_else(|| format!("{name} must be an unsigned integer"))?,
        None => default,
    };
    if value < min || value > max {
        return Err(format!("{name} must be in {min}..={max}"));
    }
    Ok(value)
}

fn fs_error(error: block::Error) -> String {
    format!("TRUEOSFS: {error:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_are_enforced_before_network_io() {
        let args = json!({"url":"https://example.com","max_bytes":MAX_FETCH_BYTES + 1});
        assert!(bounded_u64(&args, "max_bytes", DEFAULT_FETCH_BYTES, 1, MAX_FETCH_BYTES).is_err());
    }

    #[test]
    fn binary_body_is_base64_encoded() {
        let (encoding, body) = encoded_body(&[0xff, 0x00, 0x80]);
        assert_eq!(encoding, "base64");
        assert_eq!(body, "/wCA");
    }

    #[test]
    fn probe_reports_existing_transport_limits() {
        let Value::Object(probe) = serde_json::from_str(&probe().unwrap()).unwrap() else {
            panic!("expected probe object");
        };
        assert_eq!(probe["healthy"], true);
        assert_eq!(probe["max_fetch_bytes"], MAX_FETCH_BYTES);
    }
}
