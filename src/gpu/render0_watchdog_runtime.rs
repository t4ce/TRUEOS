//! DECONSTRUCT AFTER THE CATCH: the temporary Render0 incident observer runs on the Spirit AP.

use alloc::format;
use core::sync::atomic::{AtomicBool, Ordering};
use trueos_time::{Duration, Timer};

use super::render0_lock_watchdog::{self, Detector};

static MARKER: AtomicBool = AtomicBool::new(false);
static MARKER_PRESENTED: AtomicBool = AtomicBool::new(false);
static RECOVERY_ACTIVE: AtomicBool = AtomicBool::new(false);

// DECONSTRUCT AFTER THE CATCH: latch the red cursor marker for the rest of this boot.
#[inline(always)]
pub(crate) fn marker_visible() -> bool {
    render0_lock_watchdog::ENABLED && MARKER.load(Ordering::Acquire)
}

// DECONSTRUCT AFTER THE CATCH: use hardware cursor retirement as marker evidence.
#[inline(always)]
pub(crate) fn mark_presented() {
    if render0_lock_watchdog::ENABLED {
        MARKER_PRESENTED.store(true, Ordering::Release);
    }
}

// DECONSTRUCT AFTER THE CATCH: after the first recovery, subsequent contended
// indexed texture maps back off before recreating the observed cycle.
#[inline(always)]
pub(crate) fn recovery_active() -> bool {
    render0_lock_watchdog::RECOVER_AFTER_CATCH && RECOVERY_ACTIVE.load(Ordering::Acquire)
}

// DECONSTRUCT AFTER THE CATCH: observe the exact inverse waits from AP1, where
// Spirit can still publish a cursor even when Render0 and the BSP cannot run.
#[trueos_executor::task]
pub(crate) async fn monitor() {
    if !render0_lock_watchdog::ENABLED {
        return;
    }
    crate::log_important!(target: "render";
        "render0-watchdog: armed recover={} observer=spirit-ap poll_ms=250\n",
        render0_lock_watchdog::RECOVER_AFTER_CATCH);

    let mut detector = Detector::new();
    let caught = loop {
        Timer::after(Duration::from_millis(250)).await;
        if let Some(caught) = detector.poll() {
            break caught;
        }
    };
    let bsp_before = crate::r::progress_probe::snapshot(0);
    MARKER.store(true, Ordering::Release);
    let abort_requested = caught.request_texture_map_abort();
    if abort_requested {
        RECOVERY_ACTIVE.store(true, Ordering::Release);
    }

    // Let Spirit publish the marker before potentially blocking on a log sink.
    // Wait briefly for the standard BSP-backed disk worker to become usable.
    for _ in 0..8 {
        Timer::after(Duration::from_millis(250)).await;
        if MARKER_PRESENTED.load(Ordering::Acquire)
            && crate::r::progress_probe::snapshot(0).poll_end != bsp_before.poll_end
        {
            break;
        }
    }
    let bsp_after = crate::r::progress_probe::snapshot(0);
    let bsp_progressed = bsp_before.poll_end != bsp_after.poll_end;
    let evidence = format!(
        "render0-watchdog: first_seen_ms={} caught_ms={} texture={:?} render={:?} fault_pump={:?} abort_requested={} still_waiting={} marker_presented={} bsp_poll_begin={}=>{} bsp_poll_end={}=>{}",
        caught.first_seen_ms,
        caught.caught_at_ms,
        caught.texture,
        caught.render,
        caught.fault,
        abort_requested,
        caught.still_waiting(),
        MARKER_PRESENTED.load(Ordering::Acquire),
        bsp_before.poll_begin,
        bsp_after.poll_begin,
        bsp_before.poll_end,
        bsp_after.poll_end,
    );
    crate::log_error!(target: "render"; "{evidence}\n");
    if bsp_progressed {
        save_report(caught.caught_at_ms, &evidence).await;
    } else {
        crate::log_warn!(target: "render";
            "render0-watchdog: disk report unavailable reason=bsp-no-progress marker=latched\n");
    }
}

// DECONSTRUCT AFTER THE CATCH: store one small, committed report on a mounted
// physical NVMe root. The regular TRUEOSFS writer owns durability and cleanup.
async fn save_report(caught_ms: u64, evidence: &str) {
    use crate::disc::block::{self, DeviceKind};
    use crate::r::fs::trueosfs::{self, ContentTypeId};

    let Some(disk) = trueosfs::list_roots()
        .into_iter()
        .filter(|root| root.index_ready)
        .filter_map(|root| block::device_handle(root.disk_id))
        .find(|disk| {
            let info = disk.info();
            info.kind == DeviceKind::Nvme && info.parent.is_none() && !info.is_read_only()
        })
    else {
        crate::log_warn!(target: "render";
            "render0-watchdog: disk report unavailable reason=no-writable-nvme-root\n");
        return;
    };

    let unix = crate::r::time::unix_time_seconds().unwrap_or_default();
    let path = format!("render0-watchdog-{unix}-{caught_ms}.txt");
    let body = format!("{evidence}\n");
    match trueosfs::file_in_typed_checked_async(
        disk, &path, body.as_bytes(), ContentTypeId::BLOB, true, None, false,
    ).await {
        Ok(true) => crate::log_important!(target: "render";
            "render0-watchdog: disk report committed disk={} path={path}\n", disk.id()),
        result => crate::log_warn!(target: "render";
            "render0-watchdog: disk report unavailable disk={} path={path} result={result:?}\n",
            disk.id()),
    }
}
