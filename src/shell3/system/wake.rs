use super::{
    MatrixTarget,
    helper::{self, Screen},
    picker::{Event, Picker},
    tui::{self, Frontend},
};
use crate::r::services::voice_keyword_service;
use alloc::{format, string::String};
use trueos_time::Timer;

pub(super) const SLOT: &str = "wake";
const LABELS: [&str; 2] = ["Teach TrueOS", "Stop wake word"];

pub(super) fn start(frontend: Frontend) -> Result<(), String> {
    if tui::guest_frontend_account(frontend).is_some() {
        return Err("The wake word requires a human terminal.".into());
    }
    let Some((target, spawner)) = helper::admit(SLOT, frontend)? else {
        return Ok(());
    };
    let task = menu_task(target.clone()).map_err(|_| {
        tui::cancel_native_attach(&target);
        super::MatrixSlots::drop_slot(Some(SLOT));
        String::from("Wake word menu task pool is full.")
    })?;
    spawner.spawn(task);
    Ok(())
}

#[trueos_executor::task(pool_size = 2)]
async fn menu_task(target: MatrixTarget) {
    let mut picker = Picker::default();
    let mut screen = Screen::default();
    let mut visible_surface = None;
    let mut error = None;
    while let Some((bytes, _)) = tui::native_read(&target) {
        let Some(frontend) = tui::native_frontend(&target) else {
            visible_surface = None;
            Timer::after_millis(100).await;
            continue;
        };
        if tui::guest_frontend_account(frontend).is_some() {
            tui::native_return(&target);
            visible_surface = None;
            continue;
        }
        let surface = (frontend.id, frontend.cols, frontend.rows);
        if visible_surface == Some(surface) {
            let now = crate::chronos::monotonic_nanos();
            match picker.input(&bytes, LABELS.len(), frontend.rows, now) {
                Some(Event::Choose(0)) => error = voice_keyword_service::start().err(),
                Some(Event::Choose(1)) => {
                    voice_keyword_service::stop();
                    error = None;
                }
                Some(Event::Quit) => {
                    tui::native_write(&target, b"\x1b[?1000l\x1b[?1006l\x1b[?25h\x1b[0m");
                    tui::native_return(&target);
                    visible_surface = None;
                    continue;
                }
                _ => {}
            }
        } else {
            visible_surface = Some(surface);
            picker = Picker::default();
            screen.invalidate();
            error = None;
        }
        let status = voice_keyword_service::status();
        let summary = match error {
            Some(error) => format!("{status} {error}"),
            None => String::from(status),
        };
        let lines = picker.frame("TrueOS wake word", &summary, &LABELS, frontend.rows);
        screen.paint(&target, &lines, frontend.cols, frontend.rows);
        Timer::after_millis(100).await;
    }
}
