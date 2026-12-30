use alloc::{string::String, vec::Vec};

pub(crate) fn prebind_base_readiness() -> u32 {
    // Host preparation always calls load_access_policy on the BSP broker.
    // Wait for that service, not for a disk/account, before allocating the VM.
    crate::r::readiness::BACKGROUND_AP_WORKER_READY
        | crate::r::readiness::TRUEOSFS_REQUEST_BROKER_READY
}

pub(crate) fn prebind_import_readiness(name: &str, filesystem_independent: bool) -> u32 {
    let mut mask = 0;

    // Filesystem-independent apps can use async-FS for the RAM-only vFile
    // streams. Their contract already skips the guest's disk bootstrap.
    if name.starts_with("trueos_cabi_async_fs_") && !filesystem_independent {
        mask |= crate::r::readiness::TRUEOSFS_ROOT_MOUNTED;
    }

    if name.starts_with("trueos_cabi_archive_") {
        // Archive jobs read TRUEOSFS on background workers. RAM decode results
        // and filesystem extraction share this service readiness contract.
        mask |= crate::r::readiness::TRUEOSFS_ROOT_MOUNTED
            | crate::r::readiness::BACKGROUND_AP_WORKER_READY;
    }

    if name.starts_with("trueos_cabi_vmedia_") {
        // Raster decode is owner-scoped and serviced by the background media
        // worker pool; it never executes a decoder in the VMCALL handler.
        mask |= crate::r::readiness::BACKGROUND_AP_WORKER_READY;
    }

    if name.starts_with("trueos_cabi_net_fetch_") {
        mask |= crate::r::readiness::NET_ANY_CONFIGURED
            | crate::r::readiness::NET_SOCKET_READY
            | crate::r::readiness::TLS_SOCKET_SERVICE_READY;
    } else if name == "trueos_cabi_dns_resolve_ipv4" {
        // The ABI shape is synchronous, but its implementation is a parked
        // AP/VM carrier request serviced by the BSP async secure-DNS stack.
        mask |=
            crate::r::readiness::NET_ANY_CONFIGURED | crate::r::readiness::TLS_SOCKET_SERVICE_READY;
    } else if name.starts_with("trueos_cabi_socket_")
        || name.starts_with("trueos_mio_")
    {
        mask |= crate::r::readiness::NET_ANY_CONFIGURED | crate::r::readiness::NET_SOCKET_READY;
    }

    mask
}

pub(crate) fn retired_import_error(name: &str) -> Option<&'static str> {
    if name.starts_with("trueos_cabi_audio_") {
        return Some("retired audio import; kernel audio exports are no longer supported");
    }
    if name.starts_with("trueos_cabi_hda_") {
        return Some("retired audio import; kernel audio exports are no longer supported");
    }
    if name.starts_with("trueos_cabi_fs_") || name.starts_with("trueos_cabi_trueosfs_") {
        return Some(
            "synchronous Blueprint filesystem ABI removed; rebuild against trueos::async_fs",
        );
    }
    if name.starts_with("trueos_cabi_tun_") {
        return Some("retired TUN compatibility import; Blueprint TUN CABI removed");
    }
    if name.starts_with("ring_core_") {
        return Some(
            "retired Ring crypto import; rebuild the Blueprint with a RustCrypto backend",
        );
    }
    match name {
        "malloc_usable_size"
        | "exit"
        | "_exit"
        | "trueos_cabi_alloc"
        | "trueos_cabi_calloc"
        | "trueos_cabi_free"
        | "trueos_cabi_realloc"
        | "trueos_cabi_malloc_usable_size" => Some(
            "C allocation/process compatibility ABI removed; rebuild against native TRUEOS allocation and execution APIs",
        ),
        "_Unwind_RaiseException"
        | "sys_alloc_words"
        | "sys_getenv"
        | "sys_argc"
        | "sys_argv"
        | "sys_sha_compress"
        | "sys_cycle_count"
        | "sys_log"
        | "sys_output"
        | "sys_panic"
        | "sys_sha_buffer"
        | "trueos_cabi_async_fs_metadata_start_v1"
        | "trueos_cabi_konsole_write_row"
        | "trueos_cabi_konsole_set_cursor"
        | "trueos_cabi_konsole_end_frame"
        | "trueos_cabi_shell2_frontend_attach_v1"
        | "trueos_cabi_shell2_frontend_detach_v1"
        | "trueos_cabi_shell2_frontend_read_v1"
        | "trueos_cabi_shell2_frontend_submit_input_v1"
        | "trueos_cabi_shell2_raw_write"
        | "trueos_cabi_socket_tcp_bind_v4"
        | "trueos_cabi_socket_tcp_bind_v6"
        | "trueos_cabi_vgpu_call_f32_v1"
        | "trueos_cabi_write_cstr"
        | "trueos_internal_log_write"
        | "trueos_tokio_platform_log"
        | "trueos_tokio_platform_log_semantic_gap"
        | "trueos_tokio_platform_monotonic_nanos"
        | "trueos_tokio_platform_poll_once"
        | "trueos_tokio_platform_sleep_ms"
        | "trueos_tokio_platform_wait"
        | "trueos_tokio_spawn_blocking_job"
        | "trueos_tokio_worker_carriers_enabled" => Some(
            "retired unused Blueprint import; rebuild against the current Blueprint SDK",
        ),
        _ => None,
    }
}

pub(crate) fn prebind_import_error(name: &str) -> Option<&'static str> {
    if let Some(reason) = retired_import_error(name) {
        return Some(reason);
    }
    if let Some(reason) = crate::unix_compat::unsupported_unix_import_reason(name) {
        return Some(reason);
    }
    match name {
        "trueos_tokio_tls_current_slot" => Some(
            "legacy TLS ABI import trueos_tokio_tls_current_slot; rebuild/refetch the blueprint so TLS uses WLS trueos_cabi_wls_current_slot",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn directory_stream_imports_fail_prebind_before_guest_execution() {
        for name in [
            "opendir",
            "fdopendir",
            "readdir",
            "readdir_r",
            "closedir",
            "dirfd",
        ] {
            let error = super::prebind_import_error(name)
                .unwrap_or_else(|| panic!("{name} was accepted as a functional import"));
            assert!(error.contains("Unix/POSIX"), "unexpected error: {error}");
        }
    }
}

/// Return the validated payload with its readiness mask so launch preparation
/// can reuse it instead of decoding the entire Blueprint a second time.
pub(crate) fn prebind_required_readiness(module_bytes: &[u8]) -> Result<(u32, Vec<u8>), String> {
    let module = super::parse_blueprint(module_bytes).map_err(String::from)?;
    let unpacked = super::unpack_blueprint(&module).map_err(String::from)?;

    if !unpacked.starts_with(b"\x7fELF")
        || !matches!(super::elf_type_name(unpacked.as_slice()), Some("REL"))
    {
        return Err(String::from("only ELF REL blueprints are supported for app-vm launch"));
    }

    let mut required = prebind_base_readiness();
    let imports = super::elf_imports(unpacked.as_slice()).map_err(String::from)?;
    for import in imports.iter() {
        if let Some(err) = prebind_import_error(import.name) {
            return Err(alloc::format!("unsupported Blueprint import {}: {}", import.name, err));
        }
        required |= prebind_import_readiness(import.name, module.is_filesystem_independent());
    }
    Ok((required, unpacked))
}

/// How a Blueprint presents itself when the kernel, rather than a human typing
/// into Shell3, chooses its launch target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BlueprintLaunchPresentation {
    VisualTerminal,
    Ui4,
    Both,
    Headless,
}

/// Classify the final linked imports rather than trusting package names or UI
/// hints. A visual terminal and a UI4 frame are independent presentation
/// channels; either, both, or neither is valid.
pub(crate) fn blueprint_launch_presentation(
    module_bytes: &[u8],
) -> Result<BlueprintLaunchPresentation, String> {
    let module = super::parse_blueprint(module_bytes).map_err(String::from)?;
    let unpacked = super::unpack_blueprint(&module).map_err(String::from)?;
    let imports = super::elf_imports(unpacked.as_slice()).map_err(String::from)?;
    Ok(classify_imports(imports.iter().map(|import| import.name)))
}

fn classify_imports<'a>(
    imports: impl Iterator<Item = &'a str>,
) -> BlueprintLaunchPresentation {
    let mut terminal = false;
    let mut ui4 = false;
    for name in imports {
        terminal |= matches!(
            name,
            "trueos_cabi_shell_attached_read_byte"
                | "trueos_cabi_shell_attached_read_v1"
                | "trueos_cabi_shell_attached_write"
                | "trueos_cabi_shell_attached_write_v1"
        );
        ui4 |= name.starts_with("trueos_cabi_ui4_") || name.starts_with("trueos_cabi_vgpu_ui4_");
    }
    match (terminal, ui4) {
        (true, true) => BlueprintLaunchPresentation::Both,
        (true, false) => BlueprintLaunchPresentation::VisualTerminal,
        (false, true) => BlueprintLaunchPresentation::Ui4,
        (false, false) => BlueprintLaunchPresentation::Headless,
    }
}

#[cfg(test)]
mod presentation_tests {
    use super::{BlueprintLaunchPresentation, classify_imports};

    #[test]
    fn launch_presentation_uses_terminal_and_ui4_channels_independently() {
        let terminal = ["trueos_cabi_shell_attached_read_byte"];
        let ui4 = ["trueos_cabi_ui4_scene_frame_open_visual"];
        let both = [terminal[0], ui4[0]];
        let service = ["trueos_cabi_blueprint_terminal_lease_current_v1"];
        assert_eq!(classify_imports(terminal.into_iter()), BlueprintLaunchPresentation::VisualTerminal);
        assert_eq!(classify_imports(ui4.into_iter()), BlueprintLaunchPresentation::Ui4);
        assert_eq!(classify_imports(both.into_iter()), BlueprintLaunchPresentation::Both);
        assert_eq!(classify_imports(service.into_iter()), BlueprintLaunchPresentation::Headless);
    }
}
