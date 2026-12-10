//! Native CPU performance selector and return to the originating Matrix slot.
//!
//! Profiles and per-core-kind edits only change the requested policy. Every
//! CPU applies it passively when it next wakes, so a halted CPU is never
//! forced awake; the resulting table is printed into the originating slot.
use super::output::{DumpTarget as MatrixTarget, Output};
use crate::efi::acpi::tlb::execute;
use crate::power::hwp::{self, CoreKind};
use crate::power::hwp_policy::Profile;
use alloc::{string::String, vec::Vec};

use super::{
    helper::{self, Screen},
    picker::{Event, Picker},
    tui::{self, Frontend},
};
use spin::Mutex;
use trueos_time::{Duration, Timer};

static ORIGINS: Mutex<Vec<(super::MatrixSlotLease, MatrixTarget)>> = Mutex::new(Vec::new());
static RETURNS: Mutex<Vec<(u64, MatrixTarget)>> = Mutex::new(Vec::new());

const FORM_PROMPT: &str = "min|max|epp VALUE  (levels: lowest efficient guaranteed highest 1-255; epp: performance balanced power saver 0-255)";

pub(super) fn take_return(frontend: u64) -> Option<MatrixTarget> {
    let mut entries = RETURNS.lock();
    let index = entries.iter().position(|(id, _)| *id == frontend)?;
    Some(entries.remove(index).1)
}

pub(super) fn start(frontend: Frontend, origin: MatrixTarget) -> Result<(), String> {
    let Some((target, spawner)) = helper::admit("cpu", frontend)? else {
        return Ok(());
    };
    let task = menu_task(target.clone()).map_err(|_| {
        tui::cancel_native_attach(&target);
        String::from("CPU menu task pool is full.")
    })?;
    {
        let mut origins = ORIGINS.lock();
        let lease = super::matrix_target_slot_lease(&target);
        origins.retain(|(slot, _)| slot != &lease);
        origins.push((lease, origin));
    }
    spawner.spawn(task);
    Ok(())
}

#[derive(Clone, Copy)]
enum Choice {
    State,
    Profile(Profile),
    Edit(CoreKind),
    Return,
}

const CHOICES: [(Choice, &str); 8] = [
    (Choice::State, "State — latest per-CPU HWP snapshots"),
    (
        Choice::Profile(Profile::Performance),
        "Profile Performance — min base, max turbo, preference 0 (F11)",
    ),
    (
        Choice::Profile(Profile::Balanced),
        "Profile Balanced — full range, hardware ramps by load",
    ),
    (
        Choice::Profile(Profile::Efficient),
        "Profile Efficient — capped at the base clock",
    ),
    (
        Choice::Profile(Profile::Low),
        "Profile Low — about the firmware default (about 0.9 GHz)",
    ),
    (Choice::Edit(CoreKind::Performance), "P-cores — change min, max or epp"),
    (Choice::Edit(CoreKind::Efficiency), "E-cores — change min, max or epp"),
    (Choice::Return, "Return"),
];

fn close_selector(
    target: &super::MatrixTarget,
    frontend: u64,
    return_origin: bool,
) -> Option<MatrixTarget> {
    let mut origins = ORIGINS.lock();
    let lease = super::matrix_target_slot_lease(target);
    let index = origins.iter().position(|(slot, _)| slot == &lease)?;
    let origin = origins.remove(index).1;
    drop(origins);
    if return_origin {
        RETURNS.lock().push((frontend, origin.clone()));
    }
    super::MatrixSlots::drop_slot(Some(super::matrix_target_slot_lease(target).name()));
    super::service::notify_work();
    Some(origin)
}

#[trueos_executor::task(pool_size = 2)]
async fn menu_task(target: super::MatrixTarget) {
    let mut picker = Picker::default();
    let mut screen = Screen::default();
    let mut editing: Option<CoreKind> = None;
    let mut message = hwp::policy_text();
    let labels: Vec<&str> = CHOICES.iter().map(|(_, label)| *label).collect();
    while let Some((bytes, _)) = tui::native_read(&target) {
        if !tui::native_visible(&target) {
            Timer::after(Duration::from_millis(20)).await;
            continue;
        }
        let Some(frontend) = tui::native_frontend(&target) else {
            break;
        };
        let (cols, rows) = (frontend.cols, frontend.rows);
        let now = crate::chronos::monotonic_nanos();
        let mut command = None;
        if let Some(event) = picker.input(&bytes, labels.len(), rows, now) {
            match event {
                Event::Choose(index) => match CHOICES.get(index).map(|(choice, _)| *choice) {
                    Some(Choice::State) => command = Some("hwp"),
                    Some(Choice::Profile(profile)) => {
                        hwp::set_profile(profile);
                        command = Some("hwp apply");
                    }
                    Some(Choice::Edit(kind)) => {
                        picker.form(FORM_PROMPT);
                        editing = Some(kind);
                    }
                    Some(Choice::Return) | None => {
                        close_selector(&target, frontend.id, true);
                        break;
                    }
                },
                Event::Submit(value) => {
                    if let Some(kind) = editing {
                        match hwp::edit_setting(kind, &value) {
                            Ok(_) => command = Some("hwp apply"),
                            Err(error) => message = String::from(error),
                        }
                    }
                }
                Event::Quit => {
                    if editing.take().is_some() {
                        picker.clear_form();
                    } else {
                        close_selector(&target, frontend.id, true);
                        break;
                    }
                }
            }
        }
        if let Some(command) = command {
            let Some(spawner) = crate::workers::pick_background_spawner() else {
                message = "No background worker is ready.".into();
                continue;
            };
            if let Some(origin) = close_selector(&target, frontend.id, true) {
                let output = Output::slot(origin, cols);
                execute(&spawner, &output, &mut command.split_whitespace());
            }
            break;
        }
        let lines = picker.frame("CPU  performance", &message, &labels, rows);
        screen.paint(&target, &lines, cols, rows);
        Timer::after(Duration::from_millis(20)).await;
    }
    let lease = super::matrix_target_slot_lease(&target);
    ORIGINS.lock().retain(|(slot, _)| slot != &lease);
}
