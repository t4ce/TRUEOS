//! Kernel-owned admission, independent of the submitting Surf lifetime.
use alloc::{boxed::Box, format, string::String, vec, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;
use trueos_time::{Duration, Instant, Timer};
#[path = "download_queue.rs"]
mod queue;
use crate::r::cabi_codes::*;
use crate::r::fs::trueosfs::authorized::Actor;
use crate::r::net::wall::Caller;
use queue::{Next, Queue, ReplyError};

pub const PREFIX: &str = "vFile:surfdownloads/";
pub const MAX_FRAME: usize = queue::MAX_SERVICE_FRAME;
static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());

fn buildin_caller(owner: u32, actor: Actor, expected: &str) -> Result<(Caller, u64), i32> {
    let caller = Caller::from_actor(actor).ok_or(FS_ERR_PERMISSION_DENIED)?;
    let Caller::Blueprint { vm, generation, .. } = caller else {
        return Err(FS_ERR_PERMISSION_DENIED);
    };
    if owner != crate::r::io::async_fs_cabi::owner_for_vm(vm) {
        return Err(FS_ERR_PERMISSION_DENIED);
    }
    let trusted = crate::hv::with_blueprint_network_identity(vm, generation, |archive, seeded| {
        seeded && archive == expected
    });
    (trusted == Some(true))
        .then_some((caller, generation))
        .ok_or(FS_ERR_PERMISSION_DENIED)
}

fn generation(path: &str, operation: &str) -> Result<u64, i32> {
    path.strip_prefix(PREFIX)
        .and_then(|p| p.strip_prefix(operation))
        .and_then(|p| p.parse().ok())
        .ok_or(FS_ERR_BAD_PARAM)
}
pub fn read_for_owner(owner: u32, actor: Actor, path: &str) -> Result<Vec<u8>, i32> {
    if let Some(token) = path
        .strip_prefix(PREFIX)
        .and_then(|path| path.strip_prefix("reply/"))
        .and_then(|token| token.parse::<u64>().ok())
    {
        let (_, run) = buildin_caller(owner, actor, "surf.bp")?;
        return match QUEUE
            .lock()
            .take_reply(owner, run, token, Instant::now().as_millis())
            .map_err(|_| FS_ERR_BAD_PARAM)?
        {
            Some(bytes) => Ok(bytes),
            None => Ok(vec![b'W']),
        };
    }
    let generation = generation(path, "next/")?;
    let (_, run) = buildin_caller(owner, actor, "trauma.bp")?;
    match QUEUE
        .lock()
        .next_at(
            generation,
            owner,
            run,
            Instant::now().as_millis(),
            queue::IDLE_LINGER_MS,
        )
        .map_err(|_| FS_ERR_BAD_PARAM)?
    {
        Next::Job(bytes) => Ok(bytes),
        Next::Wait => Ok(vec![b'W']),
        Next::Drained => Ok(vec![b'D']),
    }
}
pub fn write_for_owner(owner: u32, actor: Actor, path: &str, bytes: &[u8]) -> Result<(), i32> {
    if matches!(
        path,
        "vFile:surfdownloads/submit" | "vFile:surfdownloads/received"
    ) {
        let received = path.ends_with("/received");
        if !(if received {
            queue::valid_received(bytes)
        } else {
            queue::valid_submission(bytes)
        }) {
            return Err(FS_ERR_BAD_PARAM);
        }
        if !received {
            // Trauma's web-only profile is a subset of Surf's. Each redirect
            // opens a new request with Trauma's own application policy.
            let (caller, _) = buildin_caller(owner, actor, "surf.bp")?;
            let url = bytes.split(|&byte| byte == 0).next().ok_or(FS_ERR_BAD_PARAM)?;
            let url = core::str::from_utf8(url).map_err(|_| FS_ERR_BAD_PARAM)?;
            crate::r::net::https::authorize_network_url_for_caller(url, caller)
                .map_err(|_| FS_ERR_PERMISSION_DENIED)?;
        }
        let mut queue = QUEUE.lock();
        let id = (if received {
            queue.submit_received(bytes)
        } else {
            queue.submit(bytes)
        })
        .map_err(|_| FS_ERR_NO_SPACE)?;
        if queue.recover_unowned() {
            crate::log!("surf-downloads: recovered unowned worker generation\n");
        }
        if let Some(generation) = queue.begin() {
            crate::log!("surf-downloads: worker begin admitted generation={}\n", generation);
            if let Err(error) = enqueue_worker_once(generation) {
                crate::log!("surf-downloads: initial worker launch failed: {}\n", error);
                queue.cancel_pending(id);
                queue.failed(generation);
                return Err(FS_ERR_IO);
            }
            crate::log!("surf-downloads: worker enqueued generation={}\n", generation);
        } else {
            crate::log!("surf-downloads: queue begin skipped; existing generation running\n");
        }
        return Ok(());
    }
    if path == "vFile:surfdownloads/fetch" {
        crate::log!("surf-downloads: fetch received len={}\n", bytes.len());
        if !queue::valid_fetch(bytes) {
            return Err(FS_ERR_BAD_PARAM);
        }
        let (caller, run) = buildin_caller(owner, actor, "surf.bp")?;
        let url_len = usize::from(u16::from_le_bytes(
            bytes[10..12].try_into().map_err(|_| FS_ERR_BAD_PARAM)?,
        ));
        let url = core::str::from_utf8(&bytes[18..18 + url_len]).map_err(|_| FS_ERR_BAD_PARAM)?;
        crate::r::net::https::authorize_url_for_caller(url, caller)
            .map_err(|_| FS_ERR_PERMISSION_DENIED)?;
        let mut queue = QUEUE.lock();
        let id = queue
            .submit_fetch(bytes, owner, run)
            .map_err(|_| FS_ERR_NO_SPACE)?;
        crate::log!(
            "surf-downloads: fetch admitted id={} token={} owner={} run={}\n",
            id,
            queue::fetch_token(bytes).unwrap_or(0),
            owner,
            run,
        );
        if queue.recover_unowned() {
            crate::log!("surf-downloads: recovered unowned worker generation\n");
        }
        if let Some(generation) = queue.begin() {
            crate::log!("surf-downloads: worker begin admitted generation={}\n", generation);
            if let Err(error) = enqueue_worker_once(generation) {
                crate::log!("surf-downloads: initial worker launch failed: {}\n", error);
                queue.cancel_pending(id);
                queue.failed(generation);
                return Err(FS_ERR_IO);
            }
            crate::log!("surf-downloads: worker enqueued generation={}\n", generation);
        } else {
            crate::log!("surf-downloads: queue begin skipped; existing generation running\n");
        }
        return Ok(());
    }
    if let Some((generation, id)) = path
        .strip_prefix(PREFIX)
        .and_then(|path| path.strip_prefix("reply/"))
        .and_then(|path| path.split_once('/'))
        .and_then(|(generation, id)| {
            Some((generation.parse::<u64>().ok()?, id.parse::<u64>().ok()?))
        })
    {
        let (_, run) = buildin_caller(owner, actor, "trauma.bp")?;
        return QUEUE
            .lock()
            .put_reply(
                generation,
                owner,
                run,
                id,
                bytes,
                Instant::now().as_millis(),
            )
            .map_err(|error| match error {
                ReplyError::Full => FS_ERR_NO_SPACE,
                ReplyError::Invalid => FS_ERR_BAD_PARAM,
            });
    }
    let generation = generation(path, "done/")?;
    let id = u64::from_le_bytes(bytes.try_into().map_err(|_| FS_ERR_BAD_PARAM)?);
    let (_, run) = buildin_caller(owner, actor, "trauma.bp")?;
    QUEUE
        .lock()
        .done(generation, owner, run, id)
        .map_err(|_| FS_ERR_BAD_PARAM)
}

struct Observer {
    generation: u64,
    run: AtomicU64,
}

fn enqueue_worker_once(generation: u64) -> Result<(), String> {
    let bytes = crate::app_db::get("trauma.bp")?
        .ok_or_else(|| String::from("trauma.bp is absent from AppDB"))?;
    let mut request = crate::hv::launcher::LaunchRequest::new("trauma.bp".into(), bytes);
    request.script = Some(format!("download-worker {generation}\n"));
    crate::hv::launcher::enqueue(
        request,
        Some(Box::new(Observer {
            generation,
            run: AtomicU64::new(0),
        })),
    )
    .map(|_| ())
}

impl crate::hv::launcher::LaunchObserver for Observer {
    fn started(&self, vm: u8) {
        if let Some(run) = crate::hv::vm_run_generation(vm) {
            self.run.store(run, Ordering::Release);
            QUEUE
                .lock()
                .started(self.generation, 0x8000_0000 | u32::from(vm), run);
        }
    }
    fn finished(
        &self,
        target: &crate::shell3::MatrixTarget,
        vm: Option<u8>,
        error: Option<&str>,
        _reason: Option<&str>,
    ) {
        // Matrix deletion can notify before the guest has drained its native
        // I/O. The successor explicitly waits for this VM incarnation to stop.
        crate::hv::matrix::discard(target);
        let mut queue = QUEUE.lock();
        if queue.failed(self.generation) {
            if let Some(error) = error {
                crate::log!("surf-downloads: worker failed: {}\n", error);
            }
            if let Some(spawner) = crate::workers::pick_background_spawner() {
                let Some(generation) = queue.begin() else {
                    return;
                };
                match launch_worker(
                    generation,
                    vm.map(|vm| (vm, self.run.load(Ordering::Acquire))),
                ) {
                    Ok(task) => spawner.spawn(task),
                    Err(_) => {
                        queue.failed(generation);
                        crate::log!("surf-downloads: restart pool exhausted; work retained\n");
                    }
                }
            }
        }
    }
}

#[trueos_executor::task(pool_size = 16)]
async fn launch_worker(mut generation: u64, predecessor: Option<(u8, u64)>) {
    crate::log!("surf-downloads: worker launch begin generation={}\n", generation);
    if let Some((vm, run)) = predecessor {
        loop {
            let state = crate::hv::vm_state(vm);
            // Offline is published only after native I/O and carrier teardown.
            // A changed run means the previous incarnation already retired.
            if crate::hv::vm_run_generation(vm) != Some(run) || (!state.running && !state.starting)
            {
                break;
            }
            Timer::after(Duration::from_millis(100)).await;
        }
        Timer::after(Duration::from_secs(1)).await;
    }
    loop {
        let result = enqueue_worker_once(generation);
        match result {
            Ok(()) => {
                crate::log!("surf-downloads: worker launch enqueued generation={}\n", generation);
                return;
            }
            Err(error) => crate::log!("surf-downloads: launch deferred: {}\n", error),
        }
        // Transient launch pressure must not lose already acknowledged jobs.
        Timer::after(Duration::from_secs(1)).await;
        let mut queue = QUEUE.lock();
        queue.failed(generation);
        match queue.begin() {
            Some(next) => generation = next,
            None => return,
        }
    }
}
