#![no_std]

extern crate alloc;

pub mod packet;
mod profile;

use profile::{AppProfile, Rule};

include!(concat!(env!("OUT_DIR"), "/catalogs.rs"));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Tcp,
    Udp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Local,
    Network,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Principal<'a> {
    Kernel,
    Buildin(&'a str),
    Blueprint(&'a str),
}

fn find_app<'a>(name: &str, profiles: &'a [AppProfile]) -> Option<&'a AppProfile> {
    profiles.iter().find(|profile| profile.name == name)
}

fn app_rules(principal: Principal<'_>) -> &'static [Rule] {
    match principal {
        Principal::Buildin(name) if BUILDINS.binary_search(&name).is_ok() => {
            find_app(name, profile::BUILDIN_PROFILES)
        }
        Principal::Blueprint(name) => {
            let name = match name {
                "codex" => "codex-cli",
                "xerj" => "xerj-server",
                _ => name,
            };
            if BLUEPRINTS.binary_search(&name).is_ok() {
                find_app(name, profile::BLUEPRINT_PROFILES)
            } else {
                find_app(name, profile::EXTRA_BLUEPRINTS)
            }
        }
        _ => None,
    }
    .map_or(&[], |profile| profile.rules)
}

fn principal_has_rule(principal: Principal<'_>, matches: impl Fn(&Rule) -> bool) -> bool {
    if principal == Principal::Kernel {
        profile::KERNEL_SERVICES
            .iter()
            .flat_map(|service| service.rules)
            .any(matches)
    } else {
        app_rules(principal).iter().any(matches)
    }
}

/// Admit a socket of this transport before an endpoint has been selected.
pub fn permits_socket(principal: Principal<'_>, transport: Transport) -> bool {
    principal_has_rule(principal, |rule| rule.transport == transport)
}

/// Admit queries through the kernel resolver, which owns the DoH and DoT transports.
pub fn permits_dns(principal: Principal<'_>) -> bool {
    principal_has_rule(principal, |rule| {
        rule.scope == Scope::Network && !rule.outbound.is_empty()
    })
}

pub fn permits_inbound(
    principal: Principal<'_>,
    transport: Transport,
    scope: Scope,
    port: u16,
) -> bool {
    let hull_instance = transport == Transport::Tcp
        && scope == Scope::Local
        && matches!(principal, Principal::Buildin("hull"))
        && crate::hull_mcp_port(port);
    hull_instance || (port != 0
        && principal_has_rule(principal, |rule| {
            rule.transport == transport
                && (rule.scope == scope || scope == Scope::Local && rule.scope == Scope::Network)
                && rule.inbound.contains(&port)
        }))
}

pub fn permits_outbound(
    principal: Principal<'_>,
    transport: Transport,
    scope: Scope,
    port: u16,
) -> bool {
    let hull_control = transport == Transport::Tcp
        && scope == Scope::Local
        && matches!(principal, Principal::Blueprint("codex" | "codex-cli"))
        && crate::hull_mcp_port(port);
    hull_control || (port != 0
        && principal_has_rule(principal, |rule| {
            rule.transport == transport && rule.scope == scope && rule.outbound.contains(&port)
        }))
}

const fn hull_mcp_port(port: u16) -> bool {
    const BASE: u16 = 43_000;
    const COUNT: u16 = 64;
    port >= BASE && port < BASE + COUNT
}

fn any_principal(mut permits: impl FnMut(Principal<'_>) -> bool) -> bool {
    permits(Principal::Kernel)
        || BUILDINS
            .iter()
            .any(|name| permits(Principal::Buildin(name)))
        || profile::BLUEPRINT_PROFILES
            .iter()
            .chain(profile::EXTRA_BLUEPRINTS)
            .any(|app| permits(Principal::Blueprint(app.name)))
}

/// Check whether any service may receive new traffic to this port.
pub fn allows_inbound(transport: Transport, scope: Scope, port: u16) -> bool {
    any_principal(|principal| permits_inbound(principal, transport, scope, port))
}

/// Check whether any service may initiate traffic to this port.
pub fn allows_outbound(transport: Transport, scope: Scope, port: u16) -> bool {
    any_principal(|principal| permits_outbound(principal, transport, scope, port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Scope::{Local, Network};
    use Transport::{Tcp, Udp};

    #[test]
    fn catalog_membership_does_not_grant_a_socket() {
        let calculator = Principal::Blueprint("calculator");
        assert!(BLUEPRINTS.contains(&"calculator"));
        assert!(!permits_socket(calculator, Tcp));
        assert!(!permits_socket(calculator, Udp));
        assert!(!permits_socket(Principal::Blueprint("unlisted"), Udp));
        assert!(!permits_dns(calculator));
        assert!(BLUEPRINTS.contains(&"hello_world"));
        assert!(permits_socket(Principal::Blueprint("hello_world"), Tcp));
        assert!(!allows_outbound(Udp, Network, 53));
    }

    #[test]
    fn separate_direction_transport_and_app_name() {
        let hello = Principal::Blueprint("hello_world");
        assert!(permits_outbound(hello, Tcp, Local, 42_127));
        assert!(!permits_outbound(hello, Tcp, Local, 42_128));
        assert!(!permits_outbound(hello, Udp, Local, 42_127));
        assert!(!permits_inbound(hello, Tcp, Local, 42_127));
        assert!(!permits_outbound(
            Principal::Blueprint("cubesrv"),
            Tcp,
            Local,
            42_127
        ));
    }

    #[test]
    fn loopback_services_do_not_open_physical_ports() {
        assert!(permits_inbound(
            Principal::Blueprint("sqlite"),
            Tcp,
            Local,
            42116
        ));
        assert!(permits_outbound(
            Principal::Blueprint("codex"),
            Tcp,
            Local,
            42116
        ));
        assert!(allows_inbound(Tcp, Local, 9774));
        assert!(!allows_inbound(Tcp, Network, 42116));
        assert!(!allows_outbound(Tcp, Network, 42116));
        assert!(!allows_inbound(Tcp, Network, 9774));
    }

    #[test]
    fn codex_can_submit_speech_to_local_ptts() {
        for name in ["codex", "codex-cli"] {
            let codex = Principal::Blueprint(name);
            assert!(permits_outbound(codex, Tcp, Local, 9773));
            assert!(!permits_outbound(codex, Tcp, Network, 9773));
            assert!(!permits_inbound(codex, Tcp, Local, 9773));
        }
        let ptts = Principal::Blueprint("ptts");
        assert!(permits_inbound(ptts, Tcp, Local, 9773));
        assert!(!permits_inbound(ptts, Tcp, Network, 9773));
    }

    #[test]
    fn codex_can_reach_local_lumen_localbrain() {
        for name in ["codex", "codex-cli"] {
            let codex = Principal::Blueprint(name);
            assert!(permits_outbound(codex, Tcp, Local, 11_435));
            assert!(!permits_outbound(codex, Tcp, Network, 11_435));
            assert!(!permits_inbound(codex, Tcp, Local, 11_435));
        }
        let lumen = Principal::Blueprint("lumen");
        assert!(permits_inbound(lumen, Tcp, Local, 11_435));
        assert!(!permits_inbound(lumen, Tcp, Network, 11_435));
        assert!(!permits_outbound(lumen, Tcp, Local, 11_435));
        assert!(!permits_outbound(lumen, Tcp, Network, 11_435));
        assert!(!permits_dns(lumen));
        assert!(!allows_inbound(Tcp, Network, 11_435));
        assert!(!allows_outbound(Tcp, Network, 11_435));
    }

    #[test]
    fn codex_can_reach_internal_hypervisor_mcp() {
        for name in ["codex", "codex-cli"] {
            let codex = Principal::Blueprint(name);
            assert!(permits_outbound(codex, Tcp, Local, 42_129));
            assert!(!permits_outbound(codex, Tcp, Network, 42_129));
            assert!(!permits_inbound(codex, Tcp, Local, 42_129));
        }
        assert!(permits_inbound(Principal::Kernel, Tcp, Local, 42_129));
        assert!(!permits_inbound(Principal::Kernel, Tcp, Network, 42_129));
        assert!(!allows_inbound(Tcp, Network, 42_129));
        assert!(!allows_outbound(Tcp, Network, 42_129));
    }

    #[test]
    fn codex_can_reach_only_each_live_hull_instance_port() {
        assert!(permits_inbound(Principal::Buildin("hull"), Tcp, Local, 43_000));
        assert!(permits_inbound(Principal::Buildin("hull"), Tcp, Local, 43_063));
        assert!(!permits_inbound(Principal::Buildin("hull"), Tcp, Local, 42_999));
        assert!(!permits_inbound(Principal::Buildin("hull"), Tcp, Local, 43_064));
        assert!(!permits_inbound(Principal::Buildin("hull"), Tcp, Network, 43_000));
        assert!(permits_outbound(Principal::Blueprint("codex"), Tcp, Local, 43_000));
        assert!(permits_outbound(Principal::Blueprint("codex-cli"), Tcp, Local, 43_063));
        assert!(!permits_outbound(Principal::Blueprint("codex"), Tcp, Network, 43_000));
        assert!(!allows_inbound(Tcp, Network, 43_000));
    }

    #[test]
    fn codex_can_reach_kernel_network_and_filesystem_mcps_only_on_loopback() {
        for port in [42_130, 42_131] {
            for name in ["codex", "codex-cli"] {
                let codex = Principal::Blueprint(name);
                assert!(permits_outbound(codex, Tcp, Local, port));
                assert!(!permits_outbound(codex, Tcp, Network, port));
                assert!(!permits_inbound(codex, Tcp, Local, port));
            }
            assert!(permits_inbound(Principal::Kernel, Tcp, Local, port));
            assert!(!permits_inbound(Principal::Kernel, Tcp, Network, port));
            assert!(!allows_inbound(Tcp, Network, port));
            assert!(!allows_outbound(Tcp, Network, port));
        }
    }

    #[test]
    fn edit_can_only_reach_ptts_on_loopback() {
        let edit = Principal::Buildin("edit");
        assert!(permits_outbound(edit, Tcp, Local, 9773));
        assert!(!permits_outbound(edit, Tcp, Network, 9773));
        assert!(!permits_outbound(edit, Tcp, Local, 9774));
        assert!(!permits_inbound(edit, Tcp, Local, 9773));
    }

    #[test]
    fn codex_voice_can_initiate_udp_without_admitting_listeners() {
        for name in ["codex", "codex-cli"] {
            let codex = Principal::Blueprint(name);
            assert!(permits_socket(codex, Udp));
            assert!(permits_outbound(codex, Udp, Network, 3478));
            assert!(!permits_outbound(codex, Udp, Network, 3479));
            assert!(!permits_inbound(codex, Udp, Network, 3478));
        }
    }

    #[test]
    fn callex_accepts_local_control_and_can_initiate_voice_media() {
        let codex = Principal::Blueprint("codex");
        let callex = Principal::Blueprint("callex");
        assert!(permits_outbound(codex, Tcp, Local, 9774));
        assert!(!permits_outbound(codex, Tcp, Network, 9774));
        assert!(!permits_inbound(codex, Tcp, Local, 9774));
        assert!(permits_inbound(callex, Tcp, Local, 9774));
        assert!(!permits_inbound(callex, Tcp, Network, 9774));
        assert!(!permits_outbound(callex, Tcp, Local, 9774));
        assert!(permits_outbound(callex, Udp, Network, 3478));
        assert!(!permits_outbound(callex, Udp, Network, 3479));
        assert!(!permits_outbound(callex, Udp, Local, 3478));
        assert!(!permits_inbound(callex, Udp, Network, 3478));
        assert!(!permits_outbound(callex, Tcp, Network, 443));
    }

    #[test]
    fn lico_accepts_piano_datagrams_and_keeps_mcp_local() {
        let lico = Principal::Blueprint("lico");
        assert!(permits_inbound(lico, Udp, Network, 9_696));
        assert!(allows_inbound(Udp, Network, 9_696));
        assert!(!permits_inbound(lico, Udp, Network, 9_697));
        assert!(!permits_inbound(lico, Tcp, Network, 9_696));
        assert!(!permits_outbound(lico, Udp, Network, 9_696));
        assert!(!permits_outbound(lico, Udp, Local, 9_696));
        assert!(!permits_inbound(Principal::Kernel, Udp, Network, 9_696));
        assert!(!permits_inbound(
            Principal::Blueprint("cubesrv"),
            Udp,
            Network,
            9_696
        ));
        assert!(permits_inbound(lico, Tcp, Local, 42_127));
        assert!(!permits_inbound(lico, Tcp, Network, 42_127));
    }

    #[test]
    fn esp32_microphone_and_stt_can_receive_rtp() {
        assert!(permits_inbound(Principal::Kernel, Udp, Network, 5004));
        assert!(!permits_outbound(Principal::Kernel, Udp, Network, 5004));
        assert!(!permits_inbound(Principal::Kernel, Tcp, Network, 5004));
        assert!(!permits_inbound(Principal::Kernel, Udp, Network, 5005));

        // The microphone service is not in the live Blueprint catalog, so its
        // old named profile must not remain an independently reachable caller.
        let retired = Principal::Blueprint("esp32_stt");
        assert!(!permits_inbound(retired, Udp, Network, 5004));
        assert!(allows_inbound(Udp, Network, 5004));
    }

    #[test]
    fn buildin_and_blueprint_identities_have_distinct_profiles() {
        if BUILDINS.contains(&"share") {
            assert!(permits_inbound(
                Principal::Buildin("share"),
                Tcp,
                Network,
                4918
            ));
            assert!(!permits_inbound(
                Principal::Blueprint("share"),
                Tcp,
                Network,
                4918
            ));
        }
        assert!(!permits_socket(Principal::Buildin("codex"), Tcp));
    }
}
