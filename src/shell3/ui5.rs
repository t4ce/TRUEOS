use crate::r::keyboard::TrueosKeyboardOutputEvent;
use crate::ui4::{
    self, CursorFrameKey, DamageRect, FrameBuffering, FrameCadence, FrameContent, FrameHandle,
    FrameSpec, OutputId, PremultipliedRgba8, ScanoutFormat, WindowCreate, WindowId,
    WindowInteraction, WindowOwner, WindowPlacement, WindowPlane, WindowSessionId,
};

const OWNER: WindowOwner = WindowOwner::SHELL3_SERVICE;
const WIDTH: u32 = 960;
const HEIGHT: u32 = 540;
const FRAME_INTERVAL_NS: u64 = 33_333_333;

pub(super) struct Preview {
    session: WindowSessionId,
    frame: FrameHandle,
    window: WindowId,
    demo: o1ui5::OwnedDemo,
    last_frame_ns: u64,
}

impl Preview {
    pub(super) fn open() -> Result<Self, &'static str> {
        let output = OutputId::from_slot(0).ok_or("ui5: UI4 output unavailable")?;
        let (screen_width, screen_height) =
            ui4::output_dimensions().ok_or("ui5: UI4 scanout unavailable")?;
        let frame = ui4::create_frame(FrameSpec {
            output,
            content: FrameContent::Image,
            cadence: FrameCadence::Dirty,
            buffering: FrameBuffering::Double,
            format: ScanoutFormat::Rgba8888Premultiplied,
            width: WIDTH,
            height: HEIGHT,
            base_color: Some(PremultipliedRgba8::from_straight_rgba(10, 11, 14, 255)),
        })
        .map_err(|_| "ui5: could not allocate preview frame")?;
        let Ok(session) = ui4::begin_additional_window_session(OWNER) else {
            ui4::retire_frame_when_released(frame);
            return Err("ui5: could not create UI4 session");
        };

        let result = (|| {
            let mut demo = o1ui5::OwnedDemo::init(WIDTH as f32, HEIGHT as f32);
            render_frame(frame, &mut demo)?;
            let window = ui4::create_window(WindowCreate {
                owner: OWNER,
                session,
                frame,
                output,
                plane: WindowPlane::Primary,
                placement: WindowPlacement {
                    x: (screen_width.saturating_sub(WIDTH) / 2) as i32,
                    y: (screen_height.saturating_sub(HEIGHT) / 2) as i32,
                    width: WIDTH,
                    height: HEIGHT,
                    z: 100,
                    opacity: u8::MAX,
                    visible: true,
                },
                interaction: WindowInteraction::MOVABLE_FRAME,
            })
            .map_err(|_| "ui5: could not create UI4 window")?;
            let _ = ui4::set_window_title(
                OWNER,
                window,
                "O1UI5 · Shingle floor · animated CPU demo / WGSL packaged · Esc closes",
            );
            ui4::publish_window_frame(OWNER, window, DamageRect::FULL)
                .map_err(|_| "ui5: could not publish preview window")?;
            Ok(Self {
                session,
                frame,
                window,
                demo,
                last_frame_ns: crate::chronos::monotonic_nanos(),
            })
        })();
        if result.is_err() {
            let _ = ui4::finish_window_session(OWNER, session);
            ui4::retire_frame_when_released(frame);
        }
        result
    }

    pub(super) fn select_from(&self, shell_window: WindowId, event: &TrueosKeyboardOutputEvent) {
        ui4::reselect_window_for_keyboard(
            event,
            CursorFrameKey::new(OWNER, shell_window),
            CursorFrameKey::new(OWNER, self.window),
        );
    }

    pub(super) fn due(&self, now: u64) -> bool {
        !self.is_closed() && now.saturating_sub(self.last_frame_ns) >= FRAME_INTERVAL_NS
    }

    pub(super) fn present(&mut self, now: u64) -> Result<(), &'static str> {
        let elapsed_ns = now.saturating_sub(self.last_frame_ns);
        if elapsed_ns < FRAME_INTERVAL_NS {
            return Ok(());
        }
        let dt_sec = (elapsed_ns as f32 / 1_000_000_000.0).min(0.1);
        self.demo.step(dt_sec);
        render_frame(self.frame, &mut self.demo)?;
        ui4::publish_window_frame(OWNER, self.window, DamageRect::FULL)
            .map_err(|_| "ui5: could not publish animated frame")?;
        self.last_frame_ns = now;
        Ok(())
    }

    pub(super) fn is_closed(&self) -> bool {
        ui4::window_is_closed(OWNER, self.window)
    }
}

fn render_frame(frame: FrameHandle, demo: &mut o1ui5::OwnedDemo) -> Result<(), &'static str> {
    let lease =
        ui4::acquire_frame_buffer(frame).map_err(|_| "ui5: preview frame buffer unavailable")?;
    let view = match ui4::writable_rgba_view(lease) {
        Ok(view) => view,
        Err(_) => {
            let _ = ui4::cancel_frame_buffer(lease);
            return Err("ui5: preview RGBA view unavailable");
        }
    };
    let pixels = unsafe { core::slice::from_raw_parts_mut(view.virt, view.byte_len) };
    demo.blit_ui4_rgba(pixels, view.width, view.height, view.pitch as usize);
    crate::intel::dma_flush(view.virt, view.byte_len);
    if ui4::mark_frame_buffer_fully_opaque(lease).is_err() {
        let _ = ui4::cancel_frame_buffer(lease);
        return Err("ui5: could not mark preview buffer opaque");
    }
    if ui4::publish_frame_buffer(lease).is_err() {
        let _ = ui4::cancel_frame_buffer(lease);
        return Err("ui5: could not publish preview buffer");
    }
    Ok(())
}

impl Drop for Preview {
    fn drop(&mut self) {
        if !self.is_closed() {
            let _ = ui4::close_window(OWNER, self.window);
        }
        let _ = ui4::finish_window_session(OWNER, self.session);
        ui4::retire_frame_when_released(self.frame);
    }
}
