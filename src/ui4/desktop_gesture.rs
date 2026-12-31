//! Timing policy for primary-button gestures on the UI4 desktop.

/// Per-cursor state for double clicks on the desktop and shell launch pacing.
///
/// Every fresh primary-button press starts with `begin_primary_press`. If a
/// frame or overlay consumes that press, its pending marker is retired by the
/// next press, breaking the double-click pair without needing a return path
/// through the input broker's many gesture handlers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct DesktopPointerGesture {
    double_click_max_interval_ms: u64,
    shell_launch_min_interval_ms: u64,
    last_background_primary_press_ms: Option<u64>,
    primary_press_pending: bool,
    next_shell_launch_ms: u64,
}

impl DesktopPointerGesture {
    pub(super) const fn new(
        double_click_max_interval_ms: u64,
        shell_launch_min_interval_ms: u64,
    ) -> Self {
        Self {
            double_click_max_interval_ms,
            shell_launch_min_interval_ms,
            last_background_primary_press_ms: None,
            primary_press_pending: false,
            next_shell_launch_ms: 0,
        }
    }

    pub(super) fn begin_primary_press(&mut self) {
        if self.primary_press_pending {
            self.last_background_primary_press_ms = None;
        }
        self.primary_press_pending = true;
    }

    /// Record a fresh primary-button press which reached the desktop. Returns
    /// true only for the second press of a double click when the per-cursor
    /// shell-launch interval has elapsed.
    pub(super) fn observe_background_primary_press(&mut self, now_ms: u64) -> bool {
        self.primary_press_pending = false;
        let double_click = self
            .last_background_primary_press_ms
            .is_some_and(|first_ms| {
                now_ms.saturating_sub(first_ms) <= self.double_click_max_interval_ms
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
        self.next_shell_launch_ms = now_ms.saturating_add(self.shell_launch_min_interval_ms);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::DesktopPointerGesture;

    fn test_gesture() -> DesktopPointerGesture {
        DesktopPointerGesture::new(500, 1_000)
    }

    #[test]
    fn double_click_interval_is_inclusive_and_expires_at_the_softcap() {
        let mut gesture = test_gesture();
        gesture.begin_primary_press();
        assert!(!gesture.observe_background_primary_press(1_000));
        gesture.begin_primary_press();
        assert!(gesture.observe_background_primary_press(1_500));

        let mut expired = test_gesture();
        expired.begin_primary_press();
        assert!(!expired.observe_background_primary_press(1_000));
        expired.begin_primary_press();
        assert!(!expired.observe_background_primary_press(1_501));
    }

    #[test]
    fn shell_launch_cadence_is_shared_and_per_cursor() {
        let mut first_cursor = test_gesture();
        let mut second_cursor = test_gesture();

        assert!(first_cursor.reserve_shell_launch(10_000));
        assert!(!first_cursor.reserve_shell_launch(10_999));
        assert!(second_cursor.reserve_shell_launch(10_500));
        assert!(first_cursor.reserve_shell_launch(11_000));
    }

    #[test]
    fn consumed_primary_press_breaks_a_background_click_pair() {
        let mut gesture = test_gesture();
        gesture.begin_primary_press();
        assert!(!gesture.observe_background_primary_press(20_000));
        gesture.begin_primary_press();
        gesture.begin_primary_press();
        assert!(!gesture.observe_background_primary_press(20_200));
    }
}
