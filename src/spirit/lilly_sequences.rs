// Frame paths and 1× timings from the Lily preview, using the embedded pack names.
// Slimmed first-pass catalog: retains idle playback, pose/ambient transitions, and
// Codex handoff. Non-idle emotion/talk clips were removed as a first pass toward
// retiring the sprite-based Spirit Lilly path in favor of realtime emomodel rendering.
use super::{Clip, Pose};

pub(super) const CROSSED: &str = "Static_up/static.png";
pub(super) const UNCROSSED: &str = "Static_up/uncrossed.png";
pub(super) const HEADSET: &str = "Headset_up/static.png";
pub(super) const READING: &str = "Static_up/reading-book-v2.png";
pub(super) const TYPING: &str = "Freestyle_up/wireless-keyboard/frame_03.png";

macro_rules! clip {
    ($id:literal, $entry:ident -> $exit:ident, $first:expr, $dir:literal, $last:expr, $durations:expr) => {
        Clip {
            id: $id,
            entry: Pose::$entry,
            exit: Pose::$exit,
            frames: &[
                $first,
                concat!($dir, "/frame_02.png"),
                concat!($dir, "/frame_03.png"),
                concat!($dir, "/frame_04.png"),
                concat!($dir, "/frame_05.png"),
                concat!($dir, "/frame_06.png"),
                concat!($dir, "/frame_07.png"),
                concat!($dir, "/frame_08.png"),
                $last,
            ],
            durations: &$durations,
        }
    };
}

#[rustfmt::skip]
pub(super) static CLIPS: &[Clip] = &[
    clip!("Codex_up", Crossed -> Crossed, "Static_up/codex.png", "Static_up/wish-c", CROSSED, [450, 180, 180, 180, 180, 160, 240, 220, 450]),
    clip!("Transitions_up/crossing-arms", Uncrossed -> Crossed, UNCROSSED, "Transitions_up/crossing-arms", CROSSED, [250, 90, 90, 100, 100, 100, 90, 100, 250]),
    clip!("Fish-Face_up/pout", Uncrossed -> Uncrossed, UNCROSSED, "Fish-Face_up/pout", UNCROSSED, [450, 130, 150, 180, 200, 170, 150, 160, 450]),
    clip!("Headset_up/dance", Headset -> Headset, HEADSET, "Headset_up/dance", HEADSET, [450, 120, 140, 170, 160, 140, 130, 140, 450]),
    clip!("Transitions_up/headset-on", Uncrossed -> Headset, UNCROSSED, "Headset_up/put-on", HEADSET, [450, 120, 130, 140, 180, 130, 130, 140, 450]),
    clip!("Transitions_up/headset-off", Headset -> Uncrossed, HEADSET, "Headset_up/take-off", UNCROSSED, [450, 120, 130, 150, 160, 140, 130, 140, 450]),
    clip!("Idle_up/Crossed-Arms/idle-1", Crossed -> Crossed, CROSSED, "Idle_up/Crossed-Arms/idle-1", CROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Idle_up/Crossed-Arms/idle-2", Crossed -> Crossed, CROSSED, "Idle_up/Crossed-Arms/idle-2", CROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Idle_up/Crossed-Arms/idle-3", Crossed -> Crossed, CROSSED, "Idle_up/Crossed-Arms/idle-3", CROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Idle_up/Crossed-Arms/idle-4", Crossed -> Crossed, CROSSED, "Idle_up/Crossed-Arms/idle-4", CROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Idle_up/Crossed-Arms/idle-5", Crossed -> Crossed, CROSSED, "Idle_up/Crossed-Arms/idle-5", CROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Idle_up/Crossed-Arms/idle-6", Crossed -> Crossed, CROSSED, "Idle_up/Crossed-Arms/idle-6", CROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Idle_up/Crossed-Arms/idle-7", Crossed -> Crossed, CROSSED, "Idle_up/Crossed-Arms/idle-7", CROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Idle_up/Crossed-Arms/idle-scheming", Crossed -> Crossed, CROSSED, "Idle_up/Crossed-Arms/idle-scheming", CROSSED, [450, 120, 140, 140, 180, 130, 130, 140, 450]),
    clip!("Idle_up/Uncrossed-Arms/idle-1", Uncrossed -> Uncrossed, UNCROSSED, "Idle_up/Uncrossed-Arms/idle-1", UNCROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Idle_up/Uncrossed-Arms/idle-2", Uncrossed -> Uncrossed, UNCROSSED, "Idle_up/Uncrossed-Arms/idle-2", UNCROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Idle_up/Uncrossed-Arms/idle-evil-smirk", Uncrossed -> Uncrossed, UNCROSSED, "Idle_up/Uncrossed-Arms/idle-evil-smirk", UNCROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Idle_up/Uncrossed-Arms/idle-quiet-laugh", Uncrossed -> Uncrossed, UNCROSSED, "Idle_up/Uncrossed-Arms/idle-quiet-laugh", UNCROSSED, [450, 150, 140, 140, 160, 140, 150, 160, 450]),
    clip!("Transitions_up/neutral-to-crossed", Uncrossed -> Crossed, UNCROSSED, "Transitions_up/neutral-to-crossed", CROSSED, [250, 90, 90, 100, 100, 100, 90, 100, 250]),
    clip!("Transitions_up/book-open", Crossed -> Reading, CROSSED, "Reading_up/open-book", READING, [350, 130, 150, 150, 170, 150, 130, 160, 350]),
    clip!("Reading_up", Reading -> Reading, READING, "Reading_up", READING, [600, 180, 160, 160, 160, 170, 160, 200, 600]),
    clip!("Transitions_up/book-close", Reading -> Crossed, READING, "Reading_up/put-away", CROSSED, [350, 130, 150, 150, 170, 150, 130, 160, 350]),
    clip!("Transitions_up/unfolding-arms", Crossed -> Uncrossed, CROSSED, "Transitions_up/unfolding-arms", UNCROSSED, [250, 90, 90, 100, 100, 100, 90, 100, 250]),
    // The original nine keyboard frames are split around the hovering pose (03).
    Clip {
        id: "typing.enter", entry: Pose::Uncrossed, exit: Pose::Typing,
        frames: &[UNCROSSED, "Freestyle_up/wireless-keyboard/frame_02.png", TYPING],
        durations: &[450, 120, 140],
    },
    Clip {
        id: "typing.keys", entry: Pose::Typing, exit: Pose::Typing,
        frames: &[TYPING, "Freestyle_up/wireless-keyboard/frame_04.png", "Freestyle_up/wireless-keyboard/frame_05.png",
            "Freestyle_up/wireless-keyboard/frame_06.png", TYPING],
        durations: &[140, 160, 160, 160, 140],
    },
    Clip {
        id: "typing.exit", entry: Pose::Typing, exit: Pose::Uncrossed,
        frames: &[TYPING, "Freestyle_up/wireless-keyboard/frame_07.png", "Freestyle_up/wireless-keyboard/frame_08.png", UNCROSSED],
        durations: &[140, 140, 160, 450],
    },
];
