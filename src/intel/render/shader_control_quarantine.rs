//! Pure quarantine state for the diagnostic shader-control probe.

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
pub(super) struct ShaderControlQuarantine {
    quarantined: bool,
}

impl ShaderControlQuarantine {
    pub(super) const fn new() -> Self {
        Self { quarantined: false }
    }

    pub(super) fn begin(&mut self) -> Result<(), &'static str> {
        if self.quarantined {
            Err("shader-control-probe-quarantined")
        } else {
            Ok(())
        }
    }

    pub(super) fn ambiguous_retirement(&mut self) {
        self.quarantined = true;
    }

    #[cfg(test)]
    pub(super) const fn is_quarantined(self) -> bool {
        self.quarantined
    }
}

#[cfg(test)]
mod tests {
    use super::ShaderControlQuarantine;

    #[test]
    fn ambiguous_retirement_latches_across_later_attempts() {
        let mut state = ShaderControlQuarantine::new();
        assert_eq!(state.begin(), Ok(()));
        assert!(!state.is_quarantined());
        state.ambiguous_retirement();
        assert!(state.is_quarantined());
        for _ in 0..3 {
            assert_eq!(state.begin(), Err("shader-control-probe-quarantined"));
        }
    }

    #[test]
    fn clean_completion_does_not_quarantine() {
        let mut state = ShaderControlQuarantine::new();
        assert_eq!(state.begin(), Ok(()));
        assert_eq!(state.begin(), Ok(()));
        assert!(!state.is_quarantined());
    }
}
