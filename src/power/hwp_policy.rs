//! Pure HWP policy: performance levels, per-core-kind settings and profiles.
//!
//! Levels are resolved against each CPU's own capabilities word, because HWP
//! performance values are abstract and differ between P and E cores.
use alloc::{format, string::String};

const ACTIVITY_WINDOW: u64 = 0x3ff << 32;
const RAW_FLAG: u64 = 0x100;

/// A performance level that each CPU resolves from its own capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Lowest,
    Efficient,
    Guaranteed,
    Highest,
    Raw(u8),
}

impl Level {
    const fn encode(self) -> u64 {
        match self {
            Self::Lowest => 0,
            Self::Efficient => 1,
            Self::Guaranteed => 2,
            Self::Highest => 3,
            Self::Raw(value) => RAW_FLAG | value as u64,
        }
    }

    fn decode(bits: u64) -> Self {
        match bits {
            0 => Self::Lowest,
            1 => Self::Efficient,
            2 => Self::Guaranteed,
            bits if bits & RAW_FLAG != 0 => Self::Raw(bits as u8),
            _ => Self::Highest,
        }
    }

    fn resolve(self, capabilities: u64) -> u64 {
        match self {
            Self::Lowest => (capabilities >> 24) & 0xff,
            Self::Efficient => (capabilities >> 16) & 0xff,
            Self::Guaranteed => (capabilities >> 8) & 0xff,
            Self::Highest => capabilities & 0xff,
            Self::Raw(value) => u64::from(value),
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "lowest" | "low" | "min" => Some(Self::Lowest),
            "efficient" | "eff" => Some(Self::Efficient),
            "guaranteed" | "base" => Some(Self::Guaranteed),
            "highest" | "high" | "max" | "turbo" => Some(Self::Highest),
            number => number
                .parse::<u8>()
                .ok()
                .filter(|&value| value != 0)
                .map(Self::Raw),
        }
    }

    pub fn describe(self) -> String {
        match self {
            Self::Lowest => "lowest".into(),
            Self::Efficient => "efficient".into(),
            Self::Guaranteed => "guaranteed".into(),
            Self::Highest => "highest".into(),
            Self::Raw(value) => format!("{value}"),
        }
    }
}

/// What to ask of one kind of core: a performance window and a preference
/// from 0 (fastest) to 255 (most efficient).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    pub min: Level,
    pub max: Level,
    pub epp: u8,
}

impl Setting {
    pub const fn pack(self) -> u64 {
        self.min.encode() | self.max.encode() << 16 | (self.epp as u64) << 32
    }

    pub fn unpack(bits: u64) -> Self {
        Self {
            min: Level::decode(bits & 0x1ff),
            max: Level::decode((bits >> 16) & 0x1ff),
            epp: (bits >> 32) as u8,
        }
    }

    pub fn describe(self) -> String {
        format!(
            "min={} max={} epp={}",
            self.min.describe(),
            self.max.describe(),
            self.epp
        )
    }

    /// Changes one field from text such as `max highest`, `min 30` or
    /// `epp balanced`.
    pub fn edit(self, text: &str) -> Result<Self, &'static str> {
        let mut words = text.split_whitespace();
        let (Some(field), Some(value), None) = (words.next(), words.next(), words.next()) else {
            return Err("expected: min|max|epp VALUE");
        };
        let mut next = self;
        match field {
            "min" => {
                next.min = Level::parse(value)
                    .ok_or("level: lowest, efficient, guaranteed, highest or 1-255")?
            }
            "max" => {
                next.max = Level::parse(value)
                    .ok_or("level: lowest, efficient, guaranteed, highest or 1-255")?
            }
            "epp" => {
                next.epp =
                    parse_epp(value).ok_or("epp: performance, balanced, power, saver or 0-255")?
            }
            _ => return Err("expected: min|max|epp VALUE"),
        }
        Ok(next)
    }
}

fn parse_epp(text: &str) -> Option<u8> {
    match text {
        "performance" | "perf" => Some(0),
        "balanced" | "balance" => Some(0x80),
        "power" | "efficient" => Some(0xc0),
        "saver" | "powersave" => Some(0xff),
        number => number.parse().ok(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Performance,
    Balanced,
    Efficient,
    Low,
}

impl Profile {
    pub const ALL: [Self; 4] = [
        Self::Performance,
        Self::Balanced,
        Self::Efficient,
        Self::Low,
    ];

    pub const fn setting(self) -> Setting {
        match self {
            Self::Performance => Setting {
                min: Level::Guaranteed,
                max: Level::Highest,
                epp: 0,
            },
            Self::Balanced => Setting {
                min: Level::Lowest,
                max: Level::Highest,
                epp: 0x80,
            },
            Self::Efficient => Setting {
                min: Level::Lowest,
                max: Level::Guaranteed,
                epp: 0xc0,
            },
            // About what the firmware leaves: the most efficient level, no more.
            Self::Low => Setting {
                min: Level::Lowest,
                max: Level::Efficient,
                epp: 0xff,
            },
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Performance => "Performance",
            Self::Balanced => "Balanced",
            Self::Efficient => "Efficient",
            Self::Low => "Low",
        }
    }

    pub const fn index(self) -> u8 {
        self as u8
    }

    pub fn from_index(index: u8) -> Option<Self> {
        Self::ALL.get(usize::from(index)).copied()
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|profile| profile.name().eq_ignore_ascii_case(text))
    }
}

/// Builds the HWP request word for one CPU, or `None` if its capabilities are
/// empty. The result always satisfies lowest <= min <= max <= highest.
pub fn resolve_request(
    capabilities: u64,
    previous: u64,
    setting: Setting,
    epp_supported: bool,
) -> Option<u64> {
    let highest = capabilities & 0xff;
    if highest == 0 {
        return None;
    }
    let lowest = ((capabilities >> 24) & 0xff).clamp(1, highest);
    let minimum = setting.min.resolve(capabilities).clamp(lowest, highest);
    let maximum = setting.max.resolve(capabilities).clamp(minimum, highest);
    let epp = if epp_supported {
        u64::from(setting.epp) << 24
    } else {
        0
    };
    Some((previous & ACTIVITY_WINDOW) | minimum | maximum << 8 | epp)
}

#[cfg(test)]
mod tests {
    use super::*;

    // highest 0x30, guaranteed 0x12, efficient 0x08, lowest 0x04
    const CAPABILITIES: u64 = 0x0408_1230;

    fn fields(request: u64) -> (u64, u64, u64, u64) {
        (
            request & 0xff,
            (request >> 8) & 0xff,
            (request >> 16) & 0xff,
            (request >> 24) & 0xff,
        )
    }

    #[test]
    fn performance_spans_guaranteed_to_highest_and_keeps_the_activity_window() {
        let previous = (0x55 << 32) | (0x80 << 24) | (0x10 << 16) | 0x0505;
        let request =
            resolve_request(CAPABILITIES, previous, Profile::Performance.setting(), true).unwrap();
        assert_eq!(fields(request), (0x12, 0x30, 0, 0));
        assert_eq!(request & ACTIVITY_WINDOW, 0x55 << 32);
        assert_eq!(request >> 42, 0);
    }

    #[test]
    fn profiles_resolve_against_each_cpus_own_capabilities() {
        let balanced = resolve_request(CAPABILITIES, 0, Profile::Balanced.setting(), true).unwrap();
        assert_eq!(fields(balanced), (0x04, 0x30, 0, 0x80));
        let low = resolve_request(CAPABILITIES, 0, Profile::Low.setting(), true).unwrap();
        assert_eq!(fields(low), (0x04, 0x08, 0, 0xff));
        let efficient =
            resolve_request(CAPABILITIES, 0, Profile::Efficient.setting(), true).unwrap();
        assert_eq!(fields(efficient), (0x04, 0x12, 0, 0xc0));
    }

    #[test]
    fn preference_stays_clear_when_unsupported() {
        let request =
            resolve_request(CAPABILITIES, 0xff00_0000, Profile::Low.setting(), false).unwrap();
        assert_eq!(request >> 24, 0);
    }

    #[test]
    fn requests_are_clamped_into_the_capability_range() {
        assert_eq!(
            resolve_request(0, 0, Profile::Performance.setting(), true),
            None
        );
        let wide = Setting {
            min: Level::Raw(1),
            max: Level::Raw(200),
            epp: 0,
        };
        let request = resolve_request(CAPABILITIES, 0, wide, true).unwrap();
        assert_eq!(fields(request), (0x04, 0x30, 0, 0));
        let inverted = Setting {
            min: Level::Highest,
            max: Level::Lowest,
            epp: 0,
        };
        let request = resolve_request(CAPABILITIES, 0, inverted, true).unwrap();
        assert_eq!(fields(request), (0x30, 0x30, 0, 0));
        // guaranteed above highest must not push the minimum past the maximum
        let request =
            resolve_request(0x0000_4020, 0, Profile::Performance.setting(), true).unwrap();
        assert_eq!(fields(request), (0x20, 0x20, 0, 0));
    }

    #[test]
    fn settings_round_trip_through_their_packed_form() {
        for profile in Profile::ALL {
            let setting = profile.setting();
            assert_eq!(Setting::unpack(setting.pack()), setting);
        }
        let custom = Setting {
            min: Level::Raw(30),
            max: Level::Efficient,
            epp: 77,
        };
        assert_eq!(Setting::unpack(custom.pack()), custom);
    }

    #[test]
    fn text_edits_change_one_field_and_reject_bad_input() {
        let base = Profile::Performance.setting();
        assert_eq!(base.edit("max 40").unwrap().max, Level::Raw(40));
        assert_eq!(base.edit("min lowest").unwrap().min, Level::Lowest);
        assert_eq!(base.edit("epp balanced").unwrap().epp, 0x80);
        assert!(base.edit("max 0").is_err());
        assert!(base.edit("max 300").is_err());
        assert!(base.edit("epp 256").is_err());
        assert!(base.edit("turbo on").is_err());
        assert!(base.edit("max").is_err());
        assert!(base.edit("max 1 2").is_err());
    }

    #[test]
    fn profiles_parse_by_name_and_index() {
        assert_eq!(Profile::parse("performance"), Some(Profile::Performance));
        assert_eq!(Profile::parse("LOW"), Some(Profile::Low));
        assert_eq!(Profile::parse("turbo"), None);
        for profile in Profile::ALL {
            assert_eq!(Profile::from_index(profile.index()), Some(profile));
        }
        assert_eq!(Profile::from_index(9), None);
    }
}
