//! Window ownership and placement over UI4 frames.
//!
//! The broker contains no rendering, decorations, input policy, guest
//! transport, or Blueprint ABI. A later transport must derive `WindowOwner`
//! from its trusted execution context rather than accepting it from a client.

use alloc::vec::Vec;
use embassy_sync::{
    signal::Signal,
    watch::{Receiver as WatchReceiver, Watch},
};
use heapless::Deque;
use spin::Mutex;
use trueos_crypto::VmxPermission::{self, MoveWindow, ResizeWindow};
use trueos_time::{Duration, Instant, Timer};

use super::{DamageRect, DamageRegion, FrameBuffering, FrameHandle, OutputId};

pub(super) const MAX_WINDOWS: usize = 256;
const _: () = assert!(MAX_WINDOWS < super::layer_contract::BACKGROUND_TARGET_BIT as usize);
// Temporary static30 composition probe: one trusted app session owns all 30
// test windows. Plane assignment is independent of session ownership, while
// MAX_WINDOWS remains only the broker registry's hard storage bound.
const MAX_WINDOWS_PER_SESSION: usize = 32;
const MAX_SESSIONS: usize = MAX_WINDOWS;
/// UI4 uses the application carriers advertised for each output. Nonzero
/// application slots are lease planes: one frame each, presented by the display engine and
/// eligible for direct scanout. Plane 0 is the stack, where every frame which
/// holds no lease presents together through one ordered painter submission.
///
/// Create/close rebalancing gives the highest frames in broker-z order
/// the lease planes, preserving that base order in the display engine; every
/// lower frame shares Slot0. Focus moves one window to the top while preserving
/// the relative order of every other window. Motion only refreshes its leases.
/// No admission ever fails: a frame which wins
/// no lease is still presented, composed, and movable. This policy does not
/// consult content, cadence or buffering. A layered window costs two slots:
/// both members hold adjacent leases or both compose on Slot0. Hot interaction
/// retains plane order; focus reassigns a complete top suffix transactionally.
pub(super) const STACK_PLANE_SLOT: usize = super::PRIMARY_PLANE_SLOT;
const FIRST_LEASE_PLANE_SLOT: usize = STACK_PLANE_SLOT + 1;
pub(super) const LEASE_PLANE_COUNT: usize = 3;
const MAX_LEASE_PLANE_COUNT: usize = 4;
pub(crate) const WINDOW_BROKER_SNAPSHOT_PERIOD_MS: u64 = 3_000;
const WINDOW_BROKER_SNAPSHOT_RECEIVERS: usize = 8;
const WINDOW_FIRST_PRESENTATION_QUEUE_CAP: usize = 32;
/// Title metadata is broker-owned but not currently compositor-rendered.
/// Keep it bounded and allocation-free because it is copied into snapshots.
pub(crate) const MAX_WINDOW_TITLE_BYTES: usize = 120;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WindowOwner {
    Kernel,
    /// Temporary trusted-app identity used before Blueprint transport exists.
    KernelApp(u8),
    Vm(u8),
}

impl WindowOwner {
    /// Stable trusted identities for the kernel producers currently mapped
    /// into the UI4 frame/window model. Keep these assignments in one place so
    /// newly reactivated producers cannot silently collide.
    pub(crate) const VIDEO_PLAYER: Self = Self::KernelApp(2);
    pub(crate) const GPGPU_PREVIEW: Self = Self::KernelApp(5);
    pub(crate) const COLOR_PICKER_SERVICE: Self = Self::KernelApp(6);
    pub(crate) const SVG_OUTLINE_PROBE: Self = Self::KernelApp(7);
    pub(crate) const LINK_SERVICE: Self = Self::KernelApp(9);
    pub(crate) const CODEX_PROMPT_SERVICE: Self = Self::KernelApp(10);
    pub(crate) const SHELL3_SERVICE: Self = Self::KernelApp(11);
    pub(crate) const CHROMA_SERVICE: Self = Self::KernelApp(12);

    /// Stable, allocation-free producer name for diagnostics. The enum still
    /// carries the application or VM instance where the name is shared.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Kernel => "kernel",
            Self::VIDEO_PLAYER => "video-player",
            Self::GPGPU_PREVIEW => "gpgpu-preview",
            Self::COLOR_PICKER_SERVICE => "color-picker-service",
            Self::SVG_OUTLINE_PROBE => "svg-outline-probe",
            Self::LINK_SERVICE => "link-service",
            Self::CODEX_PROMPT_SERVICE => "codex-prompt-service",
            Self::SHELL3_SERVICE => "shell3-service",
            Self::CHROMA_SERVICE => "chroma-service",
            Self::KernelApp(_) => "kernel-app",
            Self::Vm(_) => "blueprint-vm",
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[repr(transparent)]
pub(crate) struct WindowId(u32);

impl WindowId {
    pub(crate) const fn from_raw(raw: u32) -> Option<Self> {
        if raw == 0 { None } else { Some(Self(raw)) }
    }

    pub(crate) const fn raw(self) -> u32 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
#[repr(transparent)]
pub(crate) struct WindowSessionId(u32);

impl WindowSessionId {
    pub(crate) const fn from_raw(raw: u32) -> Option<Self> {
        if raw == 0 { None } else { Some(Self(raw)) }
    }

    pub(crate) const fn raw(self) -> u32 {
        self.0
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WindowState {
    Pending,
    Ready,
    Closing,
    Closed,
}

/// Fixed presentation target selected when a broker window is created.
/// Runtime migration is deliberately not part of this contract.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WindowPlane {
    Primary,
    Universal(u8),
    /// UI4's topmost software-cursor/interaction plane. The slot-4 service,
    /// rather than the application compositor, paints this window.
    Interaction,
}

impl WindowPlane {
    pub(crate) const fn slot(self) -> usize {
        match self {
            Self::Primary => super::PRIMARY_PLANE_SLOT,
            Self::Universal(slot) => slot as usize,
            Self::Interaction => super::INTERACTION_OVERLAY_PLANE_SLOT,
        }
    }

    pub(crate) const fn is_application(self) -> bool {
        !matches!(self, Self::Interaction)
    }

    /// Interaction is above all application carriers despite its stable slot
    /// number being below the optional application slot.
    pub(crate) const fn stack_rank(self) -> usize {
        if matches!(self, Self::Interaction) { usize::MAX } else { self.slot() }
    }

    const fn valid(self) -> bool {
        match self {
            Self::Primary => true,
            Self::Universal(slot) => {
                slot > 0 && super::is_application_plane_slot(slot as usize)
            }
            Self::Interaction => true,
        }
    }

    const fn from_slot(slot: usize) -> Option<Self> {
        match slot {
            super::PRIMARY_PLANE_SLOT => Some(Self::Primary),
            slot if slot > 0 && super::is_application_plane_slot(slot) => Some(Self::Universal(slot as u8)),
            _ => None,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct WindowPlacement {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) z: i32,
    pub(crate) opacity: u8,
    pub(crate) visible: bool,
}

impl WindowPlacement {
    /// Minimum extent for regular broker-managed frame resize requests.
    fn with_minimum_resize_extent(self) -> Self {
        Self {
            width: self.width.max(32),
            height: self.height.max(32),
            ..self
        }
    }

    const fn valid(self) -> bool {
        self.width != 0 && self.height != 0
    }
}

/// Broker-owned interaction policy for one window.
///
/// Moving frame geometry is a UI4 operation and does not imply that the
/// producer implements an input callback queue or dynamic resize. This keeps
/// simple GPU producers movable without feeding them events
/// they cannot consume or changing the render-target extent behind them.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct WindowInteraction {
    pub(crate) movable: bool,
    /// Enables top-center maximize plus half-screen and quadrant docking.
    pub(crate) maximizable: bool,
    pub(crate) receives_input: bool,
    /// Deliver a primary selection gesture to compact app-owned controls.
    pub(crate) primary_activation: bool,
    /// Whether the window participates in cursor selection and pointer hit tests.
    pub(crate) hit_testable: bool,
    /// The producer can replace its complete frame allocation after a
    /// dock/restore extent notification. Fixed-size producers still dock as a
    /// broker-owned 1:1 centering operation inside the selected region.
    pub(crate) resize_on_maximize: bool,
}

/// What UI4 does with Escape for one selected frame.
///
/// Closing is deliberately the default: frames behave like ordinary app
/// windows unless that particular frame explicitly reserves Escape for its
/// own interaction.  This is a frame property rather than an owner property
/// so a dialog and its parent can choose independently.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(u32)]
pub(crate) enum Ui4FrameEscapeKeyAction {
    #[default]
    Close = 0,
    DeliverToApplication = 1,
}

impl WindowInteraction {
    /// UI4 may translate the frame, while its producer remains independent of
    /// pointer/keyboard delivery and keeps a fixed pixel extent.
    pub(crate) const MOVABLE_FRAME: Self = Self {
        movable: true,
        maximizable: true,
        receives_input: false,
        primary_activation: false,
        hit_testable: true,
        resize_on_maximize: false,
    };

    /// The producer consumes application input and can be centered/restored,
    /// but its native frame extent remains fixed throughout that transition.
    pub(crate) const APPLICATION_FIXED_FRAME: Self = Self {
        movable: true,
        maximizable: true,
        receives_input: true,
        primary_activation: false,
        hit_testable: true,
        resize_on_maximize: false,
    };

    /// Full broker interaction for producers which drain owner events and can
    /// replace their frame allocation after a resize notification.
    pub(crate) const APPLICATION: Self = Self {
        movable: true,
        maximizable: true,
        receives_input: true,
        primary_activation: false,
        hit_testable: true,
        resize_on_maximize: true,
    };
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct WindowCreate {
    pub(crate) owner: WindowOwner,
    pub(crate) session: WindowSessionId,
    pub(crate) frame: FrameHandle,
    pub(crate) output: OutputId,
    pub(crate) plane: WindowPlane,
    pub(crate) placement: WindowPlacement,
    pub(crate) interaction: WindowInteraction,
}

/// Optional work performed while a session still owns coherent published
/// frames. Ordinary teardown remains allocation-free and captures nothing.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct WindowSessionCloseRequest<'a> {
    persist_final_frame: bool,
    final_frame_name: Option<&'a str>,
    animate: bool,
    puff: bool,
    direct_plane_scaling: bool,
    retire_frames: bool,
}

impl<'a> WindowSessionCloseRequest<'a> {
    /// Persist the last published frame under UI4's owner-derived identity.
    pub(crate) const fn persist_final_frame(mut self) -> Self {
        self.persist_final_frame = true;
        self
    }

    /// Persist the last published frame under an explicit stable identity.
    pub(crate) const fn persist_final_frame_as(mut self, name: &'a str) -> Self {
        self.persist_final_frame = true;
        self.final_frame_name = Some(name);
        self
    }

    /// Keep each published window alive as a compositor-owned exit visual.
    /// The producer retains ownership of the underlying frames.
    pub(crate) const fn animate(mut self) -> Self {
        self.animate = true;
        self.puff = true;
        self
    }

    /// Animate the close and transfer the detached frame lifetime to UI4.
    pub(crate) const fn animate_and_retire_frames(mut self) -> Self {
        self.animate = true;
        self.puff = true;
        self.retire_frames = true;
        self
    }

    /// Slightly enlarge and fade direct planes using only pipe-scaler geometry and
    /// constant alpha. The exact published allocation and source geometry
    /// remain unchanged until the final SURFLIVE-backed retirement.
    pub(crate) const fn direct_plane_animate_and_retire_frames(mut self) -> Self {
        self.animate = true;
        self.puff = true;
        self.direct_plane_scaling = true;
        self.retire_frames = true;
        self
    }

    /// Slightly enlarge and fade a direct plane while its producer retains the
    /// frame ring for a later presentation session.
    

    pub(crate) const fn transfers_frame_ownership(self) -> bool {
        self.retire_frames
    }
}

/// A second producer surface; it has no independent placement or input route.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct WindowBackground {
    pub(crate) frame: FrameHandle,
    pub(crate) buffering: FrameBuffering,
    pub(crate) publish_serial: u64,
    pub(crate) opacity: u8,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct WindowSnapshot {
    pub(crate) layer: u8,
    pub(crate) id: WindowId,
    pub(crate) owner: WindowOwner,
    pub(crate) producer_name: &'static str,
    pub(crate) session: WindowSessionId,
    pub(crate) frame: FrameHandle,
    /// Rounded outline of this frame, 0=rectangle and 1000=full arc.
    pub(crate) arc: u16,
    pub(crate) background: Option<WindowBackground>,
    pub(crate) buffering: FrameBuffering,
    pub(crate) output: OutputId,
    pub(crate) plane: WindowPlane,
    /// Producer/input authority. Extent changes here are delivered to the
    /// application exactly once and are never stepped by a UI4 animation.
    pub(crate) placement: WindowPlacement,
    /// Display-only geometry for the currently published surface. UI4 may
    /// advance this independently while `placement` already names the final
    /// logical target.
    pub(crate) presentation_placement: WindowPlacement,
    pub(crate) interaction: WindowInteraction,
    pub(crate) state: WindowState,
    pub(crate) revision: u64,
    pub(crate) publish_serial: u64,
    pub(crate) damage: Option<DamageRegion>,
    pub(crate) maximized: bool,
    pub(crate) dock_target: Option<WindowDockTarget>,
}

/// Small aggregate view accompanying a published broker snapshot.
///
/// `composable_windows` matches the broker-side conditions for a window to be
/// considered by a compositor: Ready/Closing, visible, and not yet closed.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct WindowBrokerSnapshotStats {
    pub(crate) registry_window_slots: usize,
    pub(crate) registry_session_slots: usize,
    pub(crate) active_sessions: usize,
    pub(crate) live_windows: usize,
    pub(crate) composable_windows: usize,
    pub(crate) pending_windows: usize,
    pub(crate) ready_windows: usize,
    pub(crate) closing_windows: usize,
    pub(crate) damaged_windows: usize,
    pub(crate) maximized_windows: usize,
    pub(crate) windows_per_output: [usize; super::OUTPUT_COUNT],
}

/// Low-frequency, informational copy of the complete live window registry.
///
/// This is deliberately separate from the compositor's live snapshots.
/// Reading it never locks or otherwise influences the broker, and stale data
/// is expected between periodic publications.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WindowBrokerSnapshot {
    pub(crate) update_count: u64,
    pub(crate) published_at_ms: u64,
    pub(crate) composition_revision: u64,
    pub(crate) stats: WindowBrokerSnapshotStats,
    pub(crate) windows: Vec<WindowSnapshot>,
}

impl WindowBrokerSnapshot {
    pub(crate) const fn empty() -> Self {
        Self {
            update_count: 0,
            published_at_ms: 0,
            composition_revision: 0,
            stats: WindowBrokerSnapshotStats {
                registry_window_slots: 0,
                registry_session_slots: 0,
                active_sessions: 0,
                live_windows: 0,
                composable_windows: 0,
                pending_windows: 0,
                ready_windows: 0,
                closing_windows: 0,
                damaged_windows: 0,
                maximized_windows: 0,
                windows_per_output: [0; super::OUTPUT_COUNT],
            },
            windows: Vec::new(),
        }
    }

    pub(crate) const fn has_data(&self) -> bool {
        self.update_count != 0
    }
}

pub(crate) type WindowBrokerSnapshotReceiver<'a> = WatchReceiver<
    'a,
    crate::wait::EmbassySpinRawMutex,
    WindowBrokerSnapshot,
    WINDOW_BROKER_SNAPSHOT_RECEIVERS,
>;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct WindowPlacementTransition {
    pub(crate) previous: WindowPlacement,
    pub(crate) placement: WindowPlacement,
    pub(crate) dock_target: Option<WindowDockTarget>,
}

/// Screen-owned placement selected by a secondary-button drag/drop gesture.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WindowDockTarget {
    Maximize,
    /// Bottom-right-of-center input latch; never committed as a dock placement.
    GenericResize,
    /// Bottom-center action equivalent to Escape's default close.
    Close,
    /// Bottom-left-of-center compact action; never a producer resize.
    Collapse,
    /// Spirit hardware-cursor circle permission action; never a dock placement.
    SpiritAccess,
    LeftHalf,
    RightHalf,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WindowBrokerError {
    InvalidHandle,
    OwnerMismatch,
    SessionClosed,
    EmptyExtent,
    EmptyDamage,
    InvalidPlane,
    InteractionDenied,
    StaleResize,
    Capacity,
    Closed,
    InvalidTitle,
}

#[derive(Copy, Clone)]
struct WindowRecord {
    collapse: Option<super::collapse::Collapse>,
    generation: u16,
    owner: WindowOwner,
    session: WindowSessionId,
    frame: FrameHandle,
    arc: u16,
    background: Option<WindowBackground>,
    buffering: FrameBuffering,
    output: OutputId,
    plane: WindowPlane,
    placement: WindowPlacement,
    interaction: WindowInteraction,
    escape_key_action: Ui4FrameEscapeKeyAction,
    state: WindowState,
    revision: u64,
    publish_serial: u64,
    /// Recent exact publish serials observed only after the compositor's
    /// batched SURFLIVE boundary. This stays separate from damage ACK because
    /// a producer may publish again while an older transaction is pending.
    presented_serials: [u64; 8],
    presented_serial_cursor: u8,
    first_presented_at: Option<Instant>,
    first_presentation_taken: bool,
    damage: Option<DamageRegion>,
    restore_placement: Option<WindowPlacement>,
    dock_target: Option<WindowDockTarget>,
    /// Final logical extent which the producer still needs to acknowledge
    /// with an atomically published replacement. This is deliberately
    /// independent from `replacement_presentation`: owner position/opacity
    /// updates may move that 1:1 hold without weakening stale-frame rejection.
    pending_resize_extent: Option<(u32, u32)>,
    /// Logical extent represented by the broker's currently attached frame.
    committed_resize_extent: (u32, u32),
    /// Changes whenever the logical extent target changes, allowing a late
    /// producer replacement to be rejected even after a rapid restore has
    /// returned to the already-committed extent and cleared the visual hold.
    resize_epoch: u64,
    replacement_presentation: Option<WindowPlacement>,
    open_transition: Option<WindowOpenTransition>,
    close_transition: Option<WindowCloseTransition>,
    title: [u8; MAX_WINDOW_TITLE_BYTES],
    title_len: u8,
}

#[derive(Copy, Clone)]
struct WindowOpenTransition {
    initial: WindowPlacement,
    current: WindowPlacement,
    started_ms: u64,
    duration_ms: u64,
    shrink_per_mille: u64,
}

#[derive(Copy, Clone)]
struct WindowCloseTransition {
    lease: super::FrameReadLease,
    initial: WindowPlacement,
    native: WindowPlacement,
    started_ms: u64,
    delay_ms: u64,
    duration_ms: u64,
    puff_per_mille: u64,
    retire_frame: bool,
}

impl WindowCloseTransition {
    fn placement(self, elapsed_ms: u64, output_extent: Option<(u32, u32)>) -> WindowPlacement {
        if self.duration_ms == 0 {
            return WindowPlacement { opacity: 0, ..self.native };
        }
        clamp_transition_to_output(
            close_transition_placement(
                self.initial,
                elapsed_ms,
                self.duration_ms,
                self.puff_per_mille,
            ),
            output_extent,
        )
    }
}

#[derive(Copy, Clone)]
struct WindowTransitionRetirement {
    lease: super::FrameReadLease,
    frame: FrameHandle,
    retire_frame: bool,
    elapsed_total_ms: u64,
}

struct WindowSessionFinish {
    closed: usize,
    animated: usize,
    animation_skipped: usize,
    animation_duration_ms: u64,
    final_scale_percent: u64,
    final_frames: Vec<WindowSnapshot>,
    immediate_retire_frames: Vec<FrameHandle>,
}

const CLOSE_TRANSITION_DURATION_MS: u64 = 300;
/// Five percent is visible without making the exit feel like a zoom.
const CLOSE_TRANSITION_PUFF_PER_MILLE: u64 = 50;
const OPEN_TRANSITION_SHRINK_PER_MILLE: u64 = 900;
const DIRECT_PLANE_CLOSE_WAVE_DURATION_MS: u64 = 200;
const DIRECT_PLANE_CLOSE_PUFF_PER_MILLE: u64 = 50;
// Opening retains the established 35%-to-100% reveal on direct planes.
const DIRECT_PLANE_OPEN_SHRINK_PER_MILLE: u64 = 650;

#[derive(Copy, Clone)]
struct SessionRecord {
    generation: u16,
    owner: WindowOwner,
    active: bool,
}

/// One hardware lease plane's current holder.
///
/// The lease is owned by a frame, not by a cursor: N cursors may be dragging
/// N frames, and each frame's claim is independent of which cursor moved it.
#[derive(Copy, Clone)]
struct PlaneLease {
    window: WindowId,
    last_hot_ms: u64,
}

struct WindowBroker {
    windows: Vec<WindowRecord>,
    sessions: Vec<SessionRecord>,
    /// One lease table per output, in the supported order [1, 2, 3, 5].
    leases: [[Option<PlaneLease>; MAX_LEASE_PLANE_COUNT]; super::OUTPUT_COUNT],
    /// Monotonic epoch for state which can change the compositor's plane plan.
    /// Damage acknowledgement deliberately does not advance this value.
    composition_revision: u64,
}

impl WindowBroker {
    const fn new() -> Self {
        Self {
            windows: Vec::new(),
            sessions: Vec::new(),
            leases: [[None; MAX_LEASE_PLANE_COUNT]; super::OUTPUT_COUNT],
            composition_revision: 0,
        }
    }

    fn apply_blueprint_window_state(
        &mut self,
        owner: WindowOwner,
        id: WindowId,
        visible: bool,
        hit_testable: bool,
        opacity: u8,
    ) -> Result<bool, WindowBrokerError> {
        let changed = {
            let window = self.checked_window_mut(owner, id)?;
            let changed = window.placement.visible != visible
                || window.interaction.hit_testable != hit_testable
                || window.placement.opacity != opacity;
            if changed {
                window.placement.visible = visible;
                window.interaction.hit_testable = hit_testable;
                window.placement.opacity = opacity;
                window.revision = next_serial(window.revision);
            }
            changed
        };
        if changed {
            self.mark_composition_changed();
        }
        Ok(changed)
    }

    fn set_blueprint_window_title(
        &mut self,
        owner: WindowOwner,
        id: WindowId,
        title: &str,
    ) -> Result<bool, WindowBrokerError> {
        if title.len() > MAX_WINDOW_TITLE_BYTES {
            return Err(WindowBrokerError::InvalidTitle);
        }
        let window = self.checked_window_mut(owner, id)?;
        if window.title[..window.title_len as usize] == title.as_bytes()[..] {
            return Ok(false);
        }
        window.title.fill(0);
        window.title[..title.len()].copy_from_slice(title.as_bytes());
        window.title_len = title.len() as u8;
        window.revision = next_serial(window.revision);
        Ok(true)
    }

    fn lease_index(slot: usize) -> Option<usize> {
        super::application_plane_slots(super::SUPPORTED_APPLICATION_PLANE_MASK)
            .filter(|&slot| slot != STACK_PLANE_SLOT)
            .position(|supported| supported == slot)
    }

    /// Drop this window's lease if it holds one, freeing the plane for the
    /// next claimant. Safe to call for a window which never held a lease.
    fn release_lease_of(&mut self, id: WindowId) {
        for lease in self.leases.iter_mut().flatten() {
            if lease.is_some_and(|held| held.window == id) {
                *lease = None;
            }
        }
    }

    fn demote_to_stack(&mut self, id: WindowId) {
        self.set_window_plane(id, WindowPlane::Primary);
    }

    fn set_window_plane(&mut self, id: WindowId, plane: WindowPlane) {
        let Ok((slot, generation)) = unpack_handle(id.0) else {
            return;
        };
        let Some(window) = self.windows.get_mut(slot) else {
            return;
        };
        if window.generation != generation
            || window.state == WindowState::Closed
            || window.plane == WindowPlane::Interaction
            || window.plane == plane
        {
            return;
        }
        window.plane = plane;
        window.skip_stack_transitions();
        window.damage = Some(DamageRegion::FULL);
        window.revision = next_serial(window.revision);
    }

    /// Give the visible application windows their deterministic base layout.
    /// Once the advertised lease capacity is exceeded, the bottom windows
    /// share Slot0 in broker-z order and the highest windows
    /// retain the hardware planes. Since hardware planes blend in ascending
    /// slot order, this keeps physical and broker z-order consistent.
    fn rebalance_application_planes(&mut self, output: OutputId, now_ms: u64) {
        self.rebalance_application_planes_with_mask(output, now_ms, super::application_plane_mask(output));
    }

    fn rebalance_application_planes_with_mask(&mut self, output: OutputId, now_ms: u64, mask: u8) {
        let lease_slots: Vec<_> = super::application_plane_slots(mask)
            .filter(|&slot| slot != STACK_PLANE_SLOT).collect();
        let mut ordered: Vec<(WindowId, i32, usize)> = self
            .windows
            .iter()
            .enumerate()
            .filter(|(_, window)| {
                window.state != WindowState::Closed
                    && window.output == output
                    && window.plane != WindowPlane::Interaction
            })
            .filter_map(|(slot, window)| {
                Some((
                    WindowId(pack_handle(slot, window.generation).ok()?),
                    window.placement.z,
                    slot,
                ))
            })
            .collect();
        ordered.sort_unstable_by_key(|(id, z, _)| (*z, *id));
        if ordered
            .iter()
            .any(|(_, _, slot)| self.windows[*slot].background.is_some())
        {
            // Only a complete top suffix can occupy hardware: skipping an
            // unfit pair would put a lower window above it in physical z.
            let mut top = Vec::new();
            let mut used = 0;
            for &(id, _, slot) in ordered.iter().rev() {
                let slots = if self.windows[slot].background.is_some() {
                    2
                } else {
                    1
                };
                if used + slots > lease_slots.len() {
                    break;
                }
                used += slots;
                top.push(super::layer_contract::LeaseGroup {
                    window: id.raw(),
                    slots: slots as u8,
                    last_hot_ms: now_ms,
                });
            }
            let mut plan = [None; MAX_LEASE_PLANE_COUNT];
            for (index, group) in top.into_iter().rev().enumerate() {
                plan[index] = Some(group);
            }
            self.apply_group_plan(output, plan, &lease_slots);
            return;
        }
        let stack_count = ordered.len().saturating_sub(lease_slots.len());
        self.leases[output.slot()] = [None; MAX_LEASE_PLANE_COUNT];
        for (rank, (id, _, slot)) in ordered.into_iter().enumerate() {
            let plane = if rank < stack_count {
                WindowPlane::Primary
            } else {
                WindowPlane::from_slot(lease_slots[rank - stack_count]).unwrap()
            };
            let window = &mut self.windows[slot];
            if window.plane != plane {
                window.plane = plane;
                window.skip_stack_transitions();
                window.damage = Some(DamageRegion::FULL);
                window.revision = next_serial(window.revision);
            }
            if let Some(index) = Self::lease_index(plane.slot()) {
                self.leases[output.slot()][index] = Some(PlaneLease {
                    window: id,
                    last_hot_ms: now_ms,
                });
            }
        }
    }

    #[cfg(test)]
    fn group_plan(&self, output: OutputId) -> super::layer_contract::GroupPlan {
        let mut plan = [None; MAX_LEASE_PLANE_COUNT];
        let mut next = 0;
        for lease in self.leases[output.slot()].iter().flatten() {
            if plan
                .iter()
                .flatten()
                .any(|group: &super::layer_contract::LeaseGroup| group.window == lease.window.raw())
            {
                continue;
            }
            let Ok((slot, generation)) = unpack_handle(lease.window.raw()) else {
                continue;
            };
            let Some(window) = self.windows.get(slot) else {
                continue;
            };
            if window.generation != generation
                || window.state == WindowState::Closed
                || window.output != output
            {
                continue;
            }
            plan[next] = Some(super::layer_contract::LeaseGroup {
                window: lease.window.raw(),
                slots: if window.background.is_some() { 2 } else { 1 },
                last_hot_ms: lease.last_hot_ms,
            });
            next += 1;
        }
        plan
    }

    fn apply_group_plan(&mut self, output: OutputId, plan: super::layer_contract::GroupPlan, lease_slots: &[usize]) {
        let demoted: Vec<_> = self
            .windows
            .iter()
            .enumerate()
            .filter(|(_, window)| {
                window.output == output
                    && window.state != WindowState::Closed
                    && window.plane.is_application()
            })
            .filter_map(|(slot, window)| {
                WindowId::from_raw(pack_handle(slot, window.generation).ok()?)
            })
            .filter(|id| !plan.iter().flatten().any(|group| group.window == id.raw()))
            .collect();
        for id in demoted {
            self.demote_to_stack(id);
        }
        self.leases[output.slot()] = [None; MAX_LEASE_PLANE_COUNT];
        let mut rank = lease_slots.len() - usize::from(super::layer_contract::used(plan));
        for group in plan.into_iter().flatten() {
            let id = WindowId::from_raw(group.window).unwrap();
            for &slot in &lease_slots[rank..rank + usize::from(group.slots)] {
                self.leases[output.slot()][Self::lease_index(slot).unwrap()] = Some(PlaneLease {
                    window: id,
                    last_hot_ms: group.last_hot_ms,
                });
            }
            rank += usize::from(group.slots);
            // Foreground occupies the higher member of a two-slot grant.
            self.set_window_plane(id, WindowPlane::from_slot(lease_slots[rank - 1]).unwrap());
            if group.slots == 2 {
                let (slot, _) = unpack_handle(id.raw()).unwrap();
                self.windows[slot].open_transition = None;
            }
        }
    }

    /// Move only the focused window to the top of the visible order. Plane
    /// reassignment must preserve every other pair's relative z order.
    fn focus_window(&mut self, id: WindowId, output: OutputId, now_ms: u64) {
        self.focus_window_with_mask(id, output, now_ms, super::application_plane_mask(output));
    }

    fn focus_window_with_mask(&mut self, id: WindowId, output: OutputId, now_ms: u64, mask: u8) {
        let mut ordered: Vec<_> = self.windows.iter().enumerate()
            .filter(|(_, window)| window.output == output
                && window.state != WindowState::Closed
                && window.plane != WindowPlane::Interaction)
            .map(|(slot, window)| (window.plane.slot(), window.placement.z, slot))
            .collect();
        ordered.sort_unstable_by_key(|(plane, z, slot)| {
            (*plane, *z, pack_handle(*slot, self.windows[*slot].generation).unwrap_or(0))
        });
        let Some(index) = ordered.iter().position(|(_, _, slot)| {
            pack_handle(*slot, self.windows[*slot].generation).ok() == Some(id.raw())
        }) else { return; };
        let focused = ordered.remove(index);
        ordered.push(focused);
        for (z, (_, _, slot)) in ordered.into_iter().enumerate() {
            let window = &mut self.windows[slot];
            if window.placement.z != z as i32 {
                window.set_stack_z(z as i32);
                window.damage = Some(DamageRegion::FULL);
                window.revision = next_serial(window.revision);
            }
        }
        self.rebalance_application_planes_with_mask(output, now_ms, mask);
    }

    fn mark_composition_changed(&mut self) {
        self.composition_revision = next_serial(self.composition_revision);
        WINDOW_COMPOSITION_CHANGED.signal(());
    }

    fn begin_session(
        &mut self,
        owner: WindowOwner,
    ) -> (Result<WindowSessionId, WindowBrokerError>, Vec<WindowTransitionRetirement>) {
        self.mark_composition_changed();
        let mut retirements = Vec::new();
        for session in &mut self.sessions {
            if session.active && session.owner == owner {
                session.active = false;
            }
        }
        for window in &mut self.windows {
            if window.state != WindowState::Closed && window.owner == owner {
                if let Some(transition) = window.close_transition.take() {
                    retirements.push(WindowTransitionRetirement {
                        lease: transition.lease,
                        frame: window.frame,
                        retire_frame: transition.retire_frame,
                        elapsed_total_ms: 0,
                    });
                }
                window.state = WindowState::Closed;
                window.damage = None;
                window.revision = next_serial(window.revision);
            }
        }

        if let Some((slot, session)) = self
            .sessions
            .iter_mut()
            .enumerate()
            .find(|(_, session)| !session.active)
        {
            session.generation = next_generation(session.generation);
            session.owner = owner;
            session.active = true;
            return (pack_handle(slot, session.generation).map(WindowSessionId), retirements);
        }
        if self.sessions.len() >= MAX_SESSIONS {
            return (Err(WindowBrokerError::Capacity), retirements);
        }
        let slot = self.sessions.len();
        self.sessions.push(SessionRecord {
            generation: 1,
            owner,
            active: true,
        });
        (pack_handle(slot, 1).map(WindowSessionId), retirements)
    }

    /// Add an independent session for an owner which already has live
    /// windows. This is reserved for multi-frame producers: closing one
    /// session affects only its own windows, while ordinary `begin_session`
    /// retains the replace-all behavior used by single-scene producers.
    fn begin_additional_session(
        &mut self,
        owner: WindowOwner,
    ) -> Result<WindowSessionId, WindowBrokerError> {
        self.mark_composition_changed();
        if let Some((slot, session)) = self
            .sessions
            .iter_mut()
            .enumerate()
            .find(|(_, session)| !session.active)
        {
            session.generation = next_generation(session.generation);
            session.owner = owner;
            session.active = true;
            return pack_handle(slot, session.generation).map(WindowSessionId);
        }
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(WindowBrokerError::Capacity);
        }
        let slot = self.sessions.len();
        self.sessions.push(SessionRecord {
            generation: 1,
            owner,
            active: true,
        });
        pack_handle(slot, 1).map(WindowSessionId)
    }

    fn checked_session(
        &self,
        owner: WindowOwner,
        id: WindowSessionId,
    ) -> Result<(), WindowBrokerError> {
        let (slot, generation) = unpack_handle(id.0)?;
        let session = self
            .sessions
            .get(slot)
            .ok_or(WindowBrokerError::InvalidHandle)?;
        if session.generation != generation {
            return Err(WindowBrokerError::InvalidHandle);
        }
        if session.owner != owner {
            return Err(WindowBrokerError::OwnerMismatch);
        }
        if !session.active {
            return Err(WindowBrokerError::SessionClosed);
        }
        Ok(())
    }

    /// Choose the presentation plane for one window.
    ///
    /// Slot 4 keeps its trusted-small-control contract. Only named kernel UI
    /// owners may enter it, and each may own one live interaction window. A
    /// Blueprint can therefore never promote a full application frame onto
    /// the software-cursor plane. Every other window joins the ordinary slot-0
    /// application stack. Content, cadence and buffering are deliberately not
    /// consulted for that stack.
    fn assign_plane(
        &mut self,
        requested: WindowPlane,
        id: WindowId,
        owner: WindowOwner,
        now_ms: u64,
    ) -> Result<WindowPlane, WindowBrokerError> {
        let (id_slot, _) = unpack_handle(id.0)?;
        if requested == WindowPlane::Interaction {
            if owner != WindowOwner::COLOR_PICKER_SERVICE {
                return Err(WindowBrokerError::InvalidPlane);
            }
            if self.windows.iter().enumerate().any(|(slot, window)| {
                slot != id_slot
                    && window.state != WindowState::Closed
                    && window.plane == WindowPlane::Interaction
                    && window.owner == owner
            }) {
                return Err(WindowBrokerError::Capacity);
            }
            return Ok(requested);
        }
        let _ = (id, now_ms);
        Ok(WindowPlane::Primary)
    }

    /// New application windows reserve the top of the current stack once.
    /// This changes presentation order only; cursor and keyboard selection stay
    /// with their existing input owner until an explicit selection gesture.
    fn create_on_top(
        &mut self,
        request: WindowCreate,
        buffering: FrameBuffering,
        now_ms: u64,
    ) -> Result<WindowId, WindowBrokerError> {
        let output = request.output;
        let id = self.create(request, buffering, now_ms)?;
        self.focus_window(id, output, now_ms);
        Ok(id)
    }

    fn create(
        &mut self,
        mut request: WindowCreate,
        buffering: FrameBuffering,
        now_ms: u64,
    ) -> Result<WindowId, WindowBrokerError> {
        self.checked_session(request.owner, request.session)?;
        if !request.placement.valid() {
            return Err(WindowBrokerError::EmptyExtent);
        }
        if !request.plane.valid() {
            return Err(WindowBrokerError::InvalidPlane);
        }
        let count = self
            .windows
            .iter()
            .filter(|window| {
                window.state != WindowState::Closed && window.session == request.session
            })
            .count();
        if count >= MAX_WINDOWS_PER_SESSION {
            return Err(WindowBrokerError::Capacity);
        }
        // Reserve the registry slot before deciding the plane: a lease is
        // keyed by window identity, which does not exist until the slot and
        // its generation are known.
        let (slot, generation) = match self
            .windows
            .iter()
            .position(|window| window.state == WindowState::Closed)
        {
            Some(slot) => (slot, next_generation(self.windows[slot].generation)),
            None => {
                if self.windows.len() >= MAX_WINDOWS {
                    return Err(WindowBrokerError::Capacity);
                }
                (self.windows.len(), 1)
            }
        };
        let id = WindowId(pack_handle(slot, generation)?);
        let requested_plane = request.plane;
        request.plane = self.assign_plane(requested_plane, id, request.owner, now_ms)?;
        let record = WindowRecord::new(generation, request, buffering);
        if slot < self.windows.len() {
            self.windows[slot] = record;
        } else {
            self.windows.push(record);
        }
        self.rebalance_application_planes(request.output, now_ms);
        let assigned_plane = self.windows[slot].plane;
        if assigned_plane != requested_plane {
            crate::log_info!(
                target: "ui4";
                "ui4 window plane assigned requested_slot={} assigned_slot={} presentation={} buffering={:?} owner={:?} session={} window={} phase=post-spawn-rebalance\n",
                requested_plane.slot(),
                assigned_plane.slot(),
                if assigned_plane.slot() == STACK_PLANE_SLOT { "stack" } else { "lease" },
                buffering,
                request.owner,
                request.session.raw(),
                id.raw(),
            );
        }
        self.mark_composition_changed();
        Ok(id)
    }

    fn replace_frame(
        &mut self,
        owner: WindowOwner,
        id: WindowId,
        frame: FrameHandle,
        buffering: FrameBuffering,
    ) -> Result<(), WindowBrokerError> {
        let (slot, generation) = unpack_handle(id.0)?;
        let current = self
            .windows
            .get(slot)
            .ok_or(WindowBrokerError::InvalidHandle)?;
        if current.generation != generation {
            return Err(WindowBrokerError::InvalidHandle);
        }
        if current.owner != owner {
            return Err(WindowBrokerError::OwnerMismatch);
        }
        match current.state {
            WindowState::Closing => return Err(WindowBrokerError::SessionClosed),
            WindowState::Closed => return Err(WindowBrokerError::Closed),
            WindowState::Pending | WindowState::Ready => {}
        }
        if current.pending_resize_extent.is_some() {
            // A legacy Pending->publish swap cannot prove that its allocation
            // represents the broker's final logical target and would also
            // drop the exact 1:1 presentation hold between transactions.
            return Err(WindowBrokerError::StaleResize);
        }
        // The plane follows this window's lease, not its frame plan, so a
        // replacement never migrates the window between planes.
        let window = &mut self.windows[slot];
        window.frame = frame;
        window.buffering = buffering;
        window.state = WindowState::Pending;
        window.publish_serial = 0;
        window.damage = None;
        window.open_transition = None;
        window.revision = next_serial(window.revision);
        self.mark_composition_changed();
        Ok(())
    }

    fn checked_window_mut(
        &mut self,
        owner: WindowOwner,
        id: WindowId,
    ) -> Result<&mut WindowRecord, WindowBrokerError> {
        let (slot, generation) = unpack_handle(id.0)?;
        let window = self
            .windows
            .get_mut(slot)
            .ok_or(WindowBrokerError::InvalidHandle)?;
        if window.generation != generation {
            return Err(WindowBrokerError::InvalidHandle);
        }
        if window.owner != owner {
            return Err(WindowBrokerError::OwnerMismatch);
        }
        match window.state {
            WindowState::Closing => return Err(WindowBrokerError::SessionClosed),
            WindowState::Closed => return Err(WindowBrokerError::Closed),
            WindowState::Pending | WindowState::Ready => {}
        }
        Ok(window)
    }

    fn finish_session(
        &mut self,
        owner: WindowOwner,
        id: WindowSessionId,
        capture_final_frames: bool,
        animate: bool,
        puff: bool,
        direct_plane_scaling: bool,
        retire_frames: bool,
        started_ms: u64,
    ) -> Result<WindowSessionFinish, WindowBrokerError> {
        self.checked_session(owner, id)?;
        let (slot, _) = unpack_handle(id.0)?;
        self.sessions[slot].active = false;
        let mut closed = 0;
        let mut animated = 0;
        let mut animation_skipped = 0;
        let mut animation_duration_ms = 0;
        let mut final_scale_percent = 100;
        let mut final_frames = Vec::new();
        let mut immediate_retire_frames = Vec::new();
        let direct_first_wave_present = direct_plane_scaling
            && self.windows.iter().any(|window| {
                window.state == WindowState::Ready
                    && window.session == id
                    && matches!(window.plane.slot(), 1 | 2)
                    && super::application_plane_scaling_enabled(window.output, window.plane.slot())
            });
        for (window_slot, window) in self.windows.iter_mut().enumerate() {
            if window.state != WindowState::Closed && window.session == id {
                if capture_final_frames
                    && window.state == WindowState::Ready
                    && let Some(snapshot) = (*window).snapshot(window_slot)
                {
                    final_frames.push(snapshot);
                }
                let (delay_ms, duration_ms, puff_per_mille) = close_transition_timing(
                    window.plane,
                    direct_plane_scaling,
                    puff,
                    super::application_plane_scaling_enabled(window.output, window.plane.slot()),
                    direct_first_wave_present,
                );
                let native = window.replacement_presentation.unwrap_or(window.placement);
                let presentation = if window.plane == WindowPlane::Primary {
                    WindowPlacement { opacity: 0, ..native }
                } else {
                    (*window).presentation_placement()
                };
                window.pending_resize_extent = None;
                window.replacement_presentation = None;
                window.open_transition = None;
                let transition =
                    if animate && window.background.is_none() && window.state == WindowState::Ready
                    {
                        super::acquire_published_frame(window.frame)
                            .ok()
                            .map(|lease| WindowCloseTransition {
                                lease,
                                initial: presentation,
                                native,
                                started_ms,
                                delay_ms,
                                duration_ms,
                                puff_per_mille,
                                retire_frame: retire_frames,
                            })
                    } else {
                        None
                    };
                if let Some(transition) = transition {
                    window.state = WindowState::Closing;
                    window.placement = presentation;
                    window.close_transition = Some(transition);
                    window.damage = Some(DamageRegion::FULL);
                    animation_duration_ms = animation_duration_ms
                        .max(transition.delay_ms.saturating_add(transition.duration_ms));
                    final_scale_percent = final_scale_percent
                        .max((1_000u64.saturating_add(transition.puff_per_mille)) / 10);
                    animated += 1;
                } else {
                    if animate {
                        animation_skipped += 1;
                    }
                    window.state = WindowState::Closed;
                    window.damage = None;
                    if retire_frames {
                        immediate_retire_frames.push(window.frame);
                        if let Some(background) = window.background {
                            immediate_retire_frames.push(background.frame);
                        }
                    }
                }
                window.revision = next_serial(window.revision);
                closed += 1;
            }
        }
        final_frames
            .sort_unstable_by_key(|window| (window.plane.stack_rank(), window.placement.z, window.id));
        if closed != 0 {
            self.mark_composition_changed();
        }
        Ok(WindowSessionFinish {
            closed,
            animated,
            animation_skipped,
            animation_duration_ms,
            final_scale_percent,
            final_frames,
            immediate_retire_frames,
        })
    }

    fn advance_close_transitions(
        &mut self,
        now_ms: u64,
        output_extent: Option<(u32, u32)>,
    ) -> Vec<WindowTransitionRetirement> {
        let mut retirements = Vec::new();
        let mut composition_changed = false;
        let mut interaction_changed = false;
        for window in &mut self.windows {
            let Some(transition) = window.close_transition else {
                continue;
            };
            let elapsed_ms = now_ms.saturating_sub(transition.started_ms);
            let completed_ms = transition.delay_ms.saturating_add(transition.duration_ms);
            if elapsed_ms >= completed_ms {
                // Do not remove a closing window until an explicit zero-alpha
                // sample has crossed the compositor's SURFLIVE boundary.
                // Otherwise a delayed close tick can jump directly from the
                // last non-zero direct-plane sample to the transparent parking
                // surface, leaving the old producer surface vulnerable to an
                // opacity re-arm during that final handoff.
                let terminal = transition.placement(transition.duration_ms, output_extent);
                if window.placement.opacity != 0 || window.damage.is_some() {
                    if window.placement != terminal {
                        window.placement = terminal;
                        window.damage = Some(DamageRegion::FULL);
                        window.revision = next_serial(window.revision);
                        composition_changed = true;
                        interaction_changed |= window.plane == WindowPlane::Interaction;
                    }
                    continue;
                }
                window.close_transition = None;
                window.state = WindowState::Closed;
                window.damage = None;
                window.revision = next_serial(window.revision);
                composition_changed = true;
                interaction_changed |= window.plane == WindowPlane::Interaction;
                retirements.push(WindowTransitionRetirement {
                    lease: transition.lease,
                    frame: window.frame,
                    retire_frame: transition.retire_frame,
                    elapsed_total_ms: elapsed_ms,
                });
                continue;
            }
            let active_elapsed_ms = elapsed_ms.saturating_sub(transition.delay_ms);
            let placement = transition.placement(active_elapsed_ms, output_extent);
            if placement != window.placement {
                window.placement = placement;
                window.damage = Some(DamageRegion::FULL);
                window.revision = next_serial(window.revision);
                composition_changed = true;
                interaction_changed |= window.plane == WindowPlane::Interaction;
            }
        }
        if composition_changed {
            self.mark_composition_changed();
            super::cursor_frame_inout::selection_strip_stack_changed();
        }
        if interaction_changed {
            super::input_broker::notify_slot4_visual_change();
        }
        retirements
    }

    fn advance_open_transitions(&mut self, now_ms: u64) -> usize {
        let mut advanced = 0usize;
        for window in &mut self.windows {
            let Some(mut transition) = window.open_transition else {
                continue;
            };
            let elapsed_ms = now_ms.saturating_sub(transition.started_ms);
            let placement = open_transition_placement(
                transition.initial,
                elapsed_ms,
                transition.duration_ms,
                transition.shrink_per_mille,
            );
            let complete = elapsed_ms >= transition.duration_ms;
            if placement != transition.current || complete {
                transition.current = placement;
                window.damage = Some(DamageRegion::FULL);
                window.revision = next_serial(window.revision);
                advanced = advanced.saturating_add(1);
            }
            window.open_transition = (!complete).then_some(transition);
        }
        if advanced != 0 {
            self.mark_composition_changed();
            super::cursor_frame_inout::selection_strip_stack_changed();
        }
        advanced
    }

    fn snapshots(&self, output: OutputId) -> Vec<WindowSnapshot> {
        let mut snapshots = self
            .windows
            .iter()
            .enumerate()
            .filter(|(_, window)| {
                matches!(window.state, WindowState::Ready | WindowState::Closing)
                    && window.placement.visible
                    && window
                        .background
                        .is_none_or(|background| background.publish_serial != 0)
                    && window.output == output
            })
            .filter_map(|(slot, window)| window.snapshot(slot))
            // Presentation effects can hide a logically visible producer,
            // including a compact Codex tile already folded into Lilly.
            .filter(|snapshot| snapshot.placement.visible)
            .collect::<Vec<_>>();
        snapshots.sort_unstable_by_key(|window| (window.placement.z, window.id));
        snapshots
    }

    fn live_resource_counts(&self) -> (usize, usize) {
        let active_sessions = self
            .sessions
            .iter()
            .filter(|session| session.active)
            .count();
        let live_windows = self
            .windows
            .iter()
            .filter(|window| window.state != WindowState::Closed)
            .count();
        (active_sessions, live_windows)
    }

    fn published_snapshot(&self, update_count: u64, published_at_ms: u64) -> WindowBrokerSnapshot {
        let mut stats = WindowBrokerSnapshotStats {
            registry_window_slots: self.windows.len(),
            registry_session_slots: self.sessions.len(),
            active_sessions: self
                .sessions
                .iter()
                .filter(|session| session.active)
                .count(),
            ..WindowBrokerSnapshotStats::default()
        };
        let mut windows = Vec::new();
        for (slot, window) in self.windows.iter().copied().enumerate() {
            if window.state == WindowState::Closed {
                continue;
            }
            let Some(snapshot) = window.snapshot(slot) else {
                continue;
            };
            stats.live_windows = stats.live_windows.saturating_add(1);
            stats.windows_per_output[snapshot.output.slot()] =
                stats.windows_per_output[snapshot.output.slot()].saturating_add(1);
            match snapshot.state {
                WindowState::Pending => {
                    stats.pending_windows = stats.pending_windows.saturating_add(1);
                }
                WindowState::Ready => {
                    stats.ready_windows = stats.ready_windows.saturating_add(1);
                }
                WindowState::Closing => {
                    stats.closing_windows = stats.closing_windows.saturating_add(1);
                }
                WindowState::Closed => {}
            }
            if matches!(snapshot.state, WindowState::Ready | WindowState::Closing)
                && snapshot.placement.visible
            {
                stats.composable_windows = stats.composable_windows.saturating_add(1);
            }
            stats.damaged_windows = stats
                .damaged_windows
                .saturating_add(usize::from(snapshot.damage.is_some()));
            stats.maximized_windows = stats
                .maximized_windows
                .saturating_add(usize::from(snapshot.maximized));
            windows.push(snapshot);
        }
        windows.sort_unstable_by_key(|window| (window.output, window.placement.z, window.id));
        WindowBrokerSnapshot {
            update_count,
            published_at_ms,
            composition_revision: self.composition_revision,
            stats,
            windows,
        }
    }

    fn acknowledge(&mut self, id: WindowId, publish_serial: u64) -> bool {
        let Ok((slot, generation)) = unpack_handle(id.0) else {
            return false;
        };
        let Some(window) = self.windows.get_mut(slot) else {
            return false;
        };
        if window.generation != generation
            || !matches!(window.state, WindowState::Ready | WindowState::Closing)
            || window.publish_serial != publish_serial
        {
            return false;
        }
        window.damage = None;
        true
    }

    fn acknowledge_revision(&mut self, id: WindowId, publish_serial: u64, revision: u64) -> bool {
        let Ok((slot, generation)) = unpack_handle(id.0) else {
            return false;
        };
        if !self
            .windows
            .get(slot)
            .is_some_and(|window| window.generation == generation && window.revision == revision)
        {
            return false;
        }
        self.acknowledge(id, publish_serial)
    }
}

impl WindowRecord {
    fn new(generation: u16, request: WindowCreate, buffering: FrameBuffering) -> Self {
        Self {
            collapse: None,
            generation,
            owner: request.owner,
            session: request.session,
            frame: request.frame,
            arc: 0,
            background: None,
            buffering,
            output: request.output,
            plane: request.plane,
            placement: request.placement,
            interaction: request.interaction,
            escape_key_action: Ui4FrameEscapeKeyAction::Close,
            state: WindowState::Pending,
            revision: 1,
            publish_serial: 0,
            presented_serials: [0; 8],
            presented_serial_cursor: 0,
            first_presented_at: None,
            first_presentation_taken: false,
            damage: None,
            restore_placement: None,
            dock_target: None,
            pending_resize_extent: None,
            committed_resize_extent: (request.placement.width, request.placement.height),
            resize_epoch: 1,
            replacement_presentation: None,
            open_transition: None,
            close_transition: None,
            title: [0; MAX_WINDOW_TITLE_BYTES],
            title_len: 0,
        }
    }

    fn snapshot(self, slot: usize) -> Option<WindowSnapshot> {
        let snapshot = WindowSnapshot {
            layer: 0,
            id: WindowId(pack_handle(slot, self.generation).ok()?),
            owner: self.owner,
            producer_name: self.owner.name(),
            session: self.session,
            frame: self.frame,
            arc: self.arc,
            background: self.background,
            buffering: self.buffering,
            output: self.output,
            plane: self.plane,
            placement: self.placement,
            presentation_placement: self.presentation_placement(),
            interaction: self.interaction,
            state: self.state,
            revision: self.revision,
            publish_serial: self.publish_serial,
            damage: self.damage,
            maximized: self.dock_target == Some(WindowDockTarget::Maximize),
            dock_target: self.dock_target,
        };
        Some(super::codex_handoff::project(super::collapse_animation::project(
            self.collapse
                .map_or(snapshot, |collapse| collapse.project(snapshot)),
        )))
    }

    /// Retained transition/resize placements must not restore an obsolete z.
    fn set_stack_z(&mut self, z: i32) {
        self.placement.z = z;
        for placement in [&mut self.restore_placement, &mut self.replacement_presentation] {
            if let Some(placement) = placement { placement.z = z; }
        }
        if let Some(transition) = &mut self.open_transition {
            transition.initial.z = z;
            transition.current.z = z;
        }
        if let Some(transition) = &mut self.close_transition {
            transition.initial.z = z;
            transition.native.z = z;
        }
        if let Some(tile) = self.collapse.as_mut().and_then(|collapse| collapse.tile.as_mut()) {
            tile.z = z;
        }
    }

    /// Slot0 uses BCS copies, so a lease demotion must also end any effects
    /// which rely on a scaler or whole-window alpha. A closing frame still
    /// presents a zero-alpha sample before its SURFLIVE retirement.
    fn skip_stack_transitions(&mut self) {
        if self.plane != WindowPlane::Primary {
            return;
        }
        self.open_transition = None;
        if let Some(transition) = &mut self.close_transition {
            transition.initial = transition.native;
            transition.delay_ms = 0;
            transition.duration_ms = 0;
            transition.puff_per_mille = 0;
            self.placement = WindowPlacement { opacity: 0, ..transition.native };
        }
    }

    fn presentation_placement(self) -> WindowPlacement {
        self.replacement_presentation.unwrap_or_else(|| {
            self.open_transition
                .map(|transition| transition.current)
                .unwrap_or(self.placement)
        })
    }
}

static WINDOW_BROKER: Mutex<WindowBroker> = Mutex::new(WindowBroker::new());
static TRANSITION_RETIRED_FRAMES: Mutex<Vec<FrameHandle>> = Mutex::new(Vec::new());
static WINDOW_COMPOSITION_CHANGED: Signal<crate::wait::EmbassySpinRawMutex, ()> = Signal::new();
static WINDOW_FIRST_PRESENTATIONS: Mutex<
    Deque<WindowSnapshot, WINDOW_FIRST_PRESENTATION_QUEUE_CAP>,
> = Mutex::new(Deque::new());
static WINDOW_FIRST_PRESENTATION_READY: Signal<crate::wait::EmbassySpinRawMutex, ()> =
    Signal::new();
static WINDOW_BROKER_SNAPSHOT: Watch<
    crate::wait::EmbassySpinRawMutex,
    WindowBrokerSnapshot,
    WINDOW_BROKER_SNAPSHOT_RECEIVERS,
> = Watch::new_with(WindowBrokerSnapshot::empty());

/// Return the last periodically published diagnostic copy. This operation
/// never takes the live broker lock.
pub(crate) fn latest_window_broker_snapshot() -> WindowBrokerSnapshot {
    WINDOW_BROKER_SNAPSHOT
        .try_get()
        .unwrap_or_else(WindowBrokerSnapshot::empty)
}

/// Return fresh broker ownership counts without waiting for the diagnostic
/// snapshot publisher. Pending and hidden windows remain live resources; only
/// generation-safe Closed registry slots are excluded.
pub(super) fn live_resource_counts() -> (usize, usize) {
    WINDOW_BROKER.lock().live_resource_counts()
}

/// Optionally subscribe to future diagnostic publications.
pub(crate) fn subscribe_window_broker_snapshots() -> Option<WindowBrokerSnapshotReceiver<'static>> {
    WINDOW_BROKER_SNAPSHOT.receiver()
}

fn publish_window_broker_snapshot_once() -> WindowBrokerSnapshot {
    let update_count = next_serial(latest_window_broker_snapshot().update_count);
    let published_at_ms = trueos_time::Instant::now().as_millis();
    let snapshot = WINDOW_BROKER
        .lock()
        .published_snapshot(update_count, published_at_ms);
    WINDOW_BROKER_SNAPSHOT.sender().send(snapshot.clone());
    snapshot
}

#[trueos_executor::task(pool_size = 1)]
pub(crate) async fn ui4_window_broker_snapshot_service_task() {
    crate::log_info!(
        target: "ui4";
        "ui4 window-broker snapshot publisher online period_ms={} scope=informational access=optional\n",
        WINDOW_BROKER_SNAPSHOT_PERIOD_MS,
    );
    loop {
        let _ = publish_window_broker_snapshot_once();
        Timer::after(Duration::from_millis(WINDOW_BROKER_SNAPSHOT_PERIOD_MS)).await;
    }
}

pub(crate) fn begin_window_session(
    owner: WindowOwner,
) -> Result<WindowSessionId, WindowBrokerError> {
    begin_window_session_admitted(owner)
}

fn begin_window_session_admitted(owner: WindowOwner) -> Result<WindowSessionId, WindowBrokerError> {
    release_collapse(owner, None);
    let (result, retirements) = WINDOW_BROKER.lock().begin_session(owner);
    complete_transition_retirements(retirements);
    super::cursor_frame_inout::owner_closed(owner);
    result
}

pub(crate) fn begin_additional_window_session(
    owner: WindowOwner,
) -> Result<WindowSessionId, WindowBrokerError> {
    WINDOW_BROKER.lock().begin_additional_session(owner)
}

pub(crate) fn finish_window_session(
    owner: WindowOwner,
    session: WindowSessionId,
) -> Result<usize, WindowBrokerError> {
    release_collapse(owner, Some(session));
    let closed = WINDOW_BROKER
        .lock()
        .finish_session(owner, session, false, false, false, false, false, 0)
        .map(|finish| finish.closed)?;
    super::cursor_frame_inout::session_closed(owner, session);
    Ok(closed)
}

pub(crate) fn finish_window_session_with_request(
    owner: WindowOwner,
    session: WindowSessionId,
    request: WindowSessionCloseRequest<'_>,
) -> Result<usize, WindowBrokerError> {
    release_collapse(owner, Some(session));
    let started_ms = trueos_time::Instant::now().as_millis();
    let finish = WINDOW_BROKER.lock().finish_session(
        owner,
        session,
        request.persist_final_frame,
        request.animate,
        request.puff,
        request.direct_plane_scaling,
        request.retire_frames,
        started_ms,
    )?;
    super::cursor_frame_inout::session_closed(owner, session);
    if request.persist_final_frame {
        super::screenshot::capture_final_session_frames(
            owner,
            session,
            finish.final_frames.as_slice(),
            request.final_frame_name,
        );
    }
    retire_transferred_frames(finish.immediate_retire_frames);
    if request.animate {
        crate::log_info!(
            target: "ui4";
            "ui4 close-transition started owner={:?} session={} windows={} animated={} skipped={} duration_ms={} mode={} final_scale_percent={} retire_frames={} persist_final_frame={}\n",
            owner,
            session.raw(),
            finish.closed,
            finish.animated,
            finish.animation_skipped,
            finish.animation_duration_ms,
            if request.direct_plane_scaling {
                "direct-plane-puff+fade"
            } else if request.puff {
                "puff+fade"
            } else {
                "fade"
            },
            finish.final_scale_percent,
            request.retire_frames as u8,
            request.persist_final_frame as u8,
        );
    }
    Ok(finish.closed)
}

/// Advance compositor-owned close visuals. This runs at the UI4 composition
/// cadence so transition geometry and presentation stay in one clock domain.
pub(crate) fn advance_window_close_transitions() {
    reap_transition_retired_frames();
    let now_ms = trueos_time::Instant::now().as_millis();
    let output_extent = crate::ui4::output_dimensions();
    let retirements = WINDOW_BROKER
        .lock()
        .advance_close_transitions(now_ms, output_extent);
    if retirements.is_empty() {
        return;
    }
    let completed = retirements.len();
    let elapsed_total_ms = retirements
        .iter()
        .map(|retirement| retirement.elapsed_total_ms)
        .max()
        .unwrap_or(0);
    complete_transition_retirements(retirements);
    crate::log_info!(
        target: "ui4";
        "ui4 close-transition completed windows={} duration_ms={}\n",
        completed,
        elapsed_total_ms,
    );
}

/// Advance first-presentation visuals. Replacement frames produced for a
/// resize do not enter this path.
pub(crate) fn advance_window_open_transitions() {
    let now_ms = trueos_time::Instant::now().as_millis();
    let _ = WINDOW_BROKER.lock().advance_open_transitions(now_ms);
}

fn complete_transition_retirements(retirements: Vec<WindowTransitionRetirement>) {
    let mut frames = Vec::new();
    for retirement in retirements {
        let _ = super::release_published_frame(retirement.lease);
        if retirement.retire_frame {
            frames.push(retirement.frame);
        }
    }
    retire_transferred_frames(frames);
}

fn retire_transferred_frames(frames: Vec<FrameHandle>) {
    for frame in frames {
        retire_frame_when_released(frame);
    }
}

/// Transfer a detached frame to UI4 for destruction after every compositor or
/// direct-scanout reader has released it. The caller must not use `frame` again.
/// An already-unreferenced frame is destroyed synchronously; a busy frame joins
/// the close-transition reaper and is retried on subsequent compositor ticks.
pub(crate) fn retire_frame_when_released(frame: FrameHandle) {
    match super::destroy_frame(frame) {
        Ok(()) | Err(super::FramePoolError::InvalidHandle) => {}
        Err(super::FramePoolError::Busy) => {
            if enqueue_busy_retirement(&mut TRANSITION_RETIRED_FRAMES.lock(), frame) {
                // A detached frame need not have an active close animation to
                // provide compositor timer ticks. Wake the compositor so the
                // reaper observes the display-reader handoff to completion.
                WINDOW_COMPOSITION_CHANGED.signal(());
            }
        }
        Err(error) => crate::log_warn!(
            target: "ui4";
            "ui4 deferred frame retire abandoned frame={} error={:?}\n",
            frame.raw(),
            error,
        ),
    }
}

fn enqueue_busy_retirement(frames: &mut Vec<FrameHandle>, frame: FrameHandle) -> bool {
    if !frames.contains(&frame) {
        frames.push(frame);
        true
    } else {
        false
    }
}

fn reap_transition_retired_frames() {
    TRANSITION_RETIRED_FRAMES
        .lock()
        .retain(|frame| matches!(super::destroy_frame(*frame), Err(super::FramePoolError::Busy)));
}

pub(crate) fn create_window(request: WindowCreate) -> Result<WindowId, WindowBrokerError> {
    create_window_with_order(request, false)
}

/// Blueprint windows open above their launching shell, independent of the
/// producer's legacy z value. Later publishes never change their stacking order.
pub(super) fn create_window_on_top(request: WindowCreate) -> Result<WindowId, WindowBrokerError> {
    create_window_with_order(request, true)
}

fn create_window_with_order(request: WindowCreate, on_top: bool) -> Result<WindowId, WindowBrokerError> {
    let plan = super::frame_snapshot(request.frame)
        .map_err(|_| WindowBrokerError::InvalidHandle)?
        .plan;
    let now_ms = trueos_time::Instant::now().as_millis();
    let id = {
        let mut broker = WINDOW_BROKER.lock();
        if on_top {
            broker.create_on_top(request, plan.buffering, now_ms)?
        } else {
            broker.create(request, plan.buffering, now_ms)?
        }
    };
    if super::cursor_frame_inout::frame_opened(request.owner, request.session, id).is_err() {
        let _ = close_window(request.owner, id);
        return Err(WindowBrokerError::Capacity);
    }
    Ok(id)
}

pub(super) fn attach_window_background_scaled(
    owner: WindowOwner,
    id: WindowId,
    frame: FrameHandle,
    scene_divisor: u32,
) -> Result<(), WindowBrokerError> {
    if !matches!(scene_divisor, 1 | 2 | 4) {
        return Err(WindowBrokerError::EmptyExtent);
    }
    let plan = super::frame_snapshot(frame)
        .map_err(|_| WindowBrokerError::InvalidHandle)?
        .plan;
    let capabilities =
        super::ui4_output_capabilities(plan.output).ok_or(WindowBrokerError::InvalidPlane)?;
    if !capabilities.supports_application_plane(STACK_PLANE_SLOT)
        || capabilities.application_plane_count() < 3
    {
        return Err(WindowBrokerError::InvalidPlane);
    }
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    if window.state != WindowState::Pending
        || window.background.is_some()
        || window.output != plan.output
        || window.frame == frame
        || (
            (window.placement.width / scene_divisor).max(1),
            (window.placement.height / scene_divisor).max(1),
        ) != (plan.width, plan.height)
        || plan.format != super::ScanoutFormat::Rgba8888Premultiplied
    {
        return Err(WindowBrokerError::InvalidPlane);
    }
    window.background = Some(WindowBackground {
        frame,
        buffering: plan.buffering,
        publish_serial: 0,
        opacity: u8::MAX,
    });
    let output = window.output;
    broker.rebalance_application_planes(output, trueos_time::Instant::now().as_millis());
    broker.mark_composition_changed();
    Ok(())
}

pub(super) fn publish_window_background(
    owner: WindowOwner,
    id: WindowId,
    damage: DamageRect,
) -> Result<u64, WindowBrokerError> {
    if !damage.valid() {
        return Err(WindowBrokerError::EmptyDamage);
    }
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    let background = window
        .background
        .as_mut()
        .ok_or(WindowBrokerError::InvalidHandle)?;
    background.publish_serial = next_serial(background.publish_serial);
    let serial = background.publish_serial;
    window.revision = next_serial(window.revision);
    window.damage = Some(DamageRegion::FULL);
    broker.mark_composition_changed();
    Ok(serial)
}

pub(crate) fn replace_window_frame(
    owner: WindowOwner,
    id: WindowId,
    frame: FrameHandle,
) -> Result<(), WindowBrokerError> {
    let plan = super::frame_snapshot(frame)
        .map_err(|_| WindowBrokerError::InvalidHandle)?
        .plan;
    WINDOW_BROKER
        .lock()
        .replace_frame(owner, id, frame, plan.buffering)?;
    super::cursor_frame_inout::frame_visual_changed(owner, id);
    Ok(())
}

/// Commit an already-published replacement frame, its logical geometry, and
/// its first damage as one broker transaction. The compositor therefore sees
/// either the old ready front or the complete replacement; it cannot observe
/// the replacement in `Pending` state between separate API calls.
pub(crate) fn commit_window_frame_replacement(
    owner: WindowOwner,
    id: WindowId,
    frame: FrameHandle,
    placement: WindowPlacement,
    resize_epoch: u64,
    damage: DamageRect,
) -> Result<u64, WindowBrokerError> {
    commit_window_replacement(owner, id, frame, None, placement, resize_epoch, damage)
}

pub(super) fn commit_window_layered_replacement_scaled(
    owner: WindowOwner,
    id: WindowId,
    foreground: FrameHandle,
    background: FrameHandle,
    placement: WindowPlacement,
    resize_epoch: u64,
    scene_divisor: u32,
) -> Result<u64, WindowBrokerError> {
    if !matches!(scene_divisor, 1 | 2 | 4) {
        return Err(WindowBrokerError::EmptyExtent);
    }
    let plan = super::frame_snapshot(background)
        .map_err(|_| WindowBrokerError::InvalidHandle)?
        .plan;
    if (plan.width, plan.height)
        != ((placement.width / scene_divisor).max(1), (placement.height / scene_divisor).max(1))
    {
        return Err(WindowBrokerError::EmptyExtent);
    }
    commit_window_replacement(
        owner,
        id,
        foreground,
        Some(background),
        placement,
        resize_epoch,
        DamageRect::FULL,
    )
}

fn commit_window_replacement(
    owner: WindowOwner,
    id: WindowId,
    frame: FrameHandle,
    background: Option<FrameHandle>,
    placement: WindowPlacement,
    resize_epoch: u64,
    damage: DamageRect,
) -> Result<u64, WindowBrokerError> {
    if !placement.valid() {
        return Err(WindowBrokerError::EmptyExtent);
    }
    if !damage.valid() {
        return Err(WindowBrokerError::EmptyDamage);
    }
    let plan = super::frame_snapshot(frame)
        .map_err(|_| WindowBrokerError::InvalidHandle)?
        .plan;
    let mut broker = WINDOW_BROKER.lock();
    let (slot, generation) = unpack_handle(id.0)?;
    let current = broker
        .windows
        .get(slot)
        .ok_or(WindowBrokerError::InvalidHandle)?;
    if current.generation != generation {
        return Err(WindowBrokerError::InvalidHandle);
    }
    if current.owner != owner {
        return Err(WindowBrokerError::OwnerMismatch);
    }
    match current.state {
        WindowState::Closing => return Err(WindowBrokerError::SessionClosed),
        WindowState::Closed => return Err(WindowBrokerError::Closed),
        WindowState::Pending | WindowState::Ready => {}
    }
    if current.background.is_some() != background.is_some() {
        return Err(WindowBrokerError::InvalidPlane);
    }
    let previous_placement = current.placement;
    let staged_extent = (placement.width, placement.height);
    let current_extent = (previous_placement.width, previous_placement.height);
    let current_resize_epoch = current.resize_epoch;
    // Epochs reject a replacement rendered for an obsolete extent. An ABA
    // dock sequence can legitimately return to the same pixel extent before
    // that replacement publishes; in that case the pixels are still an exact
    // fit and the broker's current position remains authoritative below.
    if current_resize_epoch != resize_epoch && staged_extent != current_extent {
        return Err(WindowBrokerError::StaleResize);
    }
    // A broker-requested dock/restore may have changed again while the producer
    // rendered this replacement. Never install a stale-sized frame into the
    // newer logical target: that would recreate the intermediate scaler path
    // this transaction is meant to avoid. Position-only movement is safe; the
    // current broker position remains authoritative for the matching extent.
    let broker_resize_pending = current.pending_resize_extent;
    if let Some(expected_extent) = broker_resize_pending
        && (expected_extent != staged_extent || expected_extent != current_extent)
    {
        return Err(WindowBrokerError::StaleResize);
    }
    // Position, stacking, visibility, and opacity may legitimately change
    // while the producer renders. Only its staged logical extent is applied.
    let placement = WindowPlacement {
        width: placement.width,
        height: placement.height,
        ..previous_placement
    };
    let stack_changed = current.state == WindowState::Pending || previous_placement != placement;
    // The plane follows this window's lease, not its frame plan.
    let window = &mut broker.windows[slot];
    if let Some(frame) = background {
        let serial = next_serial(window.background.unwrap().publish_serial);
        window.background = Some(WindowBackground {
            frame,
            publish_serial: serial,
            ..window.background.unwrap()
        });
    }
    window.frame = frame;
    window.buffering = plan.buffering;
    window.placement = placement;
    if broker_resize_pending.is_none() && staged_extent != current_extent {
        // A producer-initiated logical resize is itself a newer geometry
        // state, even though it does not need an echo notification.
        window.resize_epoch = next_serial(current_resize_epoch);
    }
    window.pending_resize_extent = None;
    window.committed_resize_extent = (placement.width, placement.height);
    window.replacement_presentation = None;
    window.open_transition = None;
    window.state = WindowState::Ready;
    window.publish_serial = next_serial(window.publish_serial);
    window.revision = next_serial(window.revision);
    let pending = window.damage.get_or_insert(DamageRegion::EMPTY);
    pending.add(damage);
    let publish_serial = window.publish_serial;
    broker.mark_composition_changed();
    drop(broker);
    if stack_changed {
        super::cursor_frame_inout::selection_strip_stack_changed();
    }
    super::cursor_frame_inout::frame_visual_changed(owner, id);
    Ok(publish_serial)
}

/// Atomically swap an already-published frame without acknowledging or
/// weakening a broker-requested resize. Immutable producers use this to keep
/// refreshing their old-sized 1:1 front while a dock target is deferred.
pub(crate) fn commit_window_frame_refresh(
    owner: WindowOwner,
    id: WindowId,
    frame: FrameHandle,
    damage: DamageRect,
) -> Result<u64, WindowBrokerError> {
    if !damage.valid() {
        return Err(WindowBrokerError::EmptyDamage);
    }
    let plan = super::frame_snapshot(frame)
        .map_err(|_| WindowBrokerError::InvalidHandle)?
        .plan;
    let started_ms = trueos_time::Instant::now().as_millis();
    let mut broker = WINDOW_BROKER.lock();
    let (slot, generation) = unpack_handle(id.0)?;
    let current = broker
        .windows
        .get(slot)
        .ok_or(WindowBrokerError::InvalidHandle)?;
    if current.generation != generation {
        return Err(WindowBrokerError::InvalidHandle);
    }
    if current.owner != owner {
        return Err(WindowBrokerError::OwnerMismatch);
    }
    match current.state {
        WindowState::Closing => return Err(WindowBrokerError::SessionClosed),
        WindowState::Closed => return Err(WindowBrokerError::Closed),
        WindowState::Pending | WindowState::Ready => {}
    }
    let became_ready = current.state == WindowState::Pending;
    let window = &mut broker.windows[slot];
    window.frame = frame;
    window.buffering = plan.buffering;
    if became_ready
        && window.pending_resize_extent.is_none()
        && window.first_presented_at.is_none()
        && window.replacement_presentation.is_none()
    {
        window.open_transition = open_transition(window.placement, window.plane, window.output, started_ms);
    }
    window.state = WindowState::Ready;
    window.publish_serial = next_serial(window.publish_serial);
    window.revision = next_serial(window.revision);
    let pending = window.damage.get_or_insert(DamageRegion::EMPTY);
    pending.add(damage);
    let publish_serial = window.publish_serial;
    broker.mark_composition_changed();
    drop(broker);
    if became_ready {
        super::cursor_frame_inout::selection_strip_stack_changed();
    }
    super::cursor_frame_inout::frame_visual_changed(owner, id);
    Ok(publish_serial)
}

/// Read the broker's live geometry for a producer which is about to replace
/// its backing frame. This preserves dock/restore position changes that
/// are newer than a producer's own cached scene placement.
pub(crate) fn window_placement(
    owner: WindowOwner,
    id: WindowId,
) -> Result<WindowPlacement, WindowBrokerError> {
    window_resize_state(owner, id).map(|(placement, _)| placement)
}

/// Atomically snapshot the current logical target and its resize generation
/// before a producer stages a replacement frame.
pub(crate) fn window_resize_state(
    owner: WindowOwner,
    id: WindowId,
) -> Result<(WindowPlacement, u64), WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    Ok((window.placement, window.resize_epoch))
}

pub(crate) fn set_window_placement(
    owner: WindowOwner,
    id: WindowId,
    placement: WindowPlacement,
) -> Result<(), WindowBrokerError> {
    if !placement.valid() {
        return Err(WindowBrokerError::EmptyExtent);
    }
    update_window_placement(owner, id, |_| placement).map(|_| ())
}

/// Update only application-owned position fields under the broker lock. This
/// cannot replay a stale extent across a concurrent dock/restore transaction.
pub(crate) fn set_window_position(
    owner: WindowOwner,
    id: WindowId,
    x: i32,
    y: i32,
) -> Result<WindowPlacement, WindowBrokerError> {
    update_window_placement(owner, id, |placement| WindowPlacement { x, y, ..placement })
}

/// Update only application-owned opacity under the broker lock, preserving a
/// concurrent dock target, resize epoch, and 1:1 replacement hold.
pub(crate) fn set_window_opacity(
    owner: WindowOwner,
    id: WindowId,
    opacity: u8,
) -> Result<WindowPlacement, WindowBrokerError> {
    update_window_placement(owner, id, |placement| WindowPlacement {
        opacity,
        ..placement
    })
}

/// Read the authoritative state exposed by the narrow Blueprint window API.
pub(crate) fn window_state(
    owner: WindowOwner,
    id: WindowId,
) -> Result<(WindowPlacement, WindowInteraction), WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    Ok((window.placement, window.interaction))
}

pub(crate) fn window_is_closed(owner: WindowOwner, id: WindowId) -> bool {
    let Ok((slot, generation)) = unpack_handle(id.0) else {
        return true;
    };
    WINDOW_BROKER.lock().windows.get(slot).is_none_or(|window| {
        window.generation != generation
            || window.owner != owner
            || window.state == WindowState::Closed
    })
}

/// Atomically apply the Blueprint-visible state fields. Hidden windows remain
/// non-composable and are excluded from input hit testing by the broker's
/// normal visible-window snapshot filter.
pub(crate) fn set_window_state(
    owner: WindowOwner,
    id: WindowId,
    visible: bool,
    hit_testable: bool,
    opacity: u8,
) -> Result<(), WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    let changed = broker.apply_blueprint_window_state(owner, id, visible, hit_testable, opacity)?;
    drop(broker);
    if changed {
        super::cursor_frame_inout::frame_visual_changed(owner, id);
        super::cursor_frame_inout::selection_strip_stack_changed();
    }
    Ok(())
}

/// Store a bounded UTF-8 title for UI consumers which inspect the broker.
/// UI4 does not yet render title bars, so this deliberately does not claim to
/// decorate the frame itself.
pub(crate) fn set_window_title(
    owner: WindowOwner,
    id: WindowId,
    title: &str,
) -> Result<(), WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    broker.set_blueprint_window_title(owner, id, title)?;
    Ok(())
}

pub(crate) fn window_title(
    owner: WindowOwner,
    id: WindowId,
    out: &mut [u8; MAX_WINDOW_TITLE_BYTES],
) -> Result<usize, WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    let len = window.title_len as usize;
    out[..len].copy_from_slice(&window.title[..len]);
    Ok(len)
}

/// A layer-local factor, multiplied by the owning window's opacity at snapshot
/// time. Geometry and foreground opacity remain owned by the parent window.
pub(super) fn set_window_background_opacity(
    owner: WindowOwner,
    id: WindowId,
    opacity: u8,
) -> Result<(), WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    let background = window
        .background
        .as_mut()
        .ok_or(WindowBrokerError::InvalidHandle)?;
    if background.opacity != opacity {
        background.opacity = opacity;
        window.revision = next_serial(window.revision);
        window.damage = Some(DamageRegion::FULL);
        broker.mark_composition_changed();
    }
    Ok(())
}

fn update_window_placement(
    owner: WindowOwner,
    id: WindowId,
    update: impl FnOnce(WindowPlacement) -> WindowPlacement,
) -> Result<WindowPlacement, WindowBrokerError> {
    let output_extent = crate::ui4::output_dimensions();
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    if let Some(collapse) = &mut window.collapse
        && let Some(tile) = &mut collapse.tile
    {
        let updated = update(*tile);
        // Compact extents stay at the registered tile size.
        tile.x = updated.x;
        tile.y = updated.y;
        window.placement.visible = updated.visible;
        window.placement.opacity = updated.opacity;
        let placement = *tile;
        window.revision = next_serial(window.revision);
        window.damage = Some(DamageRegion::FULL);
        broker.mark_composition_changed();
        drop(broker);
        super::cursor_frame_inout::selection_strip_stack_changed();
        return Ok(placement);
    }
    let previous = window.placement;
    let placement = update(previous);
    if !placement.valid() {
        return Err(WindowBrokerError::EmptyExtent);
    }
    let placement = if window.plane.is_application()
        && (previous.width, previous.height) != (placement.width, placement.height)
    {
        placement.with_minimum_resize_extent()
    } else {
        placement
    };
    // A dock request during the opening reveal must hold the real producer
    // geometry, not freeze the transient shrunken/faded projection.
    let previous_presentation = window.replacement_presentation.unwrap_or(previous);
    let notify_resize = producer_resize_required(window.interaction, previous, placement);
    let extent_changed = (previous.width, previous.height) != (placement.width, placement.height);
    let resize_pending = window.interaction.resize_on_maximize
        && window.committed_resize_extent != (placement.width, placement.height);
    let changed = window.placement != placement;
    if changed {
        if extent_changed {
            window.resize_epoch = next_serial(window.resize_epoch);
        }
        window.placement = placement;
        if previous.x != placement.x
            || previous.y != placement.y
            || previous.width != placement.width
            || previous.height != placement.height
        {
            window.dock_target = None;
            window.restore_placement = None;
        }
        if resize_pending {
            let mut presentation = previous_presentation;
            // Hold the old front in place until a new extent is committed.
            // Position-only updates during the hold still follow dragging.
            if !extent_changed {
                presentation = translated_resize_presentation(
                    presentation,
                    i64::from(placement.x) - i64::from(previous.x),
                    i64::from(placement.y) - i64::from(previous.y),
                    output_extent,
                );
            }
            presentation.z = placement.z;
            presentation.opacity = placement.opacity;
            presentation.visible = placement.visible;
            window.pending_resize_extent = Some((placement.width, placement.height));
            window.replacement_presentation = Some(presentation);
            window.open_transition = None;
        } else {
            window.pending_resize_extent = None;
            window.replacement_presentation = None;
            if !window.interaction.resize_on_maximize {
                window.committed_resize_extent = (placement.width, placement.height);
            }
        }
        window.revision = next_serial(window.revision);
    }
    let resize_epoch = window.resize_epoch;
    if changed {
        broker.mark_composition_changed();
    }
    drop(broker);
    if notify_resize {
        super::input_broker::enqueue_window_resize(
            owner,
            id,
            resize_epoch,
            previous.width,
            previous.height,
            placement.width,
            placement.height,
        );
    }
    if changed {
        super::cursor_frame_inout::selection_strip_stack_changed();
    }
    Ok(placement)
}

/// Include or exclude a window from cursor selection without changing its
/// placement, rendered frame, or producer-owned input policy.
pub(crate) fn set_window_hit_testable(
    owner: WindowOwner,
    id: WindowId,
    hit_testable: bool,
) -> Result<(), WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    if window.interaction.hit_testable == hit_testable {
        return Ok(());
    }
    window.interaction.hit_testable = hit_testable;
    window.revision = next_serial(window.revision);
    broker.mark_composition_changed();
    drop(broker);
    super::cursor_frame_inout::frame_visual_changed(owner, id);
    Ok(())
}

/// Set one frame's rounded outline. Its extent may later resize; the arc
/// fraction remains attached to this window and is resolved at presentation.
pub(crate) fn set_window_arc(
    owner: WindowOwner,
    id: WindowId,
    arc: u16,
) -> Result<(), WindowBrokerError> {
    if arc > super::window_arc::ARC_MAX {
        return Err(WindowBrokerError::InvalidHandle);
    }
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    if window.arc == arc {
        return Ok(());
    }
    window.arc = arc;
    window.revision = next_serial(window.revision);
    window.damage = Some(DamageRegion::FULL);
    broker.mark_composition_changed();
    drop(broker);
    super::cursor_frame_inout::frame_visual_changed(owner, id);
    Ok(())
}

pub(crate) fn set_window_primary_activation(
    owner: WindowOwner,
    id: WindowId,
    enabled: bool,
) -> Result<(), WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    broker
        .checked_window_mut(owner, id)?
        .interaction
        .primary_activation = enabled;
    Ok(())
}

/// Set the Escape behaviour for one frame.  This has no owner-wide effect.
pub(crate) fn set_window_escape_key_action(
    owner: WindowOwner,
    id: WindowId,
    action: Ui4FrameEscapeKeyAction,
) -> Result<(), WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    if window.escape_key_action == action {
        return Ok(());
    }
    window.escape_key_action = action;
    window.revision = next_serial(window.revision);
    Ok(())
}

/// Resolve the selected frame's Escape policy without exposing broker storage.
pub(crate) fn window_escape_key_action(
    owner: WindowOwner,
    id: WindowId,
) -> Result<Ui4FrameEscapeKeyAction, WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    Ok(broker.checked_window_mut(owner, id)?.escape_key_action)
}

/// Translate a window through UI4's frame interaction policy.
///
/// Unlike the owner-facing placement setter, this entry point cannot resize a
/// producer surface and rejects windows which did not opt into frame motion.
pub(crate) fn move_window(
    owner: WindowOwner,
    id: WindowId,
    placement: WindowPlacement,
) -> Result<(), WindowBrokerError> {
    if !placement.valid() {
        return Err(WindowBrokerError::EmptyExtent);
    }
    let output_extent = crate::ui4::output_dimensions();
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    // The tile owns its placement independently of the retained producer.
    if let Some(tile) = window
        .collapse
        .as_mut()
        .and_then(|collapse| collapse.tile.as_mut())
    {
        if !window.interaction.movable
            || placement.width != tile.width
            || placement.height != tile.height
        {
            return Err(WindowBrokerError::InteractionDenied);
        }
        if (tile.x, tile.y) != (placement.x, placement.y) {
            tile.x = placement.x;
            tile.y = placement.y;
            window.revision = next_serial(window.revision);
            window.damage = Some(DamageRegion::FULL);
            broker.mark_composition_changed();
            drop(broker);
            trace_geometry_permissions(id, "move-collapsed", &[MoveWindow]);
            super::cursor_frame_inout::selection_strip_stack_changed();
        }
        return Ok(());
    }
    if !window.interaction.movable
        || placement.width != window.placement.width
        || placement.height != window.placement.height
    {
        return Err(WindowBrokerError::InteractionDenied);
    }
    // A stale drag snapshot may predate focus, visibility or opacity changes.
    // Only update position from the snapshot under this lock.
    let placement = WindowPlacement { x: placement.x, y: placement.y, ..window.placement };
    let changed = window.placement != placement;
    if changed {
        let previous = window.placement;
        window.placement = placement;
        if let Some(mut presentation) = window.replacement_presentation {
            presentation = translated_resize_presentation(
                presentation,
                i64::from(placement.x) - i64::from(previous.x),
                i64::from(placement.y) - i64::from(previous.y),
                output_extent,
            );
            window.replacement_presentation = Some(presentation);
        }
        window.revision = next_serial(window.revision);
        broker.mark_composition_changed();
    }
    drop(broker);
    if changed {
        trace_geometry_permissions(id, "move", &[MoveWindow]);
        super::cursor_frame_inout::selection_strip_stack_changed();
    }
    Ok(())
}

fn trace_geometry_permissions(id: WindowId, effect: &str, permissions: &[VmxPermission]) {
    if crate::log_os::flags::UI4_DIAG_PROFILE_ENABLED {
        for permission in permissions {
            crate::log_trace!(target: "ui4/vmx";
                "ui4 geometry window={} effect={} permission={:?} risk={:?}\n",
                id.raw(), effect, permission, permission.risk_level(),
            );
        }
    }
}

/// Return the broker geometry represented by a dock preview or commit.
///
/// Fixed-size producers preserve their exact pixel extent and are centered in
/// the selected region. Resize-capable producers receive that region's exact
/// geometry and one final resize event.
pub(super) fn docked_window_placement(
    interaction: WindowInteraction,
    previous: WindowPlacement,
    target: WindowDockTarget,
    output_width: u32,
    output_height: u32,
) -> WindowPlacement {
    let split_x = output_width / 2;
    let split_y = output_height / 2;
    let (x, y, width, height) = match target {
        WindowDockTarget::GenericResize | WindowDockTarget::Collapse | WindowDockTarget::SpiritAccess | WindowDockTarget::Close => return previous,
        WindowDockTarget::Maximize => (0, 0, output_width, output_height),
        WindowDockTarget::LeftHalf => (0, 0, split_x, output_height),
        WindowDockTarget::RightHalf => {
            (split_x, 0, output_width.saturating_sub(split_x), output_height)
        }
        WindowDockTarget::TopLeft => (0, 0, split_x, split_y),
        WindowDockTarget::TopRight => (split_x, 0, output_width.saturating_sub(split_x), split_y),
        WindowDockTarget::BottomLeft => {
            (0, split_y, split_x, output_height.saturating_sub(split_y))
        }
        WindowDockTarget::BottomRight => (
            split_x,
            split_y,
            output_width.saturating_sub(split_x),
            output_height.saturating_sub(split_y),
        ),
    };
    if interaction.resize_on_maximize {
        WindowPlacement {
            x: x as i32,
            y: y as i32,
            width,
            height,
            ..previous
        }
        .with_minimum_resize_extent()
    } else {
        let center_x = i64::from(x).saturating_add(i64::from(width / 2));
        let center_y = i64::from(y).saturating_add(i64::from(height / 2));
        let max_x = i64::from(output_width.saturating_sub(previous.width));
        let max_y = i64::from(output_height.saturating_sub(previous.height));
        WindowPlacement {
            x: center_x
                .saturating_sub(i64::from(previous.width / 2))
                .clamp(0, max_x) as i32,
            y: center_y
                .saturating_sub(i64::from(previous.height / 2))
                .clamp(0, max_y) as i32,
            ..previous
        }
    }
}

const fn producer_resize_required(
    interaction: WindowInteraction,
    previous: WindowPlacement,
    placement: WindowPlacement,
) -> bool {
    interaction.receives_input
        && (previous.width != placement.width || previous.height != placement.height)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct WindowDockChange {
    transition: WindowPlacementTransition,
    changed: bool,
    notify_resize: bool,
    resize_epoch: u64,
}

fn change_window_dock_record(
    window: &mut WindowRecord,
    target: Option<WindowDockTarget>,
    output_width: u32,
    output_height: u32,
    restore_placement: Option<WindowPlacement>,
    restore_center: Option<(u32, u32)>,
) -> Result<WindowDockChange, WindowBrokerError> {
    change_window_dock_record_at(
        window,
        target,
        output_width,
        output_height,
        restore_placement,
        restore_center,
        None,
    )
}

/// Shared dock transaction, including a custom quadrant split.
fn change_window_dock_record_at(
    window: &mut WindowRecord,
    target: Option<WindowDockTarget>,
    output_width: u32,
    output_height: u32,
    restore_placement: Option<WindowPlacement>,
    restore_center: Option<(u32, u32)>,
    destination: Option<WindowPlacement>,
) -> Result<WindowDockChange, WindowBrokerError> {
    if !window.interaction.maximizable
        || matches!(target, Some(WindowDockTarget::GenericResize | WindowDockTarget::Collapse | WindowDockTarget::SpiritAccess | WindowDockTarget::Close))
    {
        return Err(WindowBrokerError::InteractionDenied);
    }
    let previous = window.placement;
    // Exclude the opening reveal from a resize hold. Maximizing during open
    // completes that reveal and keeps the actual producer-sized frame 1:1.
    let previous_presentation = window.replacement_presentation.unwrap_or(previous);
    let previous_target = window.dock_target;
    let placement = if let Some(target) = target {
        if window.restore_placement.is_none() {
            window.restore_placement = Some(restore_placement.unwrap_or(previous));
        }
        window.dock_target = Some(target);
        docked_window_placement(window.interaction, previous, target, output_width, output_height)
    } else {
        let restore = window
            .restore_placement
            .take()
            .ok_or(WindowBrokerError::InteractionDenied)?;
        window.dock_target = None;
        restore_center.map_or(restore, |(cursor_x, cursor_y)| {
            center_restored_window_on_cursor(
                restore,
                cursor_x,
                cursor_y,
                output_width,
                output_height,
            )
        })
    };
    let placement = destination.unwrap_or(placement);
    let placement = if window.plane.is_application()
        && (previous.width, previous.height) != (placement.width, placement.height)
    {
        placement.with_minimum_resize_extent()
    } else {
        placement
    };
    let notify_resize = window.interaction.resize_on_maximize
        && producer_resize_required(window.interaction, previous, placement);
    let extent_changed = (previous.width, previous.height) != (placement.width, placement.height);
    let resize_pending = window.interaction.resize_on_maximize
        && window.committed_resize_extent != (placement.width, placement.height);
    let changed = previous != placement || previous_target != window.dock_target;
    if changed {
        if extent_changed {
            window.resize_epoch = next_serial(window.resize_epoch);
        }
        window.placement = placement;
        // Keep the old producer-sized frame at 1:1 until the replacement is
        // published. UI4 never stretches an intermediate maximize/dock frame.
        window.pending_resize_extent =
            resize_pending.then_some((placement.width, placement.height));
        window.replacement_presentation = resize_pending.then(|| {
            restore_center.map_or(previous_presentation, |(cursor_x, cursor_y)| {
                center_restored_window_on_cursor(
                    previous_presentation,
                    cursor_x,
                    cursor_y,
                    output_width,
                    output_height,
                )
            })
        });
        window.open_transition = None;
        window.damage = Some(DamageRegion::FULL);
        window.revision = next_serial(window.revision);
    }
    Ok(WindowDockChange {
        transition: WindowPlacementTransition {
            previous,
            placement,
            dock_target: window.dock_target,
        },
        changed,
        notify_resize,
        resize_epoch: window.resize_epoch,
    })
}

fn change_window_dock(
    owner: WindowOwner,
    id: WindowId,
    target: Option<WindowDockTarget>,
    output_width: u32,
    output_height: u32,
    restore_placement: Option<WindowPlacement>,
    restore_center: Option<(u32, u32)>,
) -> Result<WindowPlacementTransition, WindowBrokerError> {
    if output_width == 0 || output_height == 0 {
        return Err(WindowBrokerError::EmptyExtent);
    }
    let mut broker = WINDOW_BROKER.lock();
    let change = {
        let window = broker.checked_window_mut(owner, id)?;
        change_window_dock_record(
            window,
            target,
            output_width,
            output_height,
            restore_placement,
            restore_center,
        )?
    };
    if change.changed {
        broker.mark_composition_changed();
    }
    drop(broker);
    if change.notify_resize {
        super::input_broker::enqueue_window_resize(
            owner,
            id,
            change.resize_epoch,
            change.transition.previous.width,
            change.transition.previous.height,
            change.transition.placement.width,
            change.transition.placement.height,
        );
    }
    if change.changed {
        trace_geometry_permissions(id, "dock-geometry", &[MoveWindow, ResizeWindow]);
        super::cursor_frame_inout::selection_strip_stack_changed();
    }
    Ok(change.transition)
}

/// Dock one window while retaining the pre-drag geometry for a later restore.
pub(crate) fn dock_window(
    owner: WindowOwner,
    id: WindowId,
    target: WindowDockTarget,
    output_width: u32,
    output_height: u32,
    restore_placement: Option<WindowPlacement>,
) -> Result<WindowPlacementTransition, WindowBrokerError> {
    change_window_dock(
        owner,
        id,
        Some(target),
        output_width,
        output_height,
        restore_placement,
        None,
    )
}

/// Return one resizable dock per quadrant only when their logical rectangles
/// form a complete partition. Individual movement clears docking and removes
/// the shared handle; producer publication/replacement does not.
pub(super) fn quad_dock_layout(
    windows: &[WindowSnapshot],
    width: u32,
    height: u32,
) -> Option<[WindowSnapshot; 4]> {
    use WindowDockTarget::{BottomLeft, BottomRight, TopLeft, TopRight};
    if width < 64 || height < 64 {
        return None;
    }
    let mut quadrants = [None; 4];
    for window in windows {
        let index = match window.dock_target {
            Some(TopLeft) => 0,
            Some(TopRight) => 1,
            Some(BottomLeft) => 2,
            Some(BottomRight) => 3,
            _ => continue,
        };
        if !window.plane.is_application() {
            continue;
        }
        if quadrants[index].is_some()
            || window.state != WindowState::Ready
            || !window.interaction.resize_on_maximize
            || !window.interaction.maximizable
        {
            return None;
        }
        quadrants[index] = Some(*window);
    }
    let windows = [quadrants[0]?, quadrants[1]?, quadrants[2]?, quadrants[3]?];
    let split = (windows[0].placement.width, windows[0].placement.height);
    if split.0 < 32
        || split.1 < 32
        || width.saturating_sub(split.0) < 32
        || height.saturating_sub(split.1) < 32
    {
        return None;
    }
    let rects = quad_dock_rects(width, height, split.0, split.1);
    for (window, rect) in windows.iter().zip(rects) {
        let p = window.placement;
        if (p.x, p.y, p.width, p.height) != rect {
            return None;
        }
    }
    Some(windows)
}

pub(super) fn quad_dock_rects(
    width: u32,
    height: u32,
    x: u32,
    y: u32,
) -> [(i32, i32, u32, u32); 4] {
    [
        (0, 0, x, y),
        (x as i32, 0, width - x, y),
        (0, y as i32, x, height - y),
        (x as i32, y as i32, width - x, height - y),
    ]
}

/// Validate and commit all four logical targets under one broker lock, then
/// deliver normal dock resize epochs to their producers after unlocking.
pub(super) fn resize_quad_dock(
    expected: [WindowSnapshot; 4],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
) -> Result<(), WindowBrokerError> {
    if width < 64 || height < 64 {
        return Err(WindowBrokerError::EmptyExtent);
    }
    let output = expected[0].output;
    let mut broker = WINDOW_BROKER.lock();
    let current = quad_dock_layout(&broker.snapshots(output), width, height)
        .ok_or(WindowBrokerError::InteractionDenied)?;
    for (a, b) in current.iter().zip(expected) {
        if a.id != b.id || a.owner != b.owner || a.placement != b.placement {
            return Err(WindowBrokerError::StaleResize);
        }
    }
    let rects = quad_dock_rects(
        width,
        height,
        x.clamp(32, width - 32),
        y.clamp(32, height - 32),
    );
    let mut changes = Vec::with_capacity(4);
    for (snapshot, (rect_x, rect_y, rect_width, rect_height)) in current.iter().zip(rects) {
        let window = broker.checked_window_mut(snapshot.owner, snapshot.id)?;
        let destination = WindowPlacement {
            x: rect_x,
            y: rect_y,
            width: rect_width,
            height: rect_height,
            ..window.placement
        };
        let change = change_window_dock_record_at(
            window,
            snapshot.dock_target,
            width,
            height,
            None,
            None,
            Some(destination),
        )?;
        changes.push(change);
    }
    if changes.iter().any(|change| change.changed) {
        broker.mark_composition_changed();
    }
    drop(broker);
    for (snapshot, change) in current.iter().zip(changes) {
        if change.changed {
            trace_geometry_permissions(snapshot.id, "dock-geometry", &[MoveWindow, ResizeWindow]);
        }
        if change.notify_resize {
            let previous = change.transition.previous;
            let placement = change.transition.placement;
            super::input_broker::enqueue_window_resize(
                snapshot.owner,
                snapshot.id,
                change.resize_epoch,
                previous.width,
                previous.height,
                placement.width,
                placement.height,
            );
        }
    }
    super::cursor_frame_inout::selection_strip_stack_changed();
    Ok(())
}

/// Application requests share the exact dock transaction used by pointer input.
pub(crate) fn set_window_maximized(
    owner: WindowOwner,
    id: WindowId,
    maximized: bool,
) -> Result<(), WindowBrokerError> {
    let snapshot = window_snapshot(owner, id).ok_or(WindowBrokerError::InteractionDenied)?;
    if snapshot.maximized == maximized && (maximized || snapshot.dock_target.is_none()) {
        return Ok(());
    }
    let (width, height) = super::output_dimensions().ok_or(WindowBrokerError::EmptyExtent)?;
    change_window_dock(
        owner,
        id,
        maximized.then_some(WindowDockTarget::Maximize),
        width,
        height,
        None,
        None,
    )
    .map(|_| ())
}

/// Restore one docked window under the cursor at the beginning of a drag.
pub(crate) fn restore_docked_window(
    owner: WindowOwner,
    id: WindowId,
    output_width: u32,
    output_height: u32,
    cursor: (u32, u32),
) -> Result<WindowPlacementTransition, WindowBrokerError> {
    change_window_dock(owner, id, None, output_width, output_height, None, Some(cursor))
}

/// The logical restored window may move before its smaller replacement is
/// published. Keep the old (possibly fullscreen) pair inside the output until
/// that commit, instead of translating fullscreen scanout beyond the pipe.
fn translated_resize_presentation(
    presentation: WindowPlacement,
    dx: i64,
    dy: i64,
    output: Option<(u32, u32)>,
) -> WindowPlacement {
    let Some((width, height)) = output else {
        return presentation;
    };
    WindowPlacement {
        x: (i64::from(presentation.x) + dx)
            .clamp(0, i64::from(width.saturating_sub(presentation.width))) as i32,
        y: (i64::from(presentation.y) + dy)
            .clamp(0, i64::from(height.saturating_sub(presentation.height))) as i32,
        ..presentation
    }
}

fn center_restored_window_on_cursor(
    restore: WindowPlacement,
    cursor_x: u32,
    cursor_y: u32,
    output_width: u32,
    output_height: u32,
) -> WindowPlacement {
    let max_x = i64::from(output_width.saturating_sub(restore.width));
    let max_y = i64::from(output_height.saturating_sub(restore.height));
    let x = (i64::from(cursor_x) - i64::from(restore.width / 2)).clamp(0, max_x) as i32;
    let y = (i64::from(cursor_y) - i64::from(restore.height / 2)).clamp(0, max_y) as i32;
    WindowPlacement { x, y, ..restore }
}

pub(crate) fn publish_window_frame(
    owner: WindowOwner,
    id: WindowId,
    damage: DamageRect,
) -> Result<u64, WindowBrokerError> {
    if !damage.valid() {
        return Err(WindowBrokerError::EmptyDamage);
    }
    let started_ms = trueos_time::Instant::now().as_millis();
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    let became_ready = window.state == WindowState::Pending;
    if became_ready {
        if window.pending_resize_extent.is_none() {
            if window.background.is_none()
                && window.first_presented_at.is_none()
                && window.replacement_presentation.is_none()
            {
                window.open_transition =
                    open_transition(window.placement, window.plane, window.output, started_ms);
            }
            window.replacement_presentation = None;
        }
    }
    window.state = WindowState::Ready;
    window.publish_serial = next_serial(window.publish_serial);
    window.revision = next_serial(window.revision);
    let pending = window.damage.get_or_insert(DamageRegion::EMPTY);
    pending.add(damage);
    let publish_serial = window.publish_serial;
    broker.mark_composition_changed();
    drop(broker);
    if became_ready {
        super::cursor_frame_inout::selection_strip_stack_changed();
    }
    super::cursor_frame_inout::frame_visual_changed(owner, id);
    Ok(publish_serial)
}

pub(crate) fn close_window(owner: WindowOwner, id: WindowId) -> Result<(), WindowBrokerError> {
    super::codex_handoff::cancel(owner, id);
    super::collapse_animation::cancel(owner, id);
    let icon = {
        let mut broker = WINDOW_BROKER.lock();
        broker.checked_window_mut(owner, id)?.collapse.take()
    };
    if let Some(icon) = icon {
        retire_frame_when_released(icon.frame);
    }
    let mut broker = WINDOW_BROKER.lock();
    let output = {
        let window = broker.checked_window_mut(owner, id)?;
        window.state = WindowState::Closed;
        window.damage = None;
        window.revision = next_serial(window.revision);
        window.output
    };
    broker.release_lease_of(id);
    broker.rebalance_application_planes(output, trueos_time::Instant::now().as_millis());
    broker.mark_composition_changed();
    drop(broker);
    super::video_frame::decoded_video_window_closed(owner, id);
    super::spirit_access::frame_closed(super::CursorFrameKey::new(owner, id));
    super::cursor_frame_inout::frame_closed(owner, id);
    super::context_menu::dismiss_window(owner, id);
    Ok(())
}

/// Report that a frame became the target of user interaction.
///
/// Refresh the window's existing leases without changing its z order.
/// Stacked windows remain movable through the BCS painter.
pub(crate) fn note_window_hot(
    owner: WindowOwner,
    id: WindowId,
) -> Result<WindowPlane, WindowBrokerError> {
    note_window_interaction(owner, id, false)
}

/// Report that a frame took focus.
///
/// Move this window to the top and preserve all other windows' relative order. Raising is bound to focus
/// rather than to motion on purpose: focus is a discrete user action, while a
/// drag delivers continuous events, and two cursors dragging two frames would
/// otherwise trade the top plane on every motion sample.
pub(crate) fn note_window_focused(
    owner: WindowOwner,
    id: WindowId,
) -> Result<WindowPlane, WindowBrokerError> {
    note_window_interaction(owner, id, true)
}

fn note_window_interaction(
    owner: WindowOwner,
    id: WindowId,
    raise: bool,
) -> Result<WindowPlane, WindowBrokerError> {
    let now_ms = trueos_time::Instant::now().as_millis();
    let mut broker = WINDOW_BROKER.lock();
    let (slot, _) = unpack_handle(id.0)?;
    let current = broker.checked_window_mut(owner, id)?.plane;
    if current == WindowPlane::Interaction {
        return Ok(current);
    }
    if !raise {
        // Motion maintains a window's leases; it never changes z order or
        // promotes a stacked window behind another cursor's selection.
        for lease in broker.leases.iter_mut().flatten().flatten() {
            if lease.window == id {
                lease.last_hot_ms = now_ms;
            }
        }
        return Ok(current);
    }
    let output = broker.windows[slot].output;
    broker.focus_window(id, output, now_ms);
    let plane = broker.windows[slot].plane;
    broker.mark_composition_changed();
    drop(broker);
    super::cursor_frame_inout::frame_visual_changed(owner, id);
    super::cursor_frame_inout::selection_strip_stack_changed();
    Ok(plane)
}

/// Cheap change detector for the compositor's idle path. The subsequent
/// snapshot API returns its epoch under the same broker lock, closing the race
/// between this optimistic check and a producer publication.
pub(crate) fn window_composition_revision() -> u64 {
    WINDOW_BROKER.lock().composition_revision
}

pub(crate) fn window_transitions_active() -> bool {
    if super::collapse_animation::active() || !TRANSITION_RETIRED_FRAMES.lock().is_empty() {
        return true;
    }
    WINDOW_BROKER
        .lock()
        .windows
        .iter()
        .any(|window| window.close_transition.is_some() || window.open_transition.is_some())
}

pub(crate) async fn wait_for_window_composition_change() {
    WINDOW_COMPOSITION_CHANGED.wait().await;
}

pub(crate) fn visible_windows_for_output_with_revision(
    output: OutputId,
) -> (u64, Vec<WindowSnapshot>) {
    let broker = WINDOW_BROKER.lock();
    (broker.composition_revision, broker.snapshots(output))
}

/// Snapshot only broker windows consumed by the slot 0-3 application
/// compositor. Slot-4 interaction windows retain the same broker lifecycle
/// and input routing but are presented exclusively by the slot-4 service.
pub(crate) fn application_windows_for_output_with_revision(
    output: OutputId,
) -> (u64, Vec<WindowSnapshot>) {
    let broker = WINDOW_BROKER.lock();
    let revision = broker.composition_revision;
    let mut windows = Vec::new();
    for window in broker
        .snapshots(output)
        .into_iter()
        .filter(|w| w.plane.is_application())
    {
        if let Some(background) = window.background {
            // A pair first becomes visible only once both sources have a
            // published front. Input/diagnostic snapshots remain one window.
            if background.publish_serial == 0 {
                continue;
            }
            windows.push(WindowSnapshot {
                layer: 1,
                placement: WindowPlacement {
                    opacity: super::layer_contract::layer_opacity(
                        window.placement.opacity,
                        background.opacity,
                    ),
                    ..window.placement
                },
                presentation_placement: WindowPlacement {
                    opacity: super::layer_contract::layer_opacity(
                        window.presentation_placement.opacity,
                        background.opacity,
                    ),
                    ..window.presentation_placement
                },
                frame: background.frame,
                buffering: background.buffering,
                background: None,
                publish_serial: background.publish_serial,
                plane: WindowPlane::from_slot(super::background_plane_slot(
                    super::application_plane_mask(window.output), window.plane.slot()
                ).expect("layered foreground has a lower application carrier")).unwrap(),
                damage: Some(DamageRegion::FULL),
                ..window
            });
        }
        windows.push(window);
    }
    (revision, windows)
}

pub(crate) fn visible_windows_for_output(output: OutputId) -> Vec<WindowSnapshot> {
    WINDOW_BROKER.lock().snapshots(output)
}

pub(super) fn interaction_windows_for_output(output: OutputId) -> Vec<WindowSnapshot> {
    WINDOW_BROKER
        .lock()
        .snapshots(output)
        .into_iter()
        .filter(|window| window.plane == WindowPlane::Interaction)
        .collect()
}

pub(super) fn window_snapshot(owner: WindowOwner, id: WindowId) -> Option<WindowSnapshot> {
    let (slot, generation) = unpack_handle(id.0).ok()?;
    let broker = WINDOW_BROKER.lock();
    let window = broker.windows.get(slot)?;
    if window.generation != generation || window.owner != owner {
        return None;
    }
    window.snapshot(slot)
}

/// Whether this exact publication crossed the real display SURFLIVE boundary.
/// Eight entries comfortably cover the live history of a double-buffered
/// producer while keeping the broker record fixed-size.
pub(crate) fn window_frame_was_presented(
    owner: WindowOwner,
    id: WindowId,
    publish_serial: u64,
) -> bool {
    let Ok((slot, generation)) = unpack_handle(id.0) else {
        return false;
    };
    let broker = WINDOW_BROKER.lock();
    broker.windows.get(slot).is_some_and(|window| {
        window.generation == generation
            && window.owner == owner
            && publish_serial != 0
            && window.presented_serials.contains(&publish_serial)
    })
}

/// Clear only the damage represented by a successfully composed snapshot.
/// If the producer published again meanwhile, the serial differs and its new
/// damage remains pending.
pub(super) fn acknowledge_window_surface(window: WindowSnapshot) -> bool {
    if window.layer == 1 {
        let broker = WINDOW_BROKER.lock();
        let Ok((slot, generation)) = unpack_handle(window.id.raw()) else {
            return false;
        };
        if let Some(record) = broker.windows.get(slot)
            && record.generation == generation
            && record.revision == window.revision
            && record
                .background
                .is_some_and(|background| background.frame == window.frame)
        {
            return record
                .background
                .is_some_and(|background| background.publish_serial == window.publish_serial);
        }
        return false;
    }
    acknowledge_window_frame_revision(window.id, window.publish_serial, window.revision)
}

/// Slot 4 advances independently from the application compositor. Require the
/// exact broker revision copied into its pending scene so an older SURFLIVE
/// completion cannot clear damage for a newer placement or opacity sample.
pub(super) fn acknowledge_window_frame_revision(
    id: WindowId,
    publish_serial: u64,
    revision: u64,
) -> bool {
    acknowledge_window_frame_inner(id, publish_serial, Some(revision))
}

fn acknowledge_window_frame_inner(
    id: WindowId,
    publish_serial: u64,
    required_revision: Option<u64>,
) -> bool {
    let (acknowledged, first_presentation) = {
        let mut broker = WINDOW_BROKER.lock();
        let first_presentation = {
            let Ok((slot, generation)) = unpack_handle(id.0) else {
                return false;
            };
            let Some(window) = broker.windows.get_mut(slot) else {
                return false;
            };
            if window.generation != generation
                || !matches!(window.state, WindowState::Ready | WindowState::Closing)
            {
                None
            } else {
                let index =
                    usize::from(window.presented_serial_cursor) % window.presented_serials.len();
                window.presented_serials[index] = publish_serial;
                window.presented_serial_cursor = window.presented_serial_cursor.wrapping_add(1);
                // This operation is called only after the compositor's plane
                // batch reports SURFLIVE. Mark the window even when a faster
                // producer has already advanced `publish_serial`: the older
                // frame was still physically presented and its newer damage
                // must simply remain pending.
                if window.first_presented_at.is_some() {
                    None
                } else {
                    window.first_presented_at = Some(Instant::now());
                    window.snapshot(slot)
                }
            }
        };
        let acknowledged = if let Some(revision) = required_revision {
            broker.acknowledge_revision(id, publish_serial, revision)
        } else {
            broker.acknowledge(id, publish_serial)
        };
        (acknowledged, first_presentation)
    };
    if let Some(window) = first_presentation {
        publish_window_first_presentation(window);
    }
    acknowledged
}

fn publish_window_first_presentation(window: WindowSnapshot) {
    let mut queue = WINDOW_FIRST_PRESENTATIONS.lock();
    if queue.is_full() {
        let dropped = queue.pop_front();
        crate::log_warn!(
            target: "ui4";
            "ui4/window: first-presentation queue full capacity={} dropped_window={:?} policy=retain-newest\n",
            WINDOW_FIRST_PRESENTATION_QUEUE_CAP,
            dropped.map(|window| window.id.raw()),
        );
    }
    let _ = queue.push_back(window);
    drop(queue);
    WINDOW_FIRST_PRESENTATION_READY.signal(());
}

/// Wait for the next window whose first composed frame has crossed the actual
/// display SURFLIVE boundary. The bounded queue preserves launch order while
/// a consumer performs asynchronous cursor choreography.
pub(crate) async fn wait_for_window_first_presentation() -> WindowSnapshot {
    loop {
        if let Some(window) = WINDOW_FIRST_PRESENTATIONS.lock().pop_front() {
            return window;
        }
        WINDOW_FIRST_PRESENTATION_READY.wait().await;
    }
}

/// Take this window's owner-visible first-presentation event.
///
/// The compositor latches the event only after the first composed frame has
/// crossed SURFLIVE. This per-window latch is independent of the global Spirit
/// notification queue, so an application observing its own event cannot steal
/// another kernel consumer's notification.
pub(crate) fn take_window_first_presentation(
    owner: WindowOwner,
    id: WindowId,
) -> Result<bool, WindowBrokerError> {
    take_window_first_presentation_time(owner, id).map(|time| time.is_some())
}

pub(super) fn take_window_first_presentation_time(
    owner: WindowOwner,
    id: WindowId,
) -> Result<Option<Instant>, WindowBrokerError> {
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    if window.first_presentation_taken {
        return Ok(None);
    }
    let time = window.first_presented_at;
    window.first_presentation_taken = time.is_some();
    Ok(time)
}

fn close_transition_placement(
    initial: WindowPlacement,
    elapsed_ms: u64,
    duration_ms: u64,
    puff_per_mille: u64,
) -> WindowPlacement {
    scaled_fade_transition_placement(
        initial,
        elapsed_ms,
        duration_ms,
        1_000u64.saturating_add(puff_per_mille),
    )
}

fn clamp_transition_to_output(
    mut placement: WindowPlacement,
    output_extent: Option<(u32, u32)>,
) -> WindowPlacement {
    let Some((output_width, output_height)) = output_extent else {
        return placement;
    };
    let center_x_twice = i64::from(placement.x)
        .saturating_mul(2)
        .saturating_add(i64::from(placement.width));
    let center_y_twice = i64::from(placement.y)
        .saturating_mul(2)
        .saturating_add(i64::from(placement.height));
    // If one puff dimension exceeds scanout, reduce both by the same ratio.
    // Independent caps turn a half-height/full-height dock into a visibly
    // anisotropic stretch, which is the opposite of a uniform puff.
    if placement.width > output_width {
        placement.height = (u64::from(placement.height).saturating_mul(u64::from(output_width))
            / u64::from(placement.width.max(1)))
        .max(1)
        .min(u64::from(u32::MAX)) as u32;
        placement.width = output_width.max(1);
    }
    if placement.height > output_height {
        placement.width = (u64::from(placement.width).saturating_mul(u64::from(output_height))
            / u64::from(placement.height.max(1)))
        .max(1)
        .min(u64::from(u32::MAX)) as u32;
        placement.height = output_height.max(1);
    }
    // The pre-fit puff is centered on the original window. Recenter after a
    // uniform fit before clipping to scanout, otherwise right/bottom docks
    // visibly slide toward the middle during their fade.
    placement.x = center_x_twice
        .saturating_sub(i64::from(placement.width))
        .checked_div(2)
        .unwrap_or(0)
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    placement.y = center_y_twice
        .saturating_sub(i64::from(placement.height))
        .checked_div(2)
        .unwrap_or(0)
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    placement.x = i64::from(placement.x)
        .clamp(0, i64::from(output_width.saturating_sub(placement.width))) as i32;
    placement.y = i64::from(placement.y)
        .clamp(0, i64::from(output_height.saturating_sub(placement.height)))
        as i32;
    placement
}

fn scaled_fade_transition_placement(
    initial: WindowPlacement,
    elapsed_ms: u64,
    duration_ms: u64,
    final_scale_per_mille: u64,
) -> WindowPlacement {
    let linear = elapsed_ms
        .saturating_mul(1_000)
        .checked_div(duration_ms.max(1))
        .unwrap_or(1_000)
        .min(1_000);
    // Fade across the full duration while a cubic ease-out gives the scale
    // change an immediate but soft response.
    let fade_eased = linear
        .saturating_mul(linear)
        .saturating_mul(3_000u64.saturating_sub(linear.saturating_mul(2)))
        / 1_000_000;
    let scale_remaining = 1_000u64.saturating_sub(linear);
    let scale_eased = 1_000u64.saturating_sub(
        scale_remaining
            .saturating_mul(scale_remaining)
            .saturating_mul(scale_remaining)
            / 1_000_000,
    );
    let scale = if final_scale_per_mille >= 1_000 {
        1_000u64.saturating_add(
            final_scale_per_mille
                .saturating_sub(1_000)
                .saturating_mul(scale_eased)
                / 1_000,
        )
    } else {
        1_000u64.saturating_sub(
            1_000u64
                .saturating_sub(final_scale_per_mille)
                .saturating_mul(scale_eased)
                / 1_000,
        )
    };
    let width = ((u64::from(initial.width).saturating_mul(scale) + 500) / 1_000)
        .max(1)
        .min(u64::from(u32::MAX)) as u32;
    let height = ((u64::from(initial.height).saturating_mul(scale) + 500) / 1_000)
        .max(1)
        .min(u64::from(u32::MAX)) as u32;
    let x = centered_scale_coordinate(initial.x, initial.width, width);
    let y = centered_scale_coordinate(initial.y, initial.height, height);
    let opacity = (u64::from(initial.opacity).saturating_mul(1_000u64.saturating_sub(fade_eased))
        / 1_000) as u8;
    WindowPlacement {
        x,
        y,
        width,
        height,
        opacity,
        ..initial
    }
}

fn close_transition_timing(
    plane: WindowPlane,
    direct_plane_scaling: bool,
    puff: bool,
    scaling_admitted: bool,
    direct_first_wave_present: bool,
) -> (u64, u64, u64) {
    if plane == WindowPlane::Primary {
        // Slot0 uses native-size BCS copies and cannot fade a whole window.
        (0, 0, 0)
    } else if !scaling_admitted {
        // Preserve native pixels while fading to the usual retirement boundary.
        (0, DIRECT_PLANE_CLOSE_WAVE_DURATION_MS, 0)
    } else if direct_plane_scaling {
        let delay_ms = if plane.slot() == 3 && direct_first_wave_present {
            DIRECT_PLANE_CLOSE_WAVE_DURATION_MS
        } else {
            0
        };
        (delay_ms, DIRECT_PLANE_CLOSE_WAVE_DURATION_MS, DIRECT_PLANE_CLOSE_PUFF_PER_MILLE)
    } else {
        (0, CLOSE_TRANSITION_DURATION_MS, if puff { CLOSE_TRANSITION_PUFF_PER_MILLE } else { 0 })
    }
}

fn open_transition(
    initial: WindowPlacement,
    plane: WindowPlane,
    output: OutputId,
    started_ms: u64,
) -> Option<WindowOpenTransition> {
    if plane == WindowPlane::Primary || plane.slot() == super::ADDITIONAL_APPLICATION_PLANE_SLOT {
        return None;
    }
    let (duration_ms, mut shrink_per_mille) = if matches!(plane.slot(), 1..=3) {
        (DIRECT_PLANE_CLOSE_WAVE_DURATION_MS, DIRECT_PLANE_OPEN_SHRINK_PER_MILLE)
    } else {
        (CLOSE_TRANSITION_DURATION_MS, OPEN_TRANSITION_SHRINK_PER_MILLE)
    };
    if !super::application_plane_scaling_enabled(output, plane.slot()) {
        shrink_per_mille = 0;
    }
    Some(WindowOpenTransition {
        initial,
        current: open_transition_placement(initial, 0, duration_ms, shrink_per_mille),
        started_ms,
        duration_ms,
        shrink_per_mille,
    })
}

fn open_transition_placement(
    initial: WindowPlacement,
    elapsed_ms: u64,
    duration_ms: u64,
    shrink_per_mille: u64,
) -> WindowPlacement {
    scaled_fade_transition_placement(
        initial,
        duration_ms.saturating_sub(elapsed_ms),
        duration_ms,
        1_000u64.saturating_sub(shrink_per_mille),
    )
}

fn centered_scale_coordinate(origin: i32, initial: u32, current: u32) -> i32 {
    let centered =
        i64::from(origin).saturating_add(i64::from(initial).saturating_sub(i64::from(current)) / 2);
    centered.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn next_generation(generation: u16) -> u16 {
    generation.wrapping_add(1).max(1)
}

fn next_serial(serial: u64) -> u64 {
    serial.wrapping_add(1).max(1)
}

fn pack_handle(slot: usize, generation: u16) -> Result<u32, WindowBrokerError> {
    let slot = u16::try_from(slot).map_err(|_| WindowBrokerError::Capacity)?;
    let low = slot.checked_add(1).ok_or(WindowBrokerError::Capacity)?;
    Ok((u32::from(generation) << 16) | u32::from(low))
}

fn unpack_handle(raw: u32) -> Result<(usize, u16), WindowBrokerError> {
    let low = raw as u16;
    let generation = (raw >> 16) as u16;
    if low == 0 || generation == 0 {
        return Err(WindowBrokerError::InvalidHandle);
    }
    Ok((usize::from(low - 1), generation))
}

pub(super) fn install_collapse(
    owner: WindowOwner,
    id: WindowId,
    mut icon: super::collapse::Collapse,
) -> Result<(), WindowBrokerError> {
    super::codex_handoff::cancel(owner, id);
    super::collapse_animation::cancel(owner, id);
    let old = {
        let mut broker = WINDOW_BROKER.lock();
        let window = broker.checked_window_mut(owner, id)?;
        if let Some(old) = window.collapse {
            icon.tile = old.tile.map(|tile| WindowPlacement {
                width: icon.width,
                height: icon.height,
                ..tile
            });
        }
        let old = window.collapse.replace(icon);
        window.revision = next_serial(window.revision);
        window.damage = Some(DamageRegion::FULL);
        broker.mark_composition_changed();
        old
    };
    if let Some(old) = old {
        retire_frame_when_released(old.frame);
    }
    super::cursor_frame_inout::selection_strip_stack_changed();
    Ok(())
}

pub(super) fn clear_collapse(owner: WindowOwner, id: WindowId) {
    super::codex_handoff::cancel(owner, id);
    super::collapse_animation::cancel(owner, id);
    let icon = {
        let mut broker = WINDOW_BROKER.lock();
        let Ok(window) = broker.checked_window_mut(owner, id) else { return; };
        let icon = window.collapse.take();
        if icon.is_none() { return; }
        window.revision = next_serial(window.revision);
        window.damage = Some(DamageRegion::FULL);
        broker.mark_composition_changed();
        icon
    };
    if let Some(icon) = icon { retire_frame_when_released(icon.frame); }
    super::cursor_frame_inout::selection_strip_stack_changed();
}

pub(super) fn collapse_state(owner: WindowOwner, id: WindowId) -> Option<bool> {
    let mut broker = WINDOW_BROKER.lock();
    broker
        .checked_window_mut(owner, id)
        .ok()?
        .collapse
        .map(|icon| icon.tile.is_some())
}

pub(super) fn toggle_collapse(owner: WindowOwner, id: WindowId) -> Result<(), WindowBrokerError> {
    change_collapse(owner, id, None, true)
}

/// The dock action uses the same compact presentation as the menu and ABI.
/// Only its destination and cursor attachment differ; producer geometry stays intact.
pub(super) fn collapse_at_cursor(
    owner: WindowOwner,
    id: WindowId,
    x: u32,
    y: u32,
) -> Result<(), WindowBrokerError> {
    if collapse_state(owner, id) == Some(true) {
        return follow_collapsed_cursor(owner, id, x, y);
    }
    let window = window_snapshot(owner, id).ok_or(WindowBrokerError::InvalidHandle)?;
    if !window.interaction.movable || !window.interaction.maximizable {
        return Err(WindowBrokerError::InteractionDenied);
    }
    super::collapse::ensure_window_collapse(owner, id).map_err(|error| match error {
        super::CollapseError::NotFound => WindowBrokerError::InvalidHandle,
        super::CollapseError::Busy => WindowBrokerError::Capacity,
        _ => WindowBrokerError::InteractionDenied,
    })?;
    change_collapse(owner, id, Some((x, y)), false)
}

fn change_collapse(
    owner: WindowOwner,
    id: WindowId,
    cursor: Option<(u32, u32)>,
    toggle: bool,
) -> Result<(), WindowBrokerError> {
    if !toggle && collapse_state(owner, id) == Some(true) {
        return Ok(());
    }
    super::codex_handoff::cancel(owner, id);
    super::collapse_animation::cancel(owner, id);
    let output_extent = super::output_dimensions();
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    let (slot, _) = unpack_handle(id.raw())?;
    let source = window.snapshot(slot).ok_or(WindowBrokerError::InvalidHandle)?;
    let icon = window
        .collapse
        .as_mut()
        .ok_or(WindowBrokerError::InteractionDenied)?;
    if !toggle && icon.tile.is_some() {
        return Ok(());
    }
    icon.toggle(window.placement);
    if let Some(tile) = &mut icon.tile
        && let Some((x, y)) = cursor
    {
        *tile = collapsed_cursor_placement(*tile, x, y, output_extent);
    }
    let collapsing = icon.tile.is_some();
    window.open_transition = None;
    window.revision = next_serial(window.revision);
    window.damage = Some(DamageRegion::FULL);
    let compact = window.snapshot(slot).ok_or(WindowBrokerError::InvalidHandle)?;
    if collapsing {
        // Install the snapshot effect before making the compact revision
        // visible. This avoids an icon-only flash while capture is pending.
        let _ = super::collapse_animation::begin(source, compact);
    }
    broker.mark_composition_changed();
    drop(broker);
    trace_geometry_permissions(id, "collapse-geometry", &[ResizeWindow]);
    if collapsing {
        super::codex_handoff::queue(owner, id, compact.frame,
            crate::spirit::codex_handoff::geometry::Point { x: compact.placement.x, y: compact.placement.y },
            compact.placement.opacity);
    }
    super::cursor_frame_inout::selection_strip_stack_changed();
    Ok(())
}

fn collapsed_cursor_placement(
    tile: WindowPlacement,
    x: u32,
    y: u32,
    output_extent: Option<(u32, u32)>,
) -> WindowPlacement {
    let (width, height) = output_extent.unwrap_or((u32::MAX, u32::MAX));
    center_restored_window_on_cursor(tile, x, y, width, height)
}

/// Move only the compact tile; never ask the application to resize or move.
pub(super) fn follow_collapsed_cursor(
    owner: WindowOwner,
    id: WindowId,
    x: u32,
    y: u32,
) -> Result<(), WindowBrokerError> {
    if super::codex_handoff::parked(owner, id) {
        return Err(WindowBrokerError::InteractionDenied);
    }
    let output_extent = super::output_dimensions();
    let mut broker = WINDOW_BROKER.lock();
    let window = broker.checked_window_mut(owner, id)?;
    let tile = window.collapse.as_mut().and_then(|icon| icon.tile.as_mut())
        .ok_or(WindowBrokerError::InteractionDenied)?;
    let placement = collapsed_cursor_placement(*tile, x, y, output_extent);
    if placement == *tile { return Ok(()); }
    *tile = placement;
    window.revision = next_serial(window.revision);
    window.damage = Some(DamageRegion::FULL);
    broker.mark_composition_changed();
    drop(broker);
    trace_geometry_permissions(id, "move-collapsed", &[MoveWindow]);
    super::cursor_frame_inout::selection_strip_stack_changed();
    Ok(())
}

pub(super) fn collapse_animation_changed(owner: WindowOwner, id: WindowId) {
    let mut broker = WINDOW_BROKER.lock();
    let Ok(window) = broker.checked_window_mut(owner, id) else { return; };
    window.revision = next_serial(window.revision);
    window.damage = Some(DamageRegion::FULL);
    broker.mark_composition_changed();
    drop(broker);
    super::cursor_frame_inout::selection_strip_stack_changed();
}

fn release_collapse(owner: WindowOwner, session: Option<WindowSessionId>) {
    // Per-window cancellation follows the retained icon list below.
    let icons = {
        let mut broker = WINDOW_BROKER.lock();
        let mut icons = Vec::new();
        for (slot, window) in broker.windows.iter_mut().enumerate() {
            if window.owner == owner && session.is_none_or(|session| window.session == session) {
                if let Some(icon) = window.collapse.take() {
                    if let Ok(id) = pack_handle(slot, window.generation) {
                        icons.push((WindowId(id), icon.frame));
                    }
                }
            }
        }
        if !icons.is_empty() {
            broker.mark_composition_changed();
        }
        icons
    };
    for (id, frame) in icons {
        super::codex_handoff::cancel(owner, id);
        super::collapse_animation::cancel(owner, id);
        retire_frame_when_released(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::FrameReadLease;

    fn test_window(
        owner: WindowOwner,
        session: WindowSessionId,
        frame: u64,
        output: usize,
        z: i32,
        visible: bool,
    ) -> WindowCreate {
        WindowCreate {
            owner,
            session,
            frame: FrameHandle::from_raw(frame).unwrap(),
            output: OutputId::from_slot(output).unwrap(),
            plane: WindowPlane::Primary,
            placement: WindowPlacement {
                x: 10 + z,
                y: 20 + z,
                width: 320,
                height: 200,
                z,
                opacity: u8::MAX,
                visible,
            },
            interaction: WindowInteraction::MOVABLE_FRAME,
        }
    }

    #[test]
    fn blueprint_window_state_and_title_are_broker_owned() {
        let owner = WindowOwner::GPGPU_PREVIEW;
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let id = broker
            .create(test_window(owner, session, 1, 0, 0, true), FrameBuffering::Single, 0)
            .unwrap();
        let (slot, _) = unpack_handle(id.raw()).unwrap();
        let initial_revision = broker.windows[slot].revision;
        let initial_composition_revision = broker.composition_revision;

        assert!(
            broker
                .apply_blueprint_window_state(owner, id, false, false, 127)
                .unwrap()
        );
        let window = &broker.windows[slot];
        assert!(!window.placement.visible);
        assert!(!window.interaction.hit_testable);
        assert_eq!(window.placement.opacity, 127);
        assert_eq!(window.revision, next_serial(initial_revision));
        assert_eq!(broker.composition_revision, next_serial(initial_composition_revision));
        assert!(
            !broker
                .apply_blueprint_window_state(owner, id, false, false, 127)
                .unwrap()
        );

        assert!(
            broker
                .set_blueprint_window_title(owner, id, "Winit UI4")
                .unwrap()
        );
        let window = &broker.windows[slot];
        assert_eq!(&window.title[..window.title_len as usize], b"Winit UI4");
        assert!(
            !broker
                .set_blueprint_window_title(owner, id, "Winit UI4")
                .unwrap()
        );
        assert_eq!(
            broker.set_blueprint_window_title(
                owner,
                id,
                core::str::from_utf8(&[b'x'; MAX_WINDOW_TITLE_BYTES + 1]).unwrap(),
            ),
            Err(WindowBrokerError::InvalidTitle)
        );
    }

    #[test]
    fn published_snapshot_reports_all_live_windows_without_closed_slots() {
        let owner = WindowOwner::GPGPU_PREVIEW;
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let ready = broker
            .create(test_window(owner, session, 1, 0, 4, true), FrameBuffering::Single, 0)
            .unwrap();
        let closing = broker
            .create(test_window(owner, session, 2, 1, 2, false), FrameBuffering::Single, 0)
            .unwrap();
        let closed = broker
            .create(test_window(owner, session, 3, 0, 1, true), FrameBuffering::Single, 0)
            .unwrap();

        let (ready_slot, _) = unpack_handle(ready.raw()).unwrap();
        broker.windows[ready_slot].state = WindowState::Ready;
        broker.windows[ready_slot].damage = Some(DamageRegion::FULL);
        broker.windows[ready_slot].restore_placement = Some(broker.windows[ready_slot].placement);
        broker.windows[ready_slot].dock_target = Some(WindowDockTarget::Maximize);
        let (closing_slot, _) = unpack_handle(closing.raw()).unwrap();
        broker.windows[closing_slot].state = WindowState::Closing;
        let (closed_slot, _) = unpack_handle(closed.raw()).unwrap();
        broker.windows[closed_slot].state = WindowState::Closed;

        let snapshot = broker.published_snapshot(7, 12_000);
        assert_eq!(snapshot.update_count, 7);
        assert_eq!(snapshot.published_at_ms, 12_000);
        assert_eq!(snapshot.windows.len(), 2);
        assert_eq!(snapshot.windows[0].id, ready);
        assert_eq!(snapshot.windows[0].producer_name, "gpgpu-preview");
        assert_eq!(snapshot.windows[1].id, closing);
        assert_eq!(snapshot.stats.registry_window_slots, 3);
        assert_eq!(snapshot.stats.active_sessions, 1);
        assert_eq!(snapshot.stats.live_windows, 2);
        assert_eq!(snapshot.stats.composable_windows, 1);
        assert_eq!(snapshot.stats.ready_windows, 1);
        assert_eq!(snapshot.stats.closing_windows, 1);
        assert_eq!(snapshot.stats.damaged_windows, 1);
        assert_eq!(snapshot.stats.maximized_windows, 1);
        assert_eq!(snapshot.stats.windows_per_output, [1, 1, 0, 0]);
    }

    #[test]
    fn owner_names_keep_instance_identity_in_the_enum() {
        assert_eq!(WindowOwner::VIDEO_PLAYER.name(), "video-player");
        assert_eq!(WindowOwner::KernelApp(42).name(), "kernel-app");
        assert_eq!(WindowOwner::Vm(9).name(), "blueprint-vm");
        assert_ne!(WindowOwner::KernelApp(42), WindowOwner::KernelApp(43));
        assert_ne!(WindowOwner::Vm(9), WindowOwner::Vm(10));
    }

    #[test]
    fn drag_restore_centers_saved_extent_on_cursor_and_clamps_to_output() {
        let restore = WindowPlacement {
            x: 80,
            y: 60,
            width: 640,
            height: 360,
            z: 40,
            opacity: u8::MAX,
            visible: true,
        };
        let centered = center_restored_window_on_cursor(restore, 1_200, 700, 2_560, 1_440);
        assert_eq!((centered.x, centered.y), (880, 520));
        assert_eq!((centered.width, centered.height), (640, 360));

        let top_left = center_restored_window_on_cursor(restore, 10, 8, 2_560, 1_440);
        assert_eq!((top_left.x, top_left.y), (0, 0));

        let bottom_right = center_restored_window_on_cursor(restore, 2_550, 1_430, 2_560, 1_440);
        assert_eq!((bottom_right.x, bottom_right.y), (1_920, 1_080));
    }

    #[test]
    fn dock_geometry_partitions_odd_outputs_and_preserves_fixed_frame_size() {
        let previous = WindowPlacement {
            x: 100,
            y: 80,
            width: 320,
            height: 200,
            z: 2,
            opacity: u8::MAX,
            visible: true,
        };
        let bottom_right = docked_window_placement(
            WindowInteraction::APPLICATION,
            previous,
            WindowDockTarget::BottomRight,
            1_921,
            1_081,
        );
        assert_eq!(
            (bottom_right.x, bottom_right.y, bottom_right.width, bottom_right.height,),
            (960, 540, 961, 541)
        );

        let fixed = docked_window_placement(
            WindowInteraction::APPLICATION_FIXED_FRAME,
            previous,
            WindowDockTarget::BottomRight,
            1_920,
            1_080,
        );
        assert_eq!((fixed.x, fixed.y, fixed.width, fixed.height), (1_280, 710, 320, 200));
    }

    #[test]
    fn dock_resize_holds_the_old_frame_at_one_to_one_without_a_tween() {
        let owner = WindowOwner::GPGPU_PREVIEW;
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let id = broker
            .create(test_window(owner, session, 1, 0, 0, true), FrameBuffering::Double, 0)
            .unwrap();
        let (slot, _) = unpack_handle(id.raw()).unwrap();
        let initial = broker.windows[slot].placement;
        broker.windows[slot].interaction = WindowInteraction::APPLICATION;
        let change = change_window_dock_record(
            &mut broker.windows[slot],
            Some(WindowDockTarget::Maximize),
            2_560,
            1_440,
            None,
            None,
        )
        .unwrap();
        let snapshot = broker.windows[slot].snapshot(slot).unwrap();
        assert!(change.notify_resize);
        assert_eq!((snapshot.placement.width, snapshot.placement.height), (2_560, 1_440));
        assert_eq!(snapshot.presentation_placement, initial);
        assert_eq!(snapshot.dock_target, Some(WindowDockTarget::Maximize));
    }

    #[test]
    fn maximize_resize_is_requested_once_before_replacement_commit() {
        let previous = WindowPlacement {
            x: 40,
            y: 30,
            width: 960,
            height: 720,
            z: 0,
            opacity: u8::MAX,
            visible: true,
        };
        let target = WindowPlacement {
            x: 0,
            y: 0,
            width: 2_560,
            height: 1_440,
            ..previous
        };
        assert!(producer_resize_required(WindowInteraction::APPLICATION, previous, target,));
        // The replacement commit observes that logical placement already is
        // the target, so it cannot emit a second resize for the same action.
        assert!(!producer_resize_required(WindowInteraction::APPLICATION, target, target,));
        assert!(!producer_resize_required(WindowInteraction::MOVABLE_FRAME, previous, target,));
    }

    #[test]
    fn rapid_dock_restore_keeps_the_actual_old_frame_at_one_to_one() {
        let owner = WindowOwner::GPGPU_PREVIEW;
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let id = broker
            .create(test_window(owner, session, 1, 0, 0, true), FrameBuffering::Double, 0)
            .unwrap();
        let (slot, _) = unpack_handle(id.raw()).unwrap();
        let saved = broker.windows[slot].placement;
        broker.windows[slot].interaction = WindowInteraction::APPLICATION;
        broker.windows[slot].open_transition = Some(WindowOpenTransition {
            initial: saved,
            current: open_transition_placement(saved, 75, 300, 900),
            started_ms: 0,
            duration_ms: 300,
            shrink_per_mille: 900,
        });

        let maximized = change_window_dock_record(
            &mut broker.windows[slot],
            Some(WindowDockTarget::Maximize),
            2_560,
            1_440,
            None,
            None,
        )
        .unwrap();
        assert_eq!(maximized.transition.dock_target, Some(WindowDockTarget::Maximize));
        assert_eq!(broker.windows[slot].placement.width, 2_560);
        assert_eq!(broker.windows[slot].replacement_presentation, Some(saved));
        assert!(broker.windows[slot].open_transition.is_none());
        let restored =
            change_window_dock_record(&mut broker.windows[slot], None, 2_560, 1_440, None, None)
                .unwrap();
        assert_eq!(restored.transition.dock_target, None);
        assert!(restored.notify_resize);
        assert_eq!(broker.windows[slot].placement, saved);
        assert_eq!(
            broker.windows[slot].pending_resize_extent, None,
            "returning to the committed extent reuses the correct old frame immediately"
        );
        assert_eq!(
            broker.windows[slot]
                .snapshot(slot)
                .unwrap()
                .presentation_placement,
            saved
        );
    }

    #[test]
    fn live_resource_counts_include_pending_windows_and_active_empty_sessions() {
        let owner = WindowOwner::GPGPU_PREVIEW;
        let mut broker = WindowBroker::new();
        assert_eq!(broker.live_resource_counts(), (0, 0));

        let session = broker.begin_additional_session(owner).unwrap();
        assert_eq!(broker.live_resource_counts(), (1, 0));

        let window = broker
            .create(test_window(owner, session, 1, 0, 0, false), FrameBuffering::Single, 0)
            .unwrap();
        assert_eq!(broker.live_resource_counts(), (1, 1));

        let (slot, _) = unpack_handle(window.raw()).unwrap();
        broker.windows[slot].state = WindowState::Closed;
        assert_eq!(broker.live_resource_counts(), (1, 0));

        broker
            .finish_session(owner, session, false, false, false, false, false, 0)
            .unwrap();
        assert_eq!(broker.live_resource_counts(), (0, 0));
    }

    #[test]
    fn busy_frame_retirement_queue_deduplicates_handles() {
        let first = FrameHandle::from_raw(11).unwrap();
        let second = FrameHandle::from_raw(12).unwrap();
        let mut frames = Vec::new();

        assert!(enqueue_busy_retirement(&mut frames, first));
        assert!(!enqueue_busy_retirement(&mut frames, first));
        assert!(enqueue_busy_retirement(&mut frames, second));

        assert_eq!(frames, Vec::from([first, second]));
    }

    #[test]
    fn close_puffs_from_the_center_while_opening_keeps_its_shrink_reveal() {
        let initial = WindowPlacement {
            x: 100,
            y: 80,
            width: 800,
            height: 600,
            z: 2,
            opacity: u8::MAX,
            visible: true,
        };
        let closed = close_transition_placement(initial, 300, 300, 50);
        assert_eq!((closed.x, closed.y, closed.width, closed.height), (80, 65, 840, 630));
        assert_eq!(closed.opacity, 0);

        let full_screen = WindowPlacement {
            x: 0,
            y: 0,
            width: 1_920,
            height: 1_080,
            ..initial
        };
        let clamped = clamp_transition_to_output(
            close_transition_placement(full_screen, 300, 300, 50),
            Some((1_920, 1_080)),
        );
        assert_eq!((clamped.x, clamped.y, clamped.width, clamped.height), (0, 0, 1_920, 1_080));
        assert_eq!(clamped.opacity, 0);

        let left_half = WindowPlacement {
            x: 0,
            y: 0,
            width: 960,
            height: 1_080,
            ..initial
        };
        let clamped_half = clamp_transition_to_output(
            close_transition_placement(left_half, 300, 300, 50),
            Some((1_920, 1_080)),
        );
        assert_eq!(
            (clamped_half.x, clamped_half.y, clamped_half.width, clamped_half.height,),
            (0, 0, 960, 1_080),
            "output fitting preserves aspect ratio instead of stretching one axis"
        );

        let right_half = WindowPlacement {
            x: 960,
            ..left_half
        };
        let clamped_right = clamp_transition_to_output(
            close_transition_placement(right_half, 300, 300, 50),
            Some((1_920, 1_080)),
        );
        assert_eq!(
            (clamped_right.x, clamped_right.y, clamped_right.width, clamped_right.height,),
            (960, 0, 960, 1_080),
            "uniform fitting keeps a right dock centered instead of sliding it inward"
        );

        let bottom_half = WindowPlacement {
            x: 0,
            y: 540,
            width: 1_920,
            height: 540,
            ..initial
        };
        let clamped_bottom = clamp_transition_to_output(
            close_transition_placement(bottom_half, 300, 300, 50),
            Some((1_920, 1_080)),
        );
        assert_eq!(
            (clamped_bottom.x, clamped_bottom.y, clamped_bottom.width, clamped_bottom.height,),
            (0, 540, 1_920, 540),
            "uniform fitting keeps a bottom dock centered instead of sliding it upward"
        );

        let opening = open_transition_placement(initial, 0, 300, 900);
        assert_eq!((opening.x, opening.y, opening.width, opening.height), (460, 350, 80, 60));
        assert_eq!(opening.opacity, 0);
        assert_eq!(open_transition_placement(initial, 300, 300, 900), initial);
    }

    #[test]
    fn close_waits_for_an_acknowledged_zero_alpha_sample() {
        let owner = WindowOwner::GPGPU_PREVIEW;
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let window = broker
            .create(test_window(owner, session, 7, 0, 0, true), FrameBuffering::Triple, 0)
            .unwrap();
        let (slot, _) = unpack_handle(window.raw()).unwrap();
        let frame = broker.windows[slot].frame;
        broker.windows[slot].state = WindowState::Closing;
        broker.windows[slot].damage = None;
        broker.windows[slot].close_transition = Some(WindowCloseTransition {
            lease: FrameReadLease {
                frame,
                buffer_index: 0,
            },
            initial: broker.windows[slot].placement,
            native: broker.windows[slot].placement,
            started_ms: 1_000,
            delay_ms: 0,
            duration_ms: 200,
            puff_per_mille: DIRECT_PLANE_CLOSE_PUFF_PER_MILLE,
            retire_frame: true,
        });

        let retirements = broker.advance_close_transitions(1_200, None);
        assert!(retirements.is_empty());
        assert_eq!(broker.windows[slot].state, WindowState::Closing);
        assert_eq!(broker.windows[slot].placement.opacity, 0);
        assert_eq!(broker.windows[slot].damage, Some(DamageRegion::FULL));

        assert!(broker.acknowledge(window, 0));
        let retirements = broker.advance_close_transitions(1_216, None);
        assert_eq!(retirements.len(), 1);
        assert_eq!(broker.windows[slot].state, WindowState::Closed);
        assert!(broker.windows[slot].close_transition.is_none());
    }

    #[test]
    fn stack_demotion_ends_open_effects_at_native_geometry() {
        let owner = WindowOwner::GPGPU_PREVIEW;
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let window = broker
            .create(test_window(owner, session, 1, 0, 0, true), FrameBuffering::Single, 0)
            .unwrap();
        let (slot, _) = unpack_handle(window.raw()).unwrap();
        let native = broker.windows[slot].placement;
        broker.windows[slot].open_transition = open_transition(native, WindowPlane::Universal(1), broker.windows[slot].output, 0);
        assert_ne!(broker.windows[slot].presentation_placement(), native);

        // Adding the fourth application window moves the oldest one onto
        // Slot0 while its opening effect could still be running.
        for frame in 2..=4 {
            broker
                .create(test_window(owner, session, frame, 0, frame as i32, true), FrameBuffering::Single, 0)
                .unwrap();
        }
        assert_eq!(broker.windows[slot].plane, WindowPlane::Primary);
        assert!(broker.windows[slot].open_transition.is_none());
        assert_eq!(broker.windows[slot].presentation_placement(), native);
        assert!(open_transition(native, WindowPlane::Primary, broker.windows[slot].output, 0).is_none());
    }

    #[test]
    fn closing_stack_demotion_keeps_native_geometry_and_acknowledged_retirement() {
        let owner = WindowOwner::GPGPU_PREVIEW;
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let window = broker
            .create(test_window(owner, session, 7, 0, 0, true), FrameBuffering::Single, 0)
            .unwrap();
        let (slot, _) = unpack_handle(window.raw()).unwrap();
        let native = WindowPlacement { x: -15, ..broker.windows[slot].placement };
        let scaled = close_transition_placement(native, 100, 200, 50);
        broker.windows[slot].state = WindowState::Closing;
        broker.windows[slot].placement = scaled;
        broker.windows[slot].close_transition = Some(WindowCloseTransition {
            lease: FrameReadLease { frame: broker.windows[slot].frame, buffer_index: 0 },
            initial: scaled,
            native,
            started_ms: 1_000,
            delay_ms: 100,
            duration_ms: 200,
            puff_per_mille: 50,
            retire_frame: true,
        });

        broker.demote_to_stack(window);
        let terminal = WindowPlacement { opacity: 0, ..native };
        assert_eq!(broker.windows[slot].placement, terminal);
        assert_eq!(broker.windows[slot].close_transition.unwrap().duration_ms, 0);
        assert!(broker.advance_close_transitions(1_000, Some((100, 100))).is_empty());
        assert_eq!(broker.windows[slot].placement, terminal, "stack close must not scale or fit native geometry");
        assert_eq!(broker.windows[slot].state, WindowState::Closing);

        assert!(broker.acknowledge(window, 0));
        assert_eq!(broker.advance_close_transitions(1_001, None).len(), 1);
        assert_eq!(broker.windows[slot].state, WindowState::Closed);
    }

    fn plane_slot_of(broker: &WindowBroker, window: WindowId) -> usize {
        let (slot, _) = unpack_handle(window.raw()).unwrap();
        broker.windows[slot].plane.slot()
    }

    #[test]
    fn lowest_windows_join_the_stack_while_highest_three_keep_z_order() {
        let owner = WindowOwner::KernelApp(4);
        let mut broker = WindowBroker::new();
        let mut windows = Vec::new();

        for frame in 1..=(LEASE_PLANE_COUNT as u64 + 2) {
            let session = broker.begin_additional_session(owner).unwrap();
            let request = test_window(owner, session, frame, 0, 40, true);
            windows.push(
                broker
                    .create(request, FrameBuffering::Triple, 0)
                    .expect("admission never fails once the lease planes are full"),
            );
        }

        let assigned = windows
            .iter()
            .map(|window| plane_slot_of(&broker, *window))
            .collect::<Vec<_>>();
        // Slot0 is physically below Slots1-3, so the lowest frames share it
        // and the highest three retain monotonically ordered hardware planes.
        assert_eq!(assigned, Vec::from([STACK_PLANE_SLOT, STACK_PLANE_SLOT, 1, 2, 3]));
    }

    #[test]
    fn blueprint_launch_opens_above_shell_and_preserves_existing_order() {
        let owner = WindowOwner::KernelApp(4);
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let below = broker.create(test_window(owner, session, 1, 0, 20, true),
            FrameBuffering::Single, 0).unwrap();
        let shell = broker.create(test_window(owner, session, 2, 0, 90, true),
            FrameBuffering::Single, 0).unwrap();
        let launched = broker.create_on_top(test_window(owner, session, 3, 0, 40, true),
            FrameBuffering::Triple, 0).unwrap();
        let z = |broker: &WindowBroker, id: WindowId| {
            let (slot, _) = unpack_handle(id.raw()).unwrap();
            broker.windows[slot].placement.z
        };
        assert!(z(&broker, below) < z(&broker, shell));
        assert!(z(&broker, shell) < z(&broker, launched));
        assert!(plane_slot_of(&broker, shell) < plane_slot_of(&broker, launched));
        // A later user selection can put the shell back above the app.
        broker.focus_window(shell, OutputId::from_slot(0).unwrap(), 1);
        assert!(z(&broker, launched) < z(&broker, shell));
    }

    #[test]
    fn focused_window_preserves_the_other_windows_order() {
        let owner = WindowOwner::KernelApp(4);
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let windows: Vec<_> = (1..=5).map(|frame| broker.create(
            test_window(owner, session, frame, 0, frame as i32, true),
            FrameBuffering::Single, 0).unwrap()).collect();
        broker.focus_window(windows[0], OutputId::from_slot(0).unwrap(), 1);
        let order: Vec<_> = broker.windows.iter().filter(|w| w.state != WindowState::Closed)
            .map(|w| w.placement.z).collect();
        assert_eq!(order, [4, 0, 1, 2, 3]);
        assert_eq!(plane_slot_of(&broker, windows[0]), 3);
    }

    #[test]
    fn closing_a_window_frees_its_lease_plane_for_the_next_claimant() {
        let owner = WindowOwner::KernelApp(4);
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let first = broker
            .create(test_window(owner, session, 1, 0, 1, true), FrameBuffering::Triple, 0)
            .unwrap();
        assert_eq!(plane_slot_of(&broker, first), FIRST_LEASE_PLANE_SLOT);

        let (slot, _) = unpack_handle(first.raw()).unwrap();
        broker.windows[slot].state = WindowState::Closed;
        broker.release_lease_of(first);

        let next = broker
            .create(test_window(owner, session, 2, 0, 2, true), FrameBuffering::Triple, 0)
            .unwrap();
        assert_eq!(plane_slot_of(&broker, next), FIRST_LEASE_PLANE_SLOT);
    }

    #[test]
    fn trusted_small_controls_share_interaction_plane_without_blueprint_admission() {
        let mut broker = WindowBroker::new();
        for frame in 1..=LEASE_PLANE_COUNT as u64 {
            let owner = WindowOwner::GPGPU_PREVIEW;
            let session = broker.begin_additional_session(owner).unwrap();
            let request = test_window(owner, session, frame, 0, frame as i32, true);
            broker
                .create(request, FrameBuffering::Triple, 0)
                .expect("fill every lease plane");
        }

        let owner = WindowOwner::COLOR_PICKER_SERVICE;
        let session = broker.begin_additional_session(owner).unwrap();
        let mut request = test_window(owner, session, 10, 0, 100, true);
        request.plane = WindowPlane::Interaction;
        let picker = broker
            .create(request, FrameBuffering::Double, 0)
            .expect("slot 4 remains independent of the lease planes");
        let (slot, _) = unpack_handle(picker.raw()).unwrap();
        assert_eq!(broker.windows[slot].plane, WindowPlane::Interaction);
        assert_eq!(broker.windows[slot].plane.slot(), super::super::INTERACTION_OVERLAY_PLANE_SLOT);

        broker
            .replace_frame(
                owner,
                picker,
                FrameHandle::from_raw(11).unwrap(),
                FrameBuffering::Double,
            )
            .expect("replacement remains on the fixed interaction plane");
        assert_eq!(broker.windows[slot].plane, WindowPlane::Interaction);

        let second_session = broker.begin_additional_session(owner).unwrap();
        let mut second = test_window(owner, second_session, 13, 0, 101, true);
        second.plane = WindowPlane::Interaction;
        assert_eq!(
            broker.create(second, FrameBuffering::Double, 0),
            Err(WindowBrokerError::Capacity)
        );

        let blueprint_owner = WindowOwner::Vm(1);
        let blueprint_session = broker.begin_additional_session(blueprint_owner).unwrap();
        let mut blueprint = test_window(blueprint_owner, blueprint_session, 14, 0, 102, true);
        blueprint.plane = WindowPlane::Interaction;
        assert_eq!(
            broker.create(blueprint, FrameBuffering::Double, 0),
            Err(WindowBrokerError::InvalidPlane)
        );
    }

    #[test]
    fn revision_ack_cannot_clear_newer_interaction_damage() {
        let owner = WindowOwner::COLOR_PICKER_SERVICE;
        let mut broker = WindowBroker::new();
        let session = broker.begin_additional_session(owner).unwrap();
        let mut request = test_window(owner, session, 21, 0, 0, true);
        request.plane = WindowPlane::Interaction;
        let window = broker.create(request, FrameBuffering::Double, 0).unwrap();
        let (slot, _) = unpack_handle(window.raw()).unwrap();
        broker.windows[slot].state = WindowState::Closing;
        broker.windows[slot].publish_serial = 4;
        broker.windows[slot].revision = 9;
        broker.windows[slot].damage = Some(DamageRegion::FULL);

        assert!(!broker.acknowledge_revision(window, 4, 8));
        assert_eq!(broker.windows[slot].damage, Some(DamageRegion::FULL));
        assert!(broker.acknowledge_revision(window, 4, 9));
        assert_eq!(broker.windows[slot].damage, None);
    }
}
