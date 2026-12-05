//! Device-wide wake enrollment on the primary TRUEOSFS root.

use alloc::vec::Vec;

use crate::disc::block::{DeviceHandle, DiscId};
use crate::intel::voice_keyword::MAX_ENROLLMENT_BYTES;
use crate::r::fs::trueosfs::{
    self, ContentTypeId,
    authorized::{self, Actor, GNA_ENROLLMENT_PATH},
};

fn primary_root() -> Option<(DeviceHandle, u32)> {
    let disk = trueosfs::primary_root_handle().filter(|disk| disk.info().user_visible)?;
    Some((disk, trueosfs::root_seq(disk.id())?))
}

pub(super) fn root_identity() -> Option<(DiscId, u32)> {
    primary_root().map(|(disk, seq)| (disk.id(), seq))
}

pub(super) async fn load() -> Result<Option<Vec<u8>>, &'static str> {
    let (disk, _) = primary_root().ok_or("primary TRUEOSFS root unavailable")?;
    // Pin the file record so the length check and read apply to the same entry.
    let Some(file) = authorized::open_read(Actor::Host, disk, GNA_ENROLLMENT_PATH)
        .await
        .map_err(|_| "open saved wake word failed")?
    else {
        return Ok(None);
    };
    let len = file.data_len();
    if len == 0 || len > MAX_ENROLLMENT_BYTES as u64 {
        return Err("invalid saved wake-word enrollment size");
    }
    let len = len as usize;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| "saved wake-word enrollment allocation failed")?;
    bytes.resize(len, 0);
    if trueosfs::file_read_handle_range_async(file, 0, &mut bytes)
        .await
        .map_err(|_| "read saved wake word failed")?
        != Some(len)
    {
        return Err("saved wake-word enrollment read was incomplete");
    }
    Ok(Some(bytes))
}

pub(super) async fn save(data: &[u8]) -> Result<(), &'static str> {
    if data.is_empty() || data.len() > MAX_ENROLLMENT_BYTES {
        return Err("invalid wake-word enrollment size");
    }
    let (disk, _) = primary_root().ok_or("primary TRUEOSFS root unavailable")?;
    if disk.info().is_read_only() {
        return Err("primary TRUEOSFS root is read-only");
    }
    if !trueosfs::dir_create_all_async(disk, "trueos")
        .await
        .map_err(|_| "prepare wake-word enrollment directory failed")?
    {
        return Err("prepare wake-word enrollment directory failed");
    }
    match trueosfs::file_in_typed_checked_async(
        disk,
        GNA_ENROLLMENT_PATH,
        data,
        ContentTypeId::BLOB,
        false,
        None,
        false,
    )
    .await
    {
        Ok(true) => Ok(()),
        Ok(false) | Err(_) => Err("save wake-word enrollment failed"),
    }
}
