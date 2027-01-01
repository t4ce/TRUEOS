//! Central registry for network port numbers used by the kernel.
//!
//! Keep protocol field offsets and MMIO "port" register names local to their
//! modules. This file is for TCP/UDP service ports and local network endpoints.

pub mod well_known {
    pub const SSH: u16 = 22;
    pub const DNS: u16 = 53;
    pub const HTTP: u16 = 80;
    pub const MDNS: u16 = 5353;
    pub const SNTP: u16 = 123;
    pub const POP3_TLS: u16 = 995;
    pub const SMTP_SUBMISSION: u16 = 587;
    pub const IRC: u16 = 6667;
    pub const IRC_TLS: u16 = 6697;
    pub const DHCPV6_CLIENT: u16 = 546;
    pub const DHCPV6_SERVER: u16 = 547;
}

pub mod services {
    use super::well_known;
    pub const CHROME_UNSAFE_HTTP_TCP_PORTS: [u16; 2] = [7, 9];

    const fn chrome_safe_http_port(port: u16) -> u16 {
        match port {
            7 | 9 => panic!("Chrome blocks this HTTP TCP port"),
            _ => port,
        }
    }

    pub const CHAT_HTTP_TCP_PORT: u16 = 3;
    pub const MAIL_HTTP_TCP_PORT: u16 = 4;
    pub const AXUM_BOOT_TCP_PORT: u16 = 5;
    pub const WEBDEVICES_HTTP_TCP_PORT: u16 = chrome_safe_http_port(10);
    pub const FILEEXPLORER_HTTP_TCP_PORT: u16 = chrome_safe_http_port(8);
    pub const FILEEXPLORER_HTTP_TCP_PORTS: [u16; 2] = [FILEEXPLORER_HTTP_TCP_PORT, 6];
    pub const LOGTOTCP_TCP_PORT: u16 = 1;
    pub const WS_TIME_TCP_PORT: u16 = 2;
    pub const TRUEOS_RDP_TCP_PORT: u16 = 100;
    pub const TRUEOS_HID_UDP_PORT: u16 = TRUEOS_RDP_TCP_PORT;
    pub const NET_SHELL_TCP_PORT: u16 = 4245;
    /// Shell3 plaintext TTY bring-up; reserved for the future SSH transport.
    pub const SHELL3_TCP_PORT: u16 = well_known::SSH;
    /// SSH transport for AI sessions. Same authentication, but the shell
    /// request resolves to a plain-text command channel instead of the
    /// interactive Shell3 TUI.
    pub const SHELL3_AI_SSH_PORT: u16 = 2222;
    pub const VM_STORE_REPL_PORT: u16 = 32_123;
    pub const TRUEOS_DISCOVERY_UDP_PORT: u16 = 32_343;
    /// Loopback handoff from the shared LAN listener to the Swarm Blueprint.
    pub const SWARM_BLUEPRINT_RELAY_UDP_PORT: u16 = 32_345;
    /// Subscriber-driven UI4 H.264 access-unit stream for the Linux receiver.
    pub const MEDIA_ENCODE_UDP_PORT: u16 = 9_650;
    /// Development-only paired TCP throughput peer on the local asset host.
    pub const HTTP_TRUEOSFS_TCP_PORT: u16 = well_known::HTTP;
    pub const LOCALCODER_WEB_TCP_PORT: u16 = 81;
    pub const AUDIO_HTTP_TCP_PORT: u16 = 82;
    /// Account-scoped loopback control from Codex to Callex.
    pub const CALLEX_CONTROL_TCP_PORT: u16 = 9774;
    /// Account-scoped Blueprint transport from Codex to Lico.
    pub const LICO_MCP_TCP_PORT: u16 = 42_127;
    /// Loopback MCP control endpoint for HyperVMCP.
    pub const HYPERV_MCP_TCP_PORT: u16 = 42_129;
    /// Per-instance Surf browser endpoints occupy one loopback port per VM ID.
    pub const SURF_MCP_TCP_PORT_BASE: u16 = 43_000;
    pub const SURF_MCP_TCP_PORT_COUNT: u16 = 64;
    /// Loopback MCP endpoint for kernel-side HTTP network operations.
    pub const NETWORK_MCP_TCP_PORT: u16 = 42_130;
    /// Loopback MCP endpoint for direct TRUEOSFS operations.
    pub const FILESYSTEM_MCP_TCP_PORT: u16 = 42_131;
    pub const GAMESERVER_TACTICS_TCP_PORT: u16 = 1337;
}

pub fn surf_mcp_tcp_port(vm_id: u8) -> Option<u16> {
    if vm_id as u16 >= services::SURF_MCP_TCP_PORT_COUNT {
        None
    } else {
        Some(services::SURF_MCP_TCP_PORT_BASE + vm_id as u16)
    }
}

pub fn surf_mcp_port_vm(port: u16) -> Option<u8> {
    let offset = port.checked_sub(services::SURF_MCP_TCP_PORT_BASE)?;
    (offset < services::SURF_MCP_TCP_PORT_COUNT).then_some(offset as u8)
}

pub mod mail {
    use super::well_known;

    pub const ACCOUNT_EMAIL: &str = "jonasb@post.com";
    pub const ACCOUNT_PASSWORD: &str = "";

    pub const SMTP_HOST: &str = "smtp.mail.com";
    pub const SMTP_PORT: u16 = well_known::SMTP_SUBMISSION;
    pub const SMTP_EHLO_DOMAIN: &str = "post.com";

    pub const POP3_HOST: &str = "pop.mail.com";
    pub const POP3_PORT: u16 = well_known::POP3_TLS;
}

pub mod esp {
    pub const UDP_BROADCAST_PORT: u16 = super::services::TRUEOS_DISCOVERY_UDP_PORT;
    pub const BLUEPRINT_RELAY_UDP_PORT: u16 = super::services::SWARM_BLUEPRINT_RELAY_UDP_PORT;
    pub const HTTP_UPLOAD_PORT: u16 = 8080;
    pub const TRUEOS_PEER_TCP_PORT: u16 = 32_344;
    pub(crate) const RTP_MIC_UDP_PORT: u16 = 5004;
    pub(crate) const RTP_MIC_MULTICAST_IPV4: [u8; 4] = [239, 255, 77, 77];
    pub(crate) const RTP_MIC_MULTICAST_MAC: [u8; 6] = {
        let [_, b, c, d] = RTP_MIC_MULTICAST_IPV4;
        [0x01, 0x00, 0x5e, b & 0x7f, c, d]
    };
}

pub mod probes {
    pub const VNET_PROBE_PORT: u16 = 48_123;
    pub const MIO_NET_PROBE_PORT: u16 = 48_124;
    pub const TOKIO_NET_PROBE_PORT: u16 = 48_125;
}
