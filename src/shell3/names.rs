use super::RgbaColor;
use alloc::{format, string::String, vec::Vec};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CommandEntry {
    pub(super) name: &'static str,
    pub(super) color: RgbaColor,
    pub(super) group: &'static str,
    pub(super) summary: &'static str,
    pub(super) keywords: &'static str,
    pub(super) usage: &'static str,
    pub(super) interactive: bool,
    pub(super) agent_safe: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CommandGroup {
    pub(super) name: &'static str,
    pub(super) names: &'static [CommandEntry],
}

pub const GROUP_OPEN: char = '[';
pub const GROUP_CLOSE: char = ']';

const DOC_NAMES: [CommandEntry; 2] = [
    CommandEntry {
        name: "help",
        color: RgbaColor::White,
        group: "Help",
        summary: "List Shell3 commands grouped by tab with keywords.",
        keywords: "commands index list catalog",
        usage: "help",
        interactive: false,
        agent_safe: true,
    },
    CommandEntry {
        name: "man",
        color: RgbaColor::White,
        group: "Help",
        summary: "Show detailed usage and notes for one command.",
        keywords: "manual docs reference info",
        usage: "man <command>",
        interactive: false,
        agent_safe: true,
    },
];

pub(super) const DOC_GROUPS: [CommandGroup; 1] = [CommandGroup {
    name: "Help",
    names: &DOC_NAMES,
}];

const HV_GROUP_1: [CommandEntry; 3] = [
    CommandEntry {
        name: "status",
        color: RgbaColor::White,
        group: "HV",
        summary: "Show hypervisor runtime status and active guest summary.",
        keywords: "hypervisor state summary guests",
        usage: "status",
        interactive: false,
        agent_safe: true,
    },
    CommandEntry {
        name: "peer",
        color: RgbaColor::White,
        group: "HV",
        summary: "List configured hypervisor peers and link state.",
        keywords: "cluster nodes peers links",
        usage: "peer",
        interactive: false,
        agent_safe: true,
    },
    CommandEntry {
        name: "probe",
        color: RgbaColor::White,
        group: "HV",
        summary: "Probe hypervisor connectivity and peer reachability.",
        keywords: "ping check network reachability",
        usage: "probe",
        interactive: false,
        agent_safe: true,
    },
];

const HV_GROUP_2: [CommandEntry; 5] = [
    CommandEntry {
        name: "start",
        color: RgbaColor::White,
        group: "HV",
        summary: "Open the picker to start a guest app.",
        keywords: "launch run vm boot picker",
        usage: "start",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "stop",
        color: RgbaColor::White,
        group: "HV",
        summary: "Open the picker to stop a running guest app.",
        keywords: "shutdown halt vm stop picker",
        usage: "stop",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "pause",
        color: RgbaColor::White,
        group: "HV",
        summary: "Open the picker to pause a running guest app.",
        keywords: "suspend freeze vm picker",
        usage: "pause",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "resume",
        color: RgbaColor::White,
        group: "HV",
        summary: "Open the picker to resume a paused guest app.",
        keywords: "unpause continue vm picker",
        usage: "resume",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "kill",
        color: RgbaColor::White,
        group: "HV",
        summary: "Open the picker to force-kill a guest app.",
        keywords: "terminate abort vm picker",
        usage: "kill",
        interactive: true,
        agent_safe: false,
    },
];

pub(super) const HV_GROUPS: [CommandGroup; 2] = [
    CommandGroup {
        name: "",
        names: &HV_GROUP_1,
    },
    CommandGroup {
        name: "",
        names: &HV_GROUP_2,
    },
];

const CMD_AKA_NAMES: [CommandEntry; 0] = [];

const CAPTURE_NAMES: [CommandEntry; 7] = [
    CommandEntry {
        name: "pic",
        color: RgbaColor::White,
        group: "Capture",
        summary: "Open the screenshot and still image capture tool.",
        keywords: "screenshot image photo capture",
        usage: "pic",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "vid",
        color: RgbaColor::White,
        group: "Capture",
        summary: "Open the screen video recording tool.",
        keywords: "video record screen capture",
        usage: "vid",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "aud",
        color: RgbaColor::White,
        group: "Capture",
        summary: "Open the system audio recording tool.",
        keywords: "audio sound record capture",
        usage: "aud",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "vaud",
        color: RgbaColor::White,
        group: "Capture",
        summary: "Open combined video and audio recording.",
        keywords: "video audio record av capture",
        usage: "vaud",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "mic",
        color: RgbaColor::White,
        group: "Capture",
        summary: "Open the microphone recording tool.",
        keywords: "microphone voice input record",
        usage: "mic",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "cam",
        color: RgbaColor::White,
        group: "Capture",
        summary: "Open the camera preview window.",
        keywords: "webcam camera video preview",
        usage: "cam",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "wake",
        color: RgbaColor::White,
        group: "Capture",
        summary: "Open the wake-word and voice trigger tool.",
        keywords: "voice trigger wake audio",
        usage: "wake",
        interactive: true,
        agent_safe: false,
    },
];

const CMD_APPDB_NAMES: [CommandEntry; 0] = [];

pub(super) const CMD_GROUPS: [CommandGroup; 2] = [
    CommandGroup {
        name: "Aka",
        names: &CMD_AKA_NAMES,
    },
    CommandGroup {
        name: "AppDB",
        names: &CMD_APPDB_NAMES,
    },
];

pub(super) const ADM_NAMES: &[CommandEntry] = &[
    CommandEntry {
        name: "cry",
        color: RgbaColor::Pink,
        group: "System",
        summary: "Open cryptography, account, and key management.",
        keywords: "crypto keys identity account ssh",
        usage: "cry",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "sh3",
        color: RgbaColor::Pink,
        group: "System",
        summary: "Spawn a new Shell3 terminal instance.",
        keywords: "shell terminal new window console",
        usage: "sh3",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "disc",
        color: RgbaColor::Pink,
        group: "System",
        summary: "Open disk, partition, and storage inspection.",
        keywords: "disk storage volume partition filesystem",
        usage: "disc",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "ui5",
        color: RgbaColor::Green,
        group: "System",
        summary: "Launch the O1UI5 demo Blueprint application.",
        keywords: "gui demo o1ui5 window app",
        usage: "ui5",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "tlb",
        color: RgbaColor::White,
        group: "System",
        summary: "Dump TLB and paging state into the active slot.",
        keywords: "paging memory mmu translation debug",
        usage: "tlb",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "cpu",
        color: RgbaColor::White,
        group: "System",
        summary: "Dump CPU registers and topology into the active slot.",
        keywords: "processor registers cores debug",
        usage: "cpu",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "ram",
        color: RgbaColor::White,
        group: "System",
        summary: "Show memory modules and physical RAM usage.",
        keywords: "memory dimm free usage allocation",
        usage: "ram",
        interactive: false,
        agent_safe: true,
    },
    CommandEntry {
        name: "smp",
        color: RgbaColor::White,
        group: "System",
        summary: "Show CPU core topology and scheduler snapshot.",
        keywords: "cores cpu threads scheduler symmetric",
        usage: "smp",
        interactive: false,
        agent_safe: true,
    },
    CommandEntry {
        name: "net",
        color: RgbaColor::White,
        group: "System",
        summary: "Show network interfaces and NIC configuration.",
        keywords: "network nic ip interface ethernet wifi",
        usage: "net",
        interactive: false,
        agent_safe: true,
    },
    CommandEntry {
        name: "gpu",
        color: RgbaColor::White,
        group: "System",
        summary: "Show GPU devices and graphics adapter state.",
        keywords: "graphics display adapter video pci",
        usage: "gpu",
        interactive: false,
        agent_safe: true,
    },
    CommandEntry {
        name: "vcpy",
        color: RgbaColor::White,
        group: "System",
        summary: "Open the virtual copy and clipboard utility.",
        keywords: "clipboard copy paste buffer",
        usage: "vcpy",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "font",
        color: RgbaColor::White,
        group: "System",
        summary: "Open terminal font configuration.",
        keywords: "text typeface glyph size display",
        usage: "font",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "keys",
        color: RgbaColor::White,
        group: "System",
        summary: "Open keyboard layout and input settings.",
        keywords: "keyboard layout keymap input",
        usage: "keys",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "link",
        color: RgbaColor::White,
        group: "System",
        summary: "Open audio and device link management.",
        keywords: "audio device link routing",
        usage: "link",
        interactive: true,
        agent_safe: false,
    },
    CommandEntry {
        name: "env",
        color: RgbaColor::White,
        group: "System",
        summary: "Show environment variables for the active slot or VM.",
        keywords: "environment variables config",
        usage: "env",
        interactive: false,
        agent_safe: true,
    },
    CommandEntry {
        name: "log",
        color: RgbaColor::White,
        group: "System",
        summary: "Open the live system log viewer terminal.",
        keywords: "logs journal events errors output",
        usage: "log",
        interactive: true,
        agent_safe: false,
    },
];

pub(super) const ADM_GROUPS: [CommandGroup; 2] = [
    CommandGroup {
        name: "System",
        names: ADM_NAMES,
    },
    CommandGroup {
        name: "Capture",
        names: &CAPTURE_NAMES,
    },
];

/// Slot-specific VM environment controls; not a Tab mode.
pub(super) const VME_GROUP: CommandGroup = CommandGroup {
    name: "VME",
    names: &[
        CommandEntry {
            name: "tui",
            color: RgbaColor::White,
            group: "VME",
            summary: "Resume the interactive terminal view for the active slot.",
            keywords: "terminal attach view foreground",
            usage: "tui",
            interactive: true,
            agent_safe: false,
        },
        CommandEntry {
            name: "env",
            color: RgbaColor::White,
            group: "VME",
            summary: "Show environment variables for the selected VMX slot.",
            keywords: "slot environment variables",
            usage: "env",
            interactive: false,
            agent_safe: false,
        },
        CommandEntry {
            name: "smp",
            color: RgbaColor::White,
            group: "VME",
            summary: "Selected-slot SMP entry (reserved in VMX view).",
            keywords: "slot cores cpu",
            usage: "smp",
            interactive: false,
            agent_safe: false,
        },
        CommandEntry {
            name: "esc",
            color: RgbaColor::White,
            group: "VME",
            summary: "Leave the active VMX slot and return to the default slot.",
            keywords: "exit back leave default slot",
            usage: "esc",
            interactive: true,
            agent_safe: false,
        },
        CommandEntry {
            name: "stop",
            color: RgbaColor::White,
            group: "VME",
            summary: "Stop the currently selected VMX slot.",
            keywords: "slot shutdown halt",
            usage: "stop",
            interactive: true,
            agent_safe: false,
        },
        CommandEntry {
            name: "pause",
            color: RgbaColor::White,
            group: "VME",
            summary: "Pause the currently selected VMX slot.",
            keywords: "slot suspend freeze",
            usage: "pause",
            interactive: true,
            agent_safe: false,
        },
        CommandEntry {
            name: "resume",
            color: RgbaColor::White,
            group: "VME",
            summary: "Resume the currently selected paused VMX slot.",
            keywords: "slot unpause continue",
            usage: "resume",
            interactive: true,
            agent_safe: false,
        },
        CommandEntry {
            name: "kill",
            color: RgbaColor::White,
            group: "VME",
            summary: "Force-kill the currently selected VMX slot.",
            keywords: "slot terminate abort",
            usage: "kill",
            interactive: true,
            agent_safe: false,
        },
    ],
};

/// Extra noninteractive commands exposed by captured/agent sessions.
const AGENT_EXTRA_NAMES: [CommandEntry; 2] = [
    CommandEntry {
        name: "services",
        color: RgbaColor::White,
        group: "System",
        summary: "Show the latest system service status snapshot.",
        keywords: "daemons services status snapshot",
        usage: "services",
        interactive: false,
        agent_safe: true,
    },
    CommandEntry {
        name: "mcp",
        color: RgbaColor::White,
        group: "System",
        summary: "Show live registered Hull MCP endpoints.",
        keywords: "hull browser mcp endpoints discovery",
        usage: "mcp",
        interactive: false,
        agent_safe: true,
    },
];

pub(super) fn global_entries() -> impl Iterator<Item = &'static CommandEntry> {
    DOC_GROUPS
        .iter()
        .chain(HV_GROUPS.iter())
        .chain(ADM_GROUPS.iter())
        .flat_map(|group| group.names.iter())
}

pub(super) fn find_global(name: &str) -> Option<&'static CommandEntry> {
    global_entries().find(|entry| entry.name == name)
}

pub(super) fn find_any(name: &str) -> Vec<&'static CommandEntry> {
    global_entries()
        .chain(AGENT_EXTRA_NAMES.iter())
        .chain(VME_GROUP.names.iter())
        .filter(|entry| entry.name == name)
        .collect()
}

pub(super) fn help_lines(include_agent_extra: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let mut push_section = |title: &str, entries: &[CommandEntry]| {
        if entries.is_empty() {
            return;
        }
        lines.push(format!("[{title}]"));
        for entry in entries {
            let tag = if entry.agent_safe { "agent" } else { "tui" };
            lines.push(format!(
                "  {:<8} {:<5} {} ({})",
                entry.name, tag, entry.summary, entry.keywords
            ));
        }
    };
    push_section("Help", &DOC_NAMES);
    push_section("HV", &HV_GROUP_1);
    push_section("HV lifecycle", &HV_GROUP_2);
    push_section("System", ADM_NAMES);
    if include_agent_extra {
        push_section("System (captured)", &AGENT_EXTRA_NAMES);
    }
    push_section("Capture", &CAPTURE_NAMES);
    push_section("VME (selected slot)", VME_GROUP.names);
    lines
}

pub(super) fn man_lines(name: &str) -> Vec<String> {
    let matches = find_any(name);
    if matches.is_empty() {
        return alloc::vec![format!("man: unknown command '{name}'; try 'help'")];
    }
    let mut lines = Vec::new();
    for (idx, entry) in matches.iter().enumerate() {
        if idx > 0 {
            lines.push(String::new());
        }
        lines.push(format!("{} ({})", entry.name, entry.group));
        lines.push(format!("  {}", entry.summary));
        lines.push(format!("  usage: {}", entry.usage));
        lines.push(format!("  keywords: {}", entry.keywords));
        let mode = match (entry.interactive, entry.agent_safe) {
            (_, true) => "noninteractive (human + agent)",
            (true, false) => "interactive (human Shell3 only)",
            (false, false) => "slot-scoped (human VMX context only)",
        };
        lines.push(format!("  mode: {mode}"));
    }
    lines
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Operator<'a> {
    DefaultSlot,
    DropDefaultSlot,
    OnlineLaunch(&'a str),
    DropSlot(&'a str),
}

fn valid_slot_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|ch| ch == super::OPERATOR || ch.is_whitespace() || ch.is_control())
}

/// Operator grammar submitted by Enter, never exact-name recognition.
pub(super) fn parse_operator(input: &str) -> Option<Operator<'_>> {
    let rest = input.strip_prefix(super::OPERATOR)?;
    if rest.is_empty() {
        return Some(Operator::DefaultSlot);
    }
    if rest == "§" {
        return Some(Operator::DropDefaultSlot);
    }
    if let Some(name) = rest.strip_suffix(super::OPERATOR) {
        return valid_slot_name(name).then_some(Operator::DropSlot(name));
    }
    (valid_slot_name(rest) && rest.chars().count() <= 16).then_some(Operator::OnlineLaunch(rest))
}
#[cfg(test)]
mod operator_tests {
    use super::{Operator, parse_operator};

    #[test]
    fn single_operator_launches_apps_with_short_selectors() {
        assert_eq!(
            parse_operator("§Appname"),
            Some(Operator::OnlineLaunch("Appname"))
        );
        assert_eq!(
            parse_operator("§abcdefghijklmnop"),
            Some(Operator::OnlineLaunch("abcdefghijklmnop"))
        );
        assert_eq!(parse_operator("§é"), Some(Operator::OnlineLaunch("é")));
    }

    #[test]
    fn empty_forms_select_or_drop_default_and_closed_form_drops_named_slot() {
        assert_eq!(parse_operator("§"), Some(Operator::DefaultSlot));
        assert_eq!(parse_operator("§§"), Some(Operator::DropDefaultSlot));
        assert_eq!(parse_operator("§sh1§"), Some(Operator::DropSlot("sh1")));
        assert_eq!(
            parse_operator("§abcdefghijklmnopq§"),
            Some(Operator::DropSlot("abcdefghijklmnopq"))
        );
    }

    #[test]
    fn retired_double_prefix_and_triple_operator_are_invalid() {
        for input in [
            "§§Appname",
            "§§§",
            "§§a§",
            "§§a b",
            "§§a\n",
            "§§abcdefghijklmnopq",
        ] {
            assert_eq!(parse_operator(input), None, "{input:?}");
        }
        for input in ["", "Appname", "§a§b", "§ app", "§a b", "§abcdefghijklmnopq"] {
            assert_eq!(parse_operator(input), None, "{input:?}");
        }
    }

    #[test]
    fn global_registry_has_unique_names_and_docs() {
        let mut seen = alloc::vec::Vec::new();
        for entry in super::global_entries() {
            assert!(
                !seen.contains(&entry.name),
                "duplicate global command name: {}",
                entry.name
            );
            seen.push(entry.name);
            assert!(!entry.summary.is_empty(), "{} missing summary", entry.name);
            assert!(!entry.keywords.is_empty(), "{} missing keywords", entry.name);
            assert!(!entry.usage.is_empty(), "{} missing usage", entry.name);
        }
    }

    #[test]
    fn help_and_man_are_generated_from_registry() {
        let help = super::help_lines(true).join("\n");
        for name in ["help", "man", "status", "ram", "log", "services", "tui"] {
            assert!(help.contains(name), "help missing {name}");
        }
        let man_env = super::man_lines("env").join("\n");
        assert!(man_env.contains("env (System)"));
        assert!(man_env.contains("env (VME)"));
        let man_missing = super::man_lines("does_not_exist").join("\n");
        assert!(man_missing.contains("unknown command"));
    }
}
