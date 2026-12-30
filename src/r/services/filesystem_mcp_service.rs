//! TRUEOSFS tool logic for the kernel-resident filesystem MCP.
//!
//! Operations run directly against the primary mounted TRUEOSFS root through
//! the existing authorized APIs. No Termdir or other VM is launched.

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use base64::Engine;
use serde_json::{Value, json};

use crate::disc::block;
use crate::r::fs::trueosfs;
use crate::r::fs::trueosfs::authorized::{self, Actor};
use crate::r::fs::trueosfs::{CreateDirectoryError, NodeKind, RemoveNodeError};

const MAX_PATH_BYTES: usize = 1024;
const DEFAULT_LIST_LIMIT: usize = 128;
const MAX_LIST_LIMIT: usize = 512;
const DEFAULT_READ_BYTES: usize = 64 * 1024;
const MAX_READ_BYTES: usize = 512 * 1024;
const MAX_WRITE_BYTES: usize = 512 * 1024;
const MAX_COPY_BYTES: u64 = 64 * 1024 * 1024;

pub async fn execute(name: &str, args: &Value) -> Result<String, String> {
    match name {
        "list" => list(args).await,
        "stat" => stat(args).await,
        "read_file" => read_file(args).await,
        "write_file" => write_file(args).await,
        "mkdir" => mkdir(args).await,
        "delete" => delete(args).await,
        "rename" => rename(args).await,
        "copy_file" => copy_file(args).await,
        "roots" => roots(),
        "probe" => probe(),
        _ => Err(format!("unknown filesystem tool: {name}")),
    }
}

fn roots() -> Result<String, String> {
    let primary = trueosfs::primary_root_id();
    let values: Vec<Value> = trueosfs::list_roots()
        .into_iter()
        .map(|root| {
            json!({
                "disk_id": root.disk_id.raw(),
                "sequence": root.seq,
                "index_ready": root.index_ready,
                "index_building": root.index_building,
                "primary": primary == Some(root.disk_id)
            })
        })
        .collect();
    Ok(json!({"roots": values}).to_string())
}

fn probe() -> Result<String, String> {
    let primary = trueosfs::primary_root_id();
    let mount = primary.and_then(|id| {
        trueosfs::list_roots()
            .into_iter()
            .find(|root| root.disk_id == id)
    });
    let available = trueosfs::primary_root_handle().is_some();
    let read_only = trueosfs::primary_root_is_read_only();
    Ok(json!({
        "healthy": available,
        "service": "filesystem-mcp",
        "primary_root_available": available,
        "primary_root_id": primary.map(|id| id.raw()),
        "index_ready": mount.as_ref().map(|root| root.index_ready),
        "index_building": mount.as_ref().map(|root| root.index_building),
        "read_only": read_only,
        "max_write_bytes": MAX_WRITE_BYTES,
        "max_copy_bytes": MAX_COPY_BYTES
    })
    .to_string())
}

async fn list(args: &Value) -> Result<String, String> {
    let path = required_path(args)?;
    let limit = bounded_usize(args, "limit", DEFAULT_LIST_LIMIT, 1, MAX_LIST_LIMIT)?;
    let disk = root()?;
    let listing = authorized::list(Actor::Host, disk, &path, limit)
        .await
        .map_err(block_error)?
        .ok_or_else(|| String::from("path not found"))?;
    let entries: Vec<Value> = listing
        .entries
        .into_iter()
        .map(|entry| {
            json!({
                "name": entry.name,
                "kind": kind_name(entry.kind),
                "content_type": entry.content_type.raw()
            })
        })
        .collect();
    Ok(json!({
        "path": display_path(&path),
        "entries": entries,
        "truncated": listing.truncated
    })
    .to_string())
}

async fn stat(args: &Value) -> Result<String, String> {
    let path = required_path(args)?;
    let disk = root()?;
    let info = authorized::node_info(Actor::Host, disk, &path)
        .await
        .map_err(block_error)?
        .ok_or_else(|| String::from("path not found"))?;
    Ok(json!({
        "path": display_path(&path),
        "kind": kind_name(info.kind),
        "size": info.data_len,
        "revision": info.revision,
        "file_id": info.file_id,
        "content_type": info.content_type.raw()
    })
    .to_string())
}

async fn read_file(args: &Value) -> Result<String, String> {
    let path = required_non_root_path(args)?;
    let offset = optional_u64(args, "offset", 0)?;
    let length = bounded_usize(
        args,
        "length",
        DEFAULT_READ_BYTES,
        1,
        MAX_READ_BYTES,
    )?;
    let disk = root()?;
    let info = authorized::node_info(Actor::Host, disk, &path)
        .await
        .map_err(block_error)?
        .ok_or_else(|| String::from("path not found"))?;
    if info.kind != NodeKind::File {
        return Err(String::from("path is a directory"));
    }
    let available = info.data_len.saturating_sub(offset);
    let wanted = available.min(length as u64) as usize;
    let mut buffer = vec![0u8; wanted];
    let read = if wanted == 0 {
        0
    } else {
        authorized::read_range(Actor::Host, disk, &path, offset, &mut buffer)
            .await
            .map_err(block_error)?
            .ok_or_else(|| String::from("path not found"))?
    };
    buffer.truncate(read);
    let (encoding, body) = encoded_body(&buffer);
    Ok(json!({
        "path": display_path(&path),
        "offset": offset,
        "bytes": read,
        "size": info.data_len,
        "eof": offset.saturating_add(read as u64) >= info.data_len,
        "encoding": encoding,
        "body": body
    })
    .to_string())
}

async fn write_file(args: &Value) -> Result<String, String> {
    let path = required_non_root_path(args)?;
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| String::from("missing content"))?;
    let encoding = optional_encoding(args)?;
    let create_only = optional_bool(args, "create_only", false)?;
    let (bytes, content_type) = match encoding {
        "utf8" => (
            Vec::from(content.as_bytes()),
            trueosfs::ContentTypeId::UTF8_TEXT,
        ),
        "base64" => (
            base64::engine::general_purpose::STANDARD
                .decode(content)
                .map_err(|_| String::from("content is not valid base64"))?,
            trueosfs::ContentTypeId::BLOB,
        ),
        _ => unreachable!(),
    };
    if bytes.len() > MAX_WRITE_BYTES {
        return Err(format!("content exceeds {MAX_WRITE_BYTES} bytes"));
    }
    let disk = root()?;
    let existing = authorized::node_info(Actor::Host, disk, &path)
        .await
        .map_err(block_error)?;
    if existing.is_some_and(|node| node.kind == NodeKind::Directory) {
        return Err(String::from("path is a directory"));
    }
    if create_only && existing.is_some() {
        return Err(String::from("file already exists"));
    }
    if !matches!(
        authorized::write(
            Actor::Host,
            disk,
            &path,
            &bytes,
            content_type,
            false,
        )
        .await,
        Ok(true)
    ) {
        return Err(String::from("TRUEOSFS did not commit the file"));
    }
    Ok(json!({
        "path": display_path(&path),
        "bytes": bytes.len(),
        "overwritten": existing.is_some(),
        "encoding": encoding,
        "content_type": content_type.raw()
    })
    .to_string())
}

async fn mkdir(args: &Value) -> Result<String, String> {
    let path = required_non_root_path(args)?;
    let parents = optional_bool(args, "parents", false)?;
    let disk = root()?;
    if authorized::node_info(Actor::Host, disk, &path)
        .await
        .map_err(block_error)?
        .is_some()
    {
        return Err(String::from("path already exists"));
    }
    if parents {
        if !matches!(
            authorized::create_dir_all(Actor::Host, disk, &path).await,
            Ok(true)
        ) {
            return Err(String::from("TRUEOSFS could not create the directory tree"));
        }
    } else if let Err(error) = authorized::create_dir(Actor::Host, disk, &path, true).await {
        return Err(create_dir_error(error));
    }
    Ok(json!({
        "path": display_path(&path),
        "created": true,
        "parents": parents
    })
    .to_string())
}

async fn delete(args: &Value) -> Result<String, String> {
    let path = required_non_root_path(args)?;
    let recursive = optional_bool(args, "recursive", false)?;
    let disk = root()?;
    let kind = if recursive {
        None
    } else {
        Some(
            authorized::node_info(Actor::Host, disk, &path)
                .await
                .map_err(block_error)?
                .ok_or_else(|| String::from("path not found"))?
                .kind,
        )
    };
    match authorized::remove(Actor::Host, disk, &path, kind).await {
        Ok(true) => Ok(json!({
            "path": display_path(&path),
            "deleted": true,
            "recursive": recursive
        })
        .to_string()),
        Ok(false) => Err(String::from("path not found")),
        Err(error) => Err(remove_error(error)),
    }
}

async fn rename(args: &Value) -> Result<String, String> {
    let source = required_non_root_string(args, "source")?;
    let destination = required_non_root_string(args, "destination")?;
    let disk = root()?;
    let info = authorized::node_info(Actor::Host, disk, &source)
        .await
        .map_err(block_error)?
        .ok_or_else(|| String::from("source not found"))?;
    if authorized::node_info(Actor::Host, disk, &destination)
        .await
        .map_err(block_error)?
        .is_some()
    {
        return Err(String::from("destination already exists"));
    }
    let moved = authorized::rename(
        Actor::Host,
        disk,
        &source,
        &destination,
        false,
        info.kind == NodeKind::Directory,
    )
    .await
    .map_err(block_error)?;
    if !moved {
        return Err(String::from("TRUEOSFS did not move the path"));
    }
    Ok(json!({
        "source": display_path(&source),
        "destination": display_path(&destination),
        "kind": kind_name(info.kind),
        "moved": true
    })
    .to_string())
}

async fn copy_file(args: &Value) -> Result<String, String> {
    let source = required_non_root_string(args, "source")?;
    let destination = required_non_root_string(args, "destination")?;
    let overwrite = optional_bool(args, "overwrite", false)?;
    let disk = root()?;
    let source_info = authorized::node_info(Actor::Host, disk, &source)
        .await
        .map_err(block_error)?
        .ok_or_else(|| String::from("source not found"))?;
    if source_info.kind != NodeKind::File {
        return Err(String::from("source is not a regular file"));
    }
    let destination_info = authorized::node_info(Actor::Host, disk, &destination)
        .await
        .map_err(block_error)?;
    if destination_info.is_some_and(|node| node.kind == NodeKind::Directory) {
        return Err(String::from("destination is a directory"));
    }
    if destination_info.is_some() && !overwrite {
        return Err(String::from("destination already exists"));
    }
    let (bytes, _) = authorized::read_snapshot(Actor::Host, disk, &source, MAX_COPY_BYTES)
        .await
        .map_err(block_error)?
        .ok_or_else(|| String::from("source not found"))?;
    if !matches!(
        authorized::write(
            Actor::Host,
            disk,
            &destination,
            &bytes,
            source_info.content_type,
            false,
        )
        .await,
        Ok(true)
    ) {
        return Err(String::from("TRUEOSFS did not commit the copied file"));
    }
    Ok(json!({
        "source": display_path(&source),
        "destination": display_path(&destination),
        "bytes": bytes.len(),
        "overwritten": destination_info.is_some(),
        "content_type": source_info.content_type.raw()
    })
    .to_string())
}

fn root() -> Result<block::DeviceHandle, String> {
    trueosfs::primary_root_handle()
        .ok_or_else(|| String::from("TRUEOSFS primary root is unavailable"))
}

fn required_path(args: &Value) -> Result<String, String> {
    let value = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| String::from("missing path"))?;
    normalize_path(value)
}

fn required_non_root_path(args: &Value) -> Result<String, String> {
    let path = required_path(args)?;
    if path.is_empty() {
        return Err(String::from("path must not be the root"));
    }
    Ok(path)
}

fn required_non_root_string(args: &Value, name: &str) -> Result<String, String> {
    let value = args
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing {name}"))?;
    let path = normalize_path(value)?;
    if path.is_empty() {
        return Err(format!("{name} must not be the root"));
    }
    Ok(path)
}

fn normalize_path(value: &str) -> Result<String, String> {
    if value.len() > MAX_PATH_BYTES {
        return Err(format!("path exceeds {MAX_PATH_BYTES} bytes"));
    }
    Ok(String::from(value.trim_matches('/')))
}

fn display_path(path: &str) -> String {
    if path.is_empty() {
        String::from("/")
    } else {
        format!("/{path}")
    }
}

fn kind_name(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::File => "file",
        NodeKind::Directory => "directory",
    }
}

fn optional_encoding(args: &Value) -> Result<&str, String> {
    let encoding = match args.get("encoding") {
        Some(value) => value
            .as_str()
            .ok_or_else(|| String::from("encoding must be a string"))?,
        None => "utf8",
    };
    if matches!(encoding, "utf8" | "base64") {
        Ok(encoding)
    } else {
        Err(String::from("encoding must be utf8 or base64"))
    }
}

fn optional_bool(args: &Value, name: &str, default: bool) -> Result<bool, String> {
    match args.get(name) {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| format!("{name} must be a boolean")),
        None => Ok(default),
    }
}

fn optional_u64(args: &Value, name: &str, default: u64) -> Result<u64, String> {
    match args.get(name) {
        Some(value) => value
            .as_u64()
            .ok_or_else(|| format!("{name} must be an unsigned integer")),
        None => Ok(default),
    }
}

fn bounded_usize(
    args: &Value,
    name: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, String> {
    let value = match args.get(name) {
        Some(value) => value
            .as_u64()
            .ok_or_else(|| format!("{name} must be an unsigned integer"))?,
        None => default as u64,
    };
    if value < min as u64 || value > max as u64 {
        return Err(format!("{name} must be in {min}..={max}"));
    }
    Ok(value as usize)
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

fn block_error(error: block::Error) -> String {
    format!("TRUEOSFS: {error:?}")
}

fn create_dir_error(error: CreateDirectoryError) -> String {
    match error {
        CreateDirectoryError::Device(error) => block_error(error),
        _ => String::from("TRUEOSFS could not create the directory"),
    }
}

fn remove_error(error: RemoveNodeError) -> String {
    match error {
        RemoveNodeError::Device(error) => block_error(error),
        RemoveNodeError::KindMismatch => String::from("path kind changed"),
        RemoveNodeError::NotEmpty => String::from("directory is not empty"),
        RemoveNodeError::NotCommitted => String::from("TRUEOSFS did not commit deletion"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_root_scoped_and_rendered_canonically() {
        assert_eq!(normalize_path("/apps//").unwrap(), "apps");
        assert_eq!(display_path(""), "/");
        assert_eq!(display_path("apps/common"), "/apps/common");
    }

    #[test]
    fn write_bounds_are_enforced() {
        let args = json!({"limit": 513});
        assert!(bounded_usize(&args, "limit", 128, 1, 512).is_err());
    }
}
