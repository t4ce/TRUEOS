//! Timing policy for primary-button gestures on the UI4 desktop.

/// Per-cursor state for double clicks on the desktop and shell launch pacing.
///
/// The caller resets the click sequence for every fresh primary-button press,
/// including presses consumed by a frame or overlay. Only a press which reaches
/// the desktop calls `observe_background_primary_press`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct DesktopPointerGesture {
    last_background_primary_press_ms: Option<u64>,
    next_shell_launch_ms: u64,
}

impl DesktopPointerGesture {
    pub(super) fn cancel_click_sequence(&mut self) {
        self.last_background_primary_press_ms = None;
    }

    /// Record a fresh primary-button press which reached the desktop. Returns
    /// true only for the second press of a double click when the per-cursor
    /// shell-launch interval has elapsed.
    pub(super) fn observe_background_primary_press(&mut self, now_ms: u64) -> bool {
        let double_click = self
            .last_background_primary_press_ms
            .is_some_and(|first_ms| {
                now_ms.saturating_sub(first_ms)
                    <= crate::allcaps::ui4::DESKTOP_DOUBLE_CLICK_MAX_INTERVAL_MS
            });
        self.last_background_primary_press_ms = Some(now_ms);
        double_click && self.reserve_shell_launch(now_ms)
    }

    /// Reserve one shell launch for this cursor, independently of which
    /// desktop control requested it.
    pub(super) fn reserve_shell_launch(&mut self, now_ms: u64) -> bool {
        if now_ms < self.next_shell_launch_ms {
            return false;
        }
        self.next_shell_launch_ms = now_ms.saturating_add(
            crate::allcaps::ui4::DESKTOP_SHELL_LAUNCH_MIN_INTERVAL_MS,
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use super::DesktopPointerGesture;

    #[test]
    fn double_click_interval_is_inclusive_and_expires_at_the_softcap() {
        let mut gesture = DesktopPointerGesture::default();
        assert!(!gesture.observe_background_primary_press(1_000));
        gesture.cancel_click_sequence();
        assert!(gesture.observe_background_primary_press(1_500));

        let mut expired = DesktopPointerGesture::default();
        assert!(!expired.observe_background_primary_press(1_000));
        expired.cancel_click_sequence();
        assert!(!expired.observe_background_primary_press(1_501));
    }

    #[test]
    fn shell_launch_cadence_is_shared_and_per_cursor() {
        let mut first_cursor = DesktopPointerGesture::default();
        let mut second_cursor = DesktopPointerGesture::default();

        assert!(first_cursor.reserve_shell_launch(10_000));
        assert!(!first_cursor.reserve_shell_launch(10_999));
        assert!(second_cursor.reserve_shell_launch(10_500));
        assert!(first_cursor.reserve_shell_launch(11_000));
    }

    #[test]
    fn consumed_primary_press_breaks_a_background_click_pair() {
        let mut gesture = DesktopPointerGesture::default();
        assert!(!gesture.observe_background_primary_press(20_000));
        gesture.cancel_click_sequence();
        assert!(!gesture.observe_background_primary_press(20_200));
    }
}
