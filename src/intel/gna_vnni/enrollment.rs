//! Host-only speech keyword enrollment on the primary TRUEOSFS root.

use alloc::vec::Vec;
use trueos_time::{Duration, Timer, with_timeout};

use super::keyword::MAX_TEMPLATE_BYTES;
use crate::disc::block::DeviceHandle;
use crate::r::fs::trueosfs::{
    self, CheckedWriteError, ContentTypeId,
    authorized::{self, Actor, VOICE_KEYWORD_PATH},
};

const MOUNT_WAIT: Duration = Duration::from_secs(15);

pub(crate) enum Persisted {
    Stored,
    AlreadyStored,
    DifferentEnrollment,
}

async fn primary_root() -> Option<DeviceHandle> {
    with_timeout(MOUNT_WAIT, async {
        loop {
            if let Some(disk) = trueosfs::primary_root_handle()
                .filter(|disk| disk.info().user_visible && trueosfs::root_seq(disk.id()).is_some())
            {
                return disk;
            }
            Timer::after_millis(100).await;
        }
    })
    .await
    .ok()
}

async fn read_enrollment(disk: DeviceHandle) -> Result<Option<Vec<u8>>, &'static str> {
    let Some(handle) = authorized::open_read(Actor::Host, disk, VOICE_KEYWORD_PATH)
        .await
        .map_err(|_| "open stored keyword enrollment failed")?
    else {
        return Ok(None);
    };
    let len = handle.data_len();
    if len == 0 || len > MAX_TEMPLATE_BYTES as u64 {
        return Err("invalid stored keyword enrollment size");
    }
    let len = len as usize;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| "stored keyword enrollment allocation failed")?;
    bytes.resize(len, 0);
    let count = trueosfs::file_read_handle_range_async(handle, 0, &mut bytes)
        .await
        .map_err(|_| "read stored keyword enrollment failed")?;
    if count != Some(len) {
        return Err("stored keyword enrollment read was incomplete");
    }
    Ok(Some(bytes))
}

pub(crate) async fn load() -> Result<Option<Vec<u8>>, &'static str> {
    match primary_root().await {
        Some(disk) => read_enrollment(disk).await,
        None => Ok(None),
    }
}

/// An explicitly supplied and parsed seed may create a file only once.
pub(crate) async fn persist(template: &[u8]) -> Result<Persisted, &'static str> {
    if template.is_empty() || template.len() > MAX_TEMPLATE_BYTES {
        return Err("invalid keyword enrollment size");
    }
    let disk = primary_root()
        .await
        .ok_or("primary TRUEOSFS root unavailable")?;
    if let Some(bytes) = read_enrollment(disk).await? {
        return Ok(compare_enrollment(&bytes, template));
    }
    if disk.info().is_read_only() {
        return Err("primary TRUEOSFS root is read-only");
    }
    if !trueosfs::dir_create_all_async(disk, "trueos")
        .await
        .map_err(|_| "prepare keyword enrollment directory failed")?
    {
        return Err("prepare keyword enrollment directory failed");
    }
    match trueosfs::file_in_typed_checked_async(
        disk,
        VOICE_KEYWORD_PATH,
        template,
        ContentTypeId::BLOB,
        true,
        None,
        false,
    )
    .await
    {
        Ok(true) => Ok(Persisted::Stored),
        Err(CheckedWriteError::AlreadyExists) => {
            let bytes = read_enrollment(disk)
                .await?
                .ok_or("stored keyword enrollment disappeared")?;
            Ok(compare_enrollment(&bytes, template))
        }
        Ok(false) | Err(_) => Err("persist keyword enrollment failed"),
    }
}

fn compare_enrollment(stored: &[u8], template: &[u8]) -> Persisted {
    if stored == template {
        Persisted::AlreadyStored
    } else {
        Persisted::DifferentEnrollment
    }
}
