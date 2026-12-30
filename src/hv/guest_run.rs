//! Guest Blueprint execution and container command helpers over vmcall.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::mem::ManuallyDrop;


fn attached_write(bytes: &[u8]) {
    let mut written = 0usize;
    while written < bytes.len() {
        let end = core::cmp::min(written + trueos_vm::vmcall::PAYLOAD_CAP, bytes.len());
        let (status, count) = trueos_vm::vmcall::call_with_payload(
            trueos_vm::vmcall::OP_BP_SHELL_ATTACHED_WRITE,
            0,
            0,
            &bytes[written..end],
            &mut [],
        );
        if status != trueos_vm::vmcall::STATUS_OK || count == 0 {
            break;
        }
        written = written.saturating_add(count as usize);
    }
}

fn attached_write_str(text: &str) {
    attached_write(text.as_bytes());
}

fn attached_write_line(text: &str) {
    attached_write(text.as_bytes());
    attached_write(b"\r\n");
}

fn attached_read_byte() -> Option<u8> {
    let (status, data) =
        trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_SHELL_ATTACHED_READ_BYTE, 0, 0);
    if status == trueos_vm::vmcall::STATUS_OK && data != u64::MAX {
        Some(data as u8)
    } else {
        None
    }
}

fn guest_text_vmcall(op: u32, request: &[u8]) -> Option<String> {
    let mut bytes = [0u8; trueos_vm::vmcall::PAYLOAD_CAP];
    let (status, len) = trueos_vm::vmcall::call_with_payload(op, 0, 0, request, &mut bytes);
    if status != trueos_vm::vmcall::STATUS_OK {
        return None;
    }
    let got = core::cmp::min(len as usize, bytes.len());
    core::str::from_utf8(&bytes[..got]).ok().map(String::from)
}

fn container_shell_prompt() {
    attached_write_str("vmx> ");
}

fn container_shell_help() {
    attached_write_line("commands: env smp help stop pause");
    attached_write_line("  stop  stop this VM");
    attached_write_line("  pause park in RAM; resume or kill from the host by vmid");
}

fn container_shell_read_line(line: &mut Vec<u8>) {
    line.clear();
    loop {
        if let Some(byte) = attached_read_byte() {
            match byte {
                b'\r' | b'\n' => {
                    attached_write(b"\r\n");
                    return;
                }
                0x03 => {
                    line.clear();
                    attached_write(b"^C\r\n");
                    container_shell_prompt();
                }
                0x08 | 0x7f => {
                    if line.pop().is_some() {
                        attached_write(b"\x08 \x08");
                    }
                }
                byte if byte.is_ascii_graphic() || byte == b' ' => {
                    if line.len() < 512 {
                        line.push(byte);
                        attached_write(&[byte]);
                    }
                }
                _ => {}
            }
        } else {
            trueos_vm::vmcall::sleep_ms(10);
        }
    }
}

fn container_shell_command(raw: &str) -> bool {
    let trimmed = raw.trim();
    let cmd = trimmed.split_whitespace().next().unwrap_or("");
    match cmd {
        "" => {}
        "env" => match guest_text_vmcall(trueos_vm::vmcall::OP_BP_ENV_ALL, &[]) {
            Some(text) if !text.is_empty() => attached_write_str(text.as_str()),
            _ => attached_write_line("env: unavailable"),
        },
        "smp" => {
            let vm_id = crate::hv::current_vm_id().unwrap_or(0);
            let (status, vtid) =
                trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_THREAD_CURRENT_ID, 0, 0);
            let mut line = String::new();
            if status == trueos_vm::vmcall::STATUS_OK {
                let _ = write!(line, "smp: vm={} vthread={} async_jobs=not-wired", vm_id, vtid);
            } else {
                let _ = write!(line, "smp: vm={} vthread=unavailable async_jobs=not-wired", vm_id);
            }
            attached_write_line(line.as_str());
        }
        "help" | "?" => container_shell_help(),
        "stop" => {
            attached_write_line("vmx-shell: requesting stop without checkpoint");
            let (status, _) = trueos_vm::vmcall::call_with_payload(
                trueos_vm::vmcall::OP_BP_SHUTDOWN,
                0,
                0,
                b"vmx mini-shell stop",
                &mut [],
            );
            attached_write_line(
                alloc::format!("vmx-shell: stop returned unexpectedly status={}", status).as_str(),
            );
        }
        "pause" => {
            attached_write_line("vmx-shell: requesting RAM pause; resume from the host by vmid");
            let (status, _) = trueos_vm::vmcall::call(trueos_vm::vmcall::OP_LIFECYCLE_PAUSE, 0, 0);
            if status != trueos_vm::vmcall::STATUS_OK {
                attached_write_line("vmx-shell: pause unavailable");
            }
        }
        _ => attached_write_line("unknown vmx command"),
    }
    true
}

fn create_blueprint_dir_all_async(path: &str) -> Result<(), alloc::string::String> {
    // Bootstrap runs before the Blueprint environment stack exists. Calling
    // the generic async filesystem CABI here would resolve `path` through that
    // environment first, which can make Hull guest code touch the host-owned
    // environment map. The launch state already contains the resolved app
    // root, so submit it directly through the asynchronous VM-call protocol.
    if path.is_empty() || path.len() > trueos_vm::vmcall::PAYLOAD_CAP {
        return Err(alloc::format!("BadPath(len={})", path.len()));
    }
    let (status, operation) = trueos_vm::vmcall::call_with_payload(
        trueos_vm::vmcall::OP_BP_ASYNC_FS_CREATE_DIR_ALL_START,
        0,
        0,
        path.as_bytes(),
        &mut [],
    );
    if status != trueos_vm::vmcall::STATUS_OK {
        return Err(alloc::format!("AsyncStartStatus({})", status));
    }
    let operation = (operation as i64) as i32;
    if operation <= 0 {
        return Err(alloc::format!("AsyncStartRc({})", operation));
    }
    let operation = operation as u32;

    loop {
        let (status, value) =
            trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_ASYNC_FS_STATUS, operation as u64, 0);
        if status != trueos_vm::vmcall::STATUS_OK {
            return Err(alloc::format!("AsyncStatusTransport({})", status));
        }
        match (value as i64) as i32 {
            0 => {
                let _ = trueos_vm::vmcall::call(trueos_vm::vmcall::OP_YIELD, 0, 0);
            }
            1 => {
                let (status, discard) = trueos_vm::vmcall::call(
                    trueos_vm::vmcall::OP_BP_ASYNC_FS_DISCARD,
                    operation as u64,
                    0,
                );
                if status != trueos_vm::vmcall::STATUS_OK {
                    return Err(alloc::format!("AsyncDiscardStatus({})", status));
                }
                let discard = (discard as i64) as i32;
                return if discard == 0 {
                    Ok(())
                } else {
                    Err(alloc::format!("AsyncDiscardRc({})", discard))
                };
            }
            rc => {
                let _ = trueos_vm::vmcall::call(
                    trueos_vm::vmcall::OP_BP_ASYNC_FS_DISCARD,
                    operation as u64,
                    0,
                );
                return Err(alloc::format!("AsyncStatusRc({})", rc));
            }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_hv_guest_container_shell_run() -> ! {
    attached_write_line("vmx-shell: ready");
    container_shell_help();
    let mut line = Vec::new();
    loop {
        container_shell_prompt();
        container_shell_read_line(&mut line);
        let Ok(text) = core::str::from_utf8(line.as_slice()) else {
            attached_write_line("input: invalid utf8");
            continue;
        };
        let _ = container_shell_command(text);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_hv_guest_blueprint_launch_active() -> bool {
    let vm_id = crate::hv::current_vm_id().unwrap_or(0);
    crate::hv::blueprint_launch_active(vm_id)
}

#[unsafe(no_mangle)]
pub extern "C" fn trueos_hv_guest_blueprint_run() -> bool {
    let vm_id = crate::hv::current_vm_id().unwrap_or(0);
    let Some(state) = crate::hv::take_blueprint_launch(vm_id) else {
        return false;
    };
    // The Hull's private RW image contains a shallow copy of the host-owned
    // launch state. Taking that copy is required to consume the guest-visible
    // launch slot, but dropping it would free the same guest-heap buffers that
    // host teardown still owns. Keep this guest view borrowed-by-convention;
    // the host removes and drops the authoritative state after VM exit.
    let state = ManuallyDrop::new(state);
    let timing = state.timing;

    // Publish loader stages and failures through the host-owned log router,
    // including failures before an application acquires its terminal.
    let log = |line: &str| unsafe {
        crate::r::io::cabi::trueos_cabi_log(
            trueos_vm::vmcall::BP_LOG_LEVEL_IMPORTANT,
            b"blueprint-loader".as_ptr(), b"blueprint-loader".len(),
            line.as_ptr(), line.len(),
        );
    };
    let warn = |line: &str| crate::hv::hvwarnf(format_args!("{}", line));

    crate::hv::hvlogf(format_args!(
        "run: guest blueprint launch archive={}",
        state.archive.as_str()
    ));

    let module = match crate::hv::blueprint::parse_blueprint(state.module_bytes.as_slice()) {
        Ok(module) => module,
        Err(err) => {
            warn(alloc::format!("run: guest blueprint parse failed: {}", err).as_str());
            return false;
        }
    };

    let unpacked = state.unpacked_bytes.as_slice();

    if !unpacked.starts_with(b"\x7fELF")
        || !matches!(crate::hv::blueprint::elf_type_name(unpacked), Some("REL"))
    {
        warn("run: guest blueprint rejected non-REL payload");
        return false;
    }

    if crate::hv::current_hull_guest_context_vm_id().is_none() {
        match crate::hv::blueprint::elf_imports(unpacked) {
            Ok(imports) => {
                let unresolved = imports
                    .iter()
                    .filter(|import| import.resolved_addr.is_none())
                    .count();
                log(alloc::format!(
                    "run: guest ELF imports={} unresolved={}",
                    imports.len(),
                    unresolved
                )
                .as_str());
                for import in imports
                    .iter()
                    .filter(|import| import.resolved_addr.is_none())
                    .take(16)
                {
                    log(alloc::format!("run: guest unresolved import {}", import.name).as_str());
                }
            }
            Err(err) => {
                log(alloc::format!("run: guest ELF import scan failed: {}", err).as_str());
            }
        }
    }

    // `img kernel:*` consumes a kernel-owned virtual image source through the
    // image-source ABI.  It neither names nor needs TRUEOSFS, so keep this
    // launch mode usable during the early warm-boot window instead of paying
    // the generic app-root/common directory rendezvous.  Ordinary `img` file
    // paths retain the normal filesystem bootstrap below.
    let virtual_image_launch = state.archive.eq_ignore_ascii_case("img.bp")
        && state
            .app_args
            .first()
            .is_some_and(|source| source.starts_with("kernel:"));
    // The process ABI still carries a logical app-root string even for a
    // filesystem-free invocation. Constructing that string performs no I/O.
    let Some(app_fs_root) =
        crate::allocators::with_hv_guest_alloc_domain(vm_id, || {
            state.process_fs_root.as_ref().unwrap_or(&state.app_fs_root).clone()
        })
    else {
        log("run: guest app fs root path failed: guest heap domain unavailable");
        return false;
    };
    if module.is_filesystem_independent() || virtual_image_launch {
        log(if virtual_image_launch {
            "run: guest app fs bootstrap skipped contract=kernel-virtual-image"
        } else {
            "run: guest app fs bootstrap skipped contract=filesystem-independent"
        });
    } else {
        crate::hv::hvlogf(format_args!("run: guest app fs path alloc begin vm={}", vm_id));
        let Some(app_fs_common) = crate::allocators::with_hv_guest_alloc_domain(vm_id, || {
            crate::hv::blueprint::app_fs_common_root()
        }) else {
            log("run: guest app fs paths failed: guest heap domain unavailable");
            return false;
        };
        crate::hv::hvlogf(format_args!(
            "run: guest app fs path alloc ok root={} common={}",
            app_fs_root.as_str(),
            app_fs_common.as_str()
        ));

        match timing.measure("guest_fs_root", || create_blueprint_dir_all_async(app_fs_root.as_str())) {
            Ok(()) => {
                log(alloc::format!("run: guest app fs root ready path={}", app_fs_root.as_str())
                    .as_str())
            }
            Err(err) => log(alloc::format!(
                "run: guest app fs root create failed path={} err={:?}",
                app_fs_root.as_str(),
                err
            )
            .as_str()),
        }

        match timing.measure("guest_fs_common", || create_blueprint_dir_all_async(app_fs_common.as_str())) {
            Ok(()) => log(alloc::format!(
                "run: guest app fs common ready path={}",
                app_fs_common.as_str()
            )
            .as_str()),
            Err(err) => log(alloc::format!(
                "run: guest app fs common create failed path={} err={:?}",
                app_fs_common.as_str(),
                err
            )
            .as_str()),
        }
        if crate::hv::current_hull_guest_context_vm_id().is_none() {
            log(alloc::format!(
                "run: guest app fs root prepared path={} common={}",
                app_fs_root.as_str(),
                app_fs_common.as_str()
            )
            .as_str());
        }
    }

    crate::blueprint_net_broker::set_vmx_guest_net_backend(true);
    log(alloc::format!("run: guest invoke alloc begin vm={}", vm_id).as_str());
    let invoke_result = crate::allocators::with_hv_guest_alloc_domain(vm_id, || {
        let mut env_span = timing.span("guest_env");
        let process_args = crate::hv::blueprint::build_process_args(
            state.archive.as_str(),
            state.app_args.as_slice(),
        );
        let mut process_env = crate::hv::blueprint::build_process_env(
            state.archive.as_str(),
            state.module_bytes.as_slice(),
            Some(app_fs_root.as_str()),
            Some(&state.identity),
            state.launch_script.as_deref(),
            module.has_trueosfs_scope(),
        );
        if crate::access_key_db::lico_mcp_available(&state.archive, &state.app_fs_root, state.access_account) {
            process_env.insert(String::from("TRUEOS_LICO_MCP_ACL"), String::from("1"));
        }
        if state.archive.strip_suffix(".bp").unwrap_or(state.archive.as_str()) == "hull"
            && let Some(port) = crate::allports::hull_mcp_tcp_port(vm_id)
        {
            process_env.insert(String::from("TRUEOS_HULL_MCP_PORT"), alloc::format!("{port}"));
            process_env.insert(
                String::from("TRUEOS_HULL_MCP_SLOT"),
                crate::hv::matrix::receipt_for_vm(vm_id)
                    .map(|receipt| receipt.slot)
                    .unwrap_or_else(|| alloc::format!("hull{vm_id}")),
            );
            process_env.insert(String::from("TRUEOS_HULL_MCP_VM"), alloc::format!("{vm_id}"));
        }
        if timing.request != 0 {
            process_env.insert(String::from("TRUEOS_STARTUP_REQUEST"), alloc::format!("{}", timing.request));
        }
        env_span.complete();
        crate::hv::blueprint::invoke_host_rel(
            unpacked,
            module.entry,
            module.flags,
            process_args,
            process_env,
            None,
            Some(app_fs_root),
            timing,
        )
    })
    .unwrap_or_else(|| Err(alloc::format!("guest heap domain unavailable vm={}", vm_id)));
    crate::blueprint_net_broker::set_vmx_guest_net_backend(false);

    // Rich terminal ownership is scoped to the application invocation. Once
    // it returns, release the borrowed view back to the outer shell2 before
    // the hull stops.
    let (handoff_status, _) = trueos_vm::vmcall::call(trueos_vm::vmcall::OP_BP_RETURN_TO_CLI, 0, 0);
    if handoff_status != trueos_vm::vmcall::STATUS_OK {
        warn("run: guest blueprint terminal->shell2 handoff failed");
    }

    match invoke_result {
        Ok(()) => {
            log("run: guest blueprint returned");
        }
        Err(err) => {
            log(alloc::format!("run: guest REL invoke failed: {}", err).as_str());
        }
    }

    false
}
