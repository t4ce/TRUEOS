//! The Lily preview's clip-boundary state machine. All durations are at 1×.
extern crate alloc;

use crate::tyche::SoftRng;
use alloc::collections::VecDeque;

#[path = "lilly_sequences.rs"]
mod catalog;

const QUEUE_CAPACITY: usize = 32;
const REST_POLL_MS: u64 = 50;
const SHARED_FRAME_MS: u16 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pose {
    Crossed,
    Uncrossed,
    Headset,
    Reading,
    Typing,
}

impl Pose {
    fn arms_only(self) -> bool {
        matches!(self, Self::Crossed | Self::Uncrossed)
    }
}

struct Clip {
    id: &'static str,
    entry: Pose,
    exit: Pose,
    frames: &'static [&'static str],
    durations: &'static [u16],
}

fn clip(id: &str) -> &'static Clip {
    catalog::CLIPS
        .iter()
        .find(|clip| clip.id == id)
        .expect("Lilly clip id")
}

#[cfg(test)]
pub(super) fn frame_paths() -> impl Iterator<Item = &'static str> {
    catalog::CLIPS
        .iter()
        .flat_map(|clip| clip.frames.iter().copied())
}

#[deprecated(
    note = "Sprite-based Spirit Lilly contextual actions are deprecated in favor of realtime emomodel rendering"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Contextual {
    Angry,
    Blush,
    Confused,
    Cry,
    Disapprove,
    Drink,
    Eat,
    Flirt,
    Wave,
    Tired,
    Grimace,
    Silly,
    Scared,
    Nod,
    Idea,
    Happy,
}

#[allow(deprecated)]
impl Contextual {
    pub(crate) fn from_word(word: &str) -> Option<Self> {
        use Contextual::*;
        const NAMES: [(&str, Contextual); 16] = [
            ("Angry", Angry),
            ("Blush", Blush),
            ("Confused", Confused),
            ("Cry", Cry),
            ("Disapprove", Disapprove),
            ("Drink", Drink),
            ("Eat", Eat),
            ("Flirt", Flirt),
            ("Wave", Wave),
            ("Tired", Tired),
            ("Grimace", Grimace),
            ("Silly", Silly),
            ("Scared", Scared),
            ("Nod", Nod),
            ("Idea", Idea),
            ("Happy", Happy),
        ];
        NAMES
            .iter()
            .find_map(|(name, action)| name.eq_ignore_ascii_case(word).then_some(*action))
    }
}

/// Multiple Talk moods can share a single burst.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TalkMoods(u8);

impl TalkMoods {
    pub(crate) const ANNOYED: u8 = 1;
    pub(crate) const CALM: u8 = 2;
    pub(crate) const EXCITED: u8 = 4;
    pub(crate) const SHY: u8 = 8;

    pub(crate) const fn from_bits(bits: u8) -> Self {
        Self(bits & 0x0f)
    }

    pub(crate) const fn bits(self) -> u8 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SpeechTurn {
    pub(crate) vm_id: u8,
    pub(crate) generation: u64,
    pub(crate) turn: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpeechCue {
    Continue,
    Thought,
    Answer,
    Done,
    End,
    Abort,
}

const IDLES: [&str; 13] = [
    "Fish-Face_up/pout",
    "Idle_up/Crossed-Arms/idle-1",
    "Idle_up/Crossed-Arms/idle-2",
    "Idle_up/Crossed-Arms/idle-3",
    "Idle_up/Crossed-Arms/idle-4",
    "Idle_up/Crossed-Arms/idle-5",
    "Idle_up/Crossed-Arms/idle-6",
    "Idle_up/Crossed-Arms/idle-7",
    "Idle_up/Crossed-Arms/idle-scheming",
    "Idle_up/Uncrossed-Arms/idle-1",
    "Idle_up/Uncrossed-Arms/idle-2",
    "Idle_up/Uncrossed-Arms/idle-evil-smirk",
    "Idle_up/Uncrossed-Arms/idle-quiet-laugh",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum IdleMode {
    #[default]
    Normal,
    Sound,
    Reading,
    Typing,
    Talk(TalkMoods),
}

impl IdleMode {
    fn ambient_clip(self) -> Option<&'static Clip> {
        Some(clip(match self {
            Self::Sound => "Headset_up/dance",
            Self::Reading => "Reading_up",
            Self::Typing => "typing.keys",
            Self::Normal | Self::Talk(_) => return None,
        }))
    }

    fn talk_moods(self) -> u8 {
        match self {
            Self::Talk(moods) => moods.bits(),
            _ => 0,
        }
    }
}

#[derive(Clone, Copy)]
struct Request {
    clip: &'static Clip,
    slow: bool,
    talk: u8,
    speech_turn: Option<SpeechTurn>,
}

impl Request {
    fn new(clip: &'static Clip) -> Self {
        Self {
            clip,
            slow: false,
            talk: 0,
            speech_turn: None,
        }
    }

    fn speech_cue(clip: &'static Clip, turn: SpeechTurn) -> Self {
        Self {
            speech_turn: Some(turn),
            ..Self::new(clip)
        }
    }
}

#[derive(Clone, Copy)]
struct End {
    source: &'static str,
    automatic: bool,
    talk: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Playback {
    pub(super) frames: &'static [&'static str],
    durations: &'static [u16],
    first: usize,
    short_start: bool,
    short_end: bool,
    slow: bool,
    pub(super) crossed_for_collapse: bool,
}

impl Playback {
    fn holding(pose: Pose, crossed_for_collapse: bool) -> Self {
        let frames: &[&str] = match pose {
            Pose::Crossed => &[catalog::CROSSED],
            Pose::Uncrossed => &[catalog::UNCROSSED],
            Pose::Headset => &[catalog::HEADSET],
            Pose::Reading => &[catalog::READING],
            Pose::Typing => &[catalog::TYPING],
        };
        Self {
            frames,
            durations: &[REST_POLL_MS as u16],
            first: 0,
            short_start: false,
            short_end: false,
            slow: false,
            crossed_for_collapse,
        }
    }

    fn frame_ms(self, index: usize) -> u64 {
        let mut ms = self.durations[index];
        if (index == 0 && self.short_start) || (index + 1 == self.frames.len() && self.short_end) {
            ms = ms.min(SHARED_FRAME_MS);
        }
        if self.slow {
            u64::from(ms) * 3 / 2
        } else {
            u64::from(ms)
        }
    }

    pub(super) fn duration_ms(self) -> u64 {
        (self.first..self.frames.len())
            .map(|index| self.frame_ms(index))
            .sum()
    }

    pub(super) fn frame_index(self, mut elapsed_ms: u64) -> usize {
        for index in self.first..self.frames.len() {
            let duration = self.frame_ms(index);
            if elapsed_ms < duration {
                return index;
            }
            elapsed_ms -= duration;
        }
        self.frames.len() - 1
    }
}

/// Routes form a tree, with Uncrossed between the three accessories and Crossed.
fn route_step(from: Pose, to: Pose) -> Option<&'static Clip> {
    use Pose::*;
    Some(clip(match (from, to) {
        (from, to) if from == to => return None,
        (Crossed, Reading) => "Transitions_up/book-open",
        (Crossed, _) => "Transitions_up/unfolding-arms",
        (Uncrossed, Headset) => "Transitions_up/headset-on",
        (Uncrossed, Typing) => "typing.enter",
        (Uncrossed, _) => "Transitions_up/crossing-arms",
        (Headset, _) => "Transitions_up/headset-off",
        (Reading, _) => "Transitions_up/book-close",
        (Typing, _) => "typing.exit",
    }))
}

pub(super) struct Sequencer {
    rng: SoftRng,
    queue: VecDeque<Request>,
    pose: Pose,
    mode: IdleMode,
    ambient_mode: IdleMode,
    window_sound: bool,
    return_pose: Option<Pose>,
    idle_at_ms: Option<u64>,
    previous: Option<End>,
    idle_draws: u16,
    last_idle: Option<usize>,
}

impl Sequencer {
    pub(super) fn new(rng: SoftRng) -> Self {
        Self {
            rng,
            queue: VecDeque::new(),
            pose: Pose::Crossed,
            mode: IdleMode::Normal,
            ambient_mode: IdleMode::Normal,
            window_sound: false,
            return_pose: None,
            idle_at_ms: None,
            previous: None,
            idle_draws: 0,
            last_idle: None,
        }
    }

    pub(super) fn mode(&self) -> IdleMode {
        self.mode
    }

    pub(super) fn ambient_mode(&self) -> IdleMode {
        self.ambient_mode
    }

    pub(super) fn set_mode(&mut self, mode: IdleMode) {
        let mode = match mode {
            // Talk sprite playback is deprecated/no-op in favor of realtime emomodel rendering.
            IdleMode::Talk(_) => return,
            ambient => {
                self.ambient_mode = ambient;
                self.window_sound = false;
                ambient
            }
        };
        self.apply_control_mode(mode);
    }

    fn control_mode(&self) -> IdleMode {
        self.mode
    }

    fn apply_control_mode(&mut self, mode: IdleMode) {
        self.apply_mode(mode);
    }

    fn apply_mode(&mut self, mode: IdleMode) {
        if self.mode == mode {
            return;
        }
        if mode.ambient_clip().is_some() && self.return_pose.is_none() {
            let pose = self.queued_pose();
            self.return_pose = Some(if pose.arms_only() {
                pose
            } else if self.pose.arms_only() {
                self.pose
            } else {
                Pose::Crossed
            });
        }
        self.queue
            .retain(|request| request.talk == 0 || request.talk & mode.talk_moods() != 0);
        self.mode = mode;
        self.idle_at_ms = None;
    }

    pub(super) fn set_window_sound(&mut self, selected: bool) {
        let control_mode = self.control_mode();
        if selected {
            if control_mode != IdleMode::Sound && self.ambient_mode != IdleMode::Sound {
                self.window_sound = true;
                if control_mode.talk_moods() == 0 {
                    self.apply_control_mode(IdleMode::Sound);
                }
            }
        } else if self.window_sound {
            self.window_sound = false;
            if control_mode.talk_moods() == 0 {
                self.apply_control_mode(self.ambient_mode);
            }
        }
    }

    pub(super) fn speech_event(&mut self, _turn: SpeechTurn, _stream: u64, _cue: SpeechCue) {
        // Deprecated/no-op: speech-driven sprite cues are retired in favor of realtime emomodel rendering.
    }

    pub(super) fn speech_stream(&self) -> Option<u64> {
        None
    }

    pub(super) fn observe_speech_stream(&mut self, _stream: u64, _active: bool, _now_ms: u64) {
        // Deprecated/no-op.
    }

    pub(super) fn shift_deadlines(&mut self, paused_ms: u64) {
        if let Some(deadline) = self.idle_at_ms.as_mut() {
            *deadline = deadline.saturating_add(paused_ms);
        }
    }

    fn queued_pose(&self) -> Pose {
        self.queue
            .back()
            .map_or(self.pose, |request| request.clip.exit)
    }

    #[allow(deprecated)]
    pub(super) fn enqueue(&mut self, _action: Contextual) -> bool {
        // Deprecated/no-op: contextual sprite playback is retired in favor of realtime emomodel rendering.
        true
    }

    fn talk_requests(&mut self, _moods: u8) -> Option<[Request; 2]> {
        None
    }

    fn idle_target(&self, _from: Pose) -> Option<Pose> {
        self.mode
            .ambient_clip()
            .map(|clip| clip.entry)
            .or(self.return_pose)
    }

    fn transition(&mut self, step: &'static Clip, collapse: bool) -> Playback {
        let variant = if step.id == "Transitions_up/crossing-arms" && self.rng.bool() {
            clip("Transitions_up/neutral-to-crossed")
        } else {
            step
        };
        self.play(Request::new(variant), true, collapse)
    }

    fn play(&mut self, request: Request, automatic: bool, collapse: bool) -> Playback {
        let clip = request.clip;
        let talk = request.talk != 0;
        let first = usize::from(self.previous.is_some_and(|end| {
            end.source == clip.frames[0] && (end.automatic || automatic || (end.talk && talk))
        }));
        let next = self.queue.front();
        let target = if collapse {
            Some(Pose::Crossed)
        } else {
            next.map(|request| request.clip.entry)
                .or_else(|| self.idle_target(clip.exit))
        };
        let last = clip.frames[clip.frames.len() - 1];
        let short_end = automatic
            || target
                .and_then(|target| route_step(clip.exit, target))
                .is_some_and(|step| step.frames[0] == last)
            || (talk && next.is_some_and(|next| next.talk != 0 && next.clip.frames[0] == last));
        self.pose = clip.exit;
        self.previous = Some(End {
            source: last,
            automatic,
            talk,
        });
        self.idle_at_ms = None;
        Playback {
            frames: clip.frames,
            durations: clip.durations,
            first,
            short_start: automatic,
            short_end,
            slow: request.slow,
            crossed_for_collapse: false,
        }
    }

    pub(super) fn next(&mut self, now_ms: u64, collapse: bool) -> Playback {
        if collapse {
            self.idle_at_ms = None;
            if let Some(step) = route_step(self.pose, Pose::Crossed) {
                return self.transition(step, true);
            }
            self.previous = None;
            return Playback::holding(Pose::Crossed, true);
        }

        if let Some(request) = self.queue.front().copied() {
            if let Some(step) = route_step(self.pose, request.clip.entry) {
                return self.transition(step, false);
            }
            self.queue.pop_front();
            return self.play(request, false, false);
        }

        if let Some(target) = self.idle_target(self.pose) {
            if let Some(step) = route_step(self.pose, target) {
                return self.transition(step, false);
            }
            if self.mode.ambient_clip().is_none() {
                self.return_pose = None;
            }
        }

        self.previous = None;
        let ambient = self.mode.ambient_clip();
        if ambient.is_none() && !self.pose.arms_only() {
            return Playback::holding(self.pose, false);
        }
        let deadline = *self
            .idle_at_ms
            .get_or_insert_with(|| now_ms + 3000 + self.rng.usize_below(2001) as u64);
        if now_ms < deadline {
            return Playback::holding(self.pose, false);
        }
        if let Some(clip) = ambient {
            return self.play(Request::new(clip), false, false);
        }
        let index = rotation(
            &mut self.rng,
            IDLES.len(),
            &mut self.idle_draws,
            &mut self.last_idle,
        );
        self.queue.push_back(Request::new(clip(IDLES[index])));
        self.next(now_ms, false)
    }
}

fn rotation(rng: &mut SoftRng, len: usize, drawn: &mut u16, last: &mut Option<usize>) -> usize {
    let full = (1 << len) - 1;
    if *drawn == full {
        *drawn = 0;
    }
    let mut choices = full & !*drawn;
    if choices.count_ones() > 1 {
        if let Some(last) = *last {
            choices &= !(1 << last);
        }
    }
    let wanted = rng.usize_below(choices.count_ones() as usize);
    let index = (0..len)
        .filter(|index| choices & (1 << index) != 0)
        .nth(wanted)
        .unwrap();
    *drawn |= 1 << index;
    *last = Some(index);
    index
}
