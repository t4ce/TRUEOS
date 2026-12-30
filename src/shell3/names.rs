use super::RgbaColor;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NameEntry {
    pub(super) name: &'static str,
    pub(super) color: RgbaColor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NameGroup {
    pub(super) name: &'static str,
    pub(super) names: &'static [NameEntry],
}
pub const GROUP_OPEN: char = '[';
pub const GROUP_CLOSE: char = ']';

const HV_GROUP_1: [NameEntry; 3] = [
    NameEntry {
        name: "status",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "peer",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "probe",
        color: RgbaColor::White,
    },
];

const HV_GROUP_2: [NameEntry; 5] = [
    NameEntry {
        name: "start",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "stop",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "pause",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "resume",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "kill",
        color: RgbaColor::White,
    },
];

pub(super) const HV_GROUPS: [NameGroup; 2] = [
    NameGroup {
        name: "",
        names: &HV_GROUP_1,
    },
    NameGroup {
        name: "",
        names: &HV_GROUP_2,
    },
];

const CMD_AKA_NAMES: [NameEntry; 0] = [];

const CAPTURE_NAMES: [NameEntry; 7] = [
    NameEntry {
        name: "pic",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "vid",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "aud",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "vaud",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "mic",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "cam",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "wake",
        color: RgbaColor::White,
    },
];

const CMD_APPDB_NAMES: [NameEntry; 0] = [];

pub(super) const CMD_GROUPS: [NameGroup; 2] = [
    NameGroup {
        name: "Aka",
        names: &CMD_AKA_NAMES,
    },
    NameGroup {
        name: "AppDB",
        names: &CMD_APPDB_NAMES,
    },
];

pub(super) const ADM_NAMES: &[NameEntry] = &[
    NameEntry {
        name: "cry",
        color: RgbaColor::Pink,
    },
    NameEntry {
        name: "sh3",
        color: RgbaColor::Pink,
    },
    NameEntry {
        name: "disc",
        color: RgbaColor::Pink,
    },
    NameEntry {
        name: "ui5",
        color: RgbaColor::Green,
    },
    NameEntry {
        name: "tlb",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "cpu",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "ram",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "smp",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "net",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "gpu",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "vcpy",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "font",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "keys",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "link",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "env",
        color: RgbaColor::White,
    },
    NameEntry {
        name: "log",
        color: RgbaColor::White,
    },
];

pub(super) const ADM_GROUPS: [NameGroup; 2] = [
    NameGroup {
        name: "System",
        names: ADM_NAMES,
    },
    NameGroup {
        name: "Capture",
        names: &CAPTURE_NAMES,
    },
];

/// Slot-specific VM environment controls; not a Tab mode.
pub(super) const VME_GROUP: NameGroup = NameGroup {
    name: "VME",
    names: &[
        NameEntry {
            name: "tui",
            color: RgbaColor::White,
        },
        NameEntry {
            name: "env",
            color: RgbaColor::White,
        },
        NameEntry {
            name: "smp",
            color: RgbaColor::White,
        },
        NameEntry {
            name: "esc",
            color: RgbaColor::White,
        },
        NameEntry {
            name: "stop",
            color: RgbaColor::White,
        },
        NameEntry {
            name: "pause",
            color: RgbaColor::White,
        },
        NameEntry {
            name: "resume",
            color: RgbaColor::White,
        },
        NameEntry {
            name: "kill",
            color: RgbaColor::White,
        },
    ],
};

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
}
