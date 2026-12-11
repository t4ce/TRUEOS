//! RTL8125B's legacy single-vector interrupt registers.
//!
//! Register/event definitions and mask/defer/rearm order follow Linux v6.12
//! drivers/net/ethernet/realtek/r8169_main.c: rtl8125_registers,
//! rtl_set_irq_mask, rtl8169_interrupt and rtl8169_poll.

pub(super) const MASK: usize = 0x38;
pub(super) const STATUS: usize = 0x3c;
pub(super) const OWNED_EVENTS: u32 = 0x2f;

pub(super) const INT_CFG0_8125: usize = 0x34;
pub(super) const INT_CFG0_ENABLE_8125: u8 = 1 << 0;
pub(super) const IMR_V2_CLEAR: usize = 0x0D00;
pub(super) const ISR_V2: usize = 0x0D04;
pub(super) const IMR_V2_SET: usize = 0x0D0C;
pub(super) const V2_ROK_Q0: u32 = 1 << 0;
pub(super) const V2_ROK_Q1: u32 = 1 << 1;
pub(super) const V2_TOK_Q0: u32 = 1 << 16;
pub(super) const V2_LINKCHG: u32 = 1 << 21;
pub(super) const V2_Q0_EVENTS: u32 = V2_ROK_Q0 | V2_TOK_Q0 | V2_LINKCHG;
pub(super) const V2_Q1_EVENTS: u32 = V2_ROK_Q1;

pub(super) trait Registers {
    fn read(&mut self, offset: usize) -> u32;
    fn write(&mut self, offset: usize, value: u32);
}

pub(super) fn mask(registers: &mut impl Registers) {
    registers.write(MASK, 0);
    let _ = registers.read(MASK);
}

/// Return the owned causes. The ISR leaves delivery masked for task context.
pub(super) fn dispatch(registers: &mut impl Registers) -> Result<u32, ()> {
    let status = registers.read(STATUS);
    if status & 0xffff == 0xffff {
        mask(registers);
        return Err(());
    }
    let owned = status & OWNED_EVENTS;
    if owned != 0 {
        mask(registers);
        registers.write(STATUS, owned);
        let _ = registers.read(STATUS);
    }
    Ok(owned)
}

/// True means another task drain is necessary; delivery remains masked.
/// The driver must also check its descriptor rings after this readback.
pub(super) fn rearm(registers: &mut impl Registers, interrupted: impl FnOnce() -> bool) -> Result<bool, ()> {
    registers.write(MASK, OWNED_EVENTS);
    let enabled = registers.read(MASK);
    let status = registers.read(STATUS);
    if status & 0xffff == 0xffff {
        mask(registers);
        return Err(());
    }
    // An ISR can legitimately mask/ack between the arm write and readback.
    // Its generation or in-flight handler proves that this is readiness.
    if enabled == 0 && interrupted() { return Ok(true); }
    if enabled != OWNED_EVENTS { mask(registers); return Err(()); }
    if status & OWNED_EVENTS != 0 {
        mask(registers);
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn mask_v2(registers: &mut impl Registers, bits: u32) {
    registers.write(IMR_V2_CLEAR, bits);
    let _ = registers.read(ISR_V2);
}

pub(super) fn mask_and_ack_v2(registers: &mut impl Registers, bits: u32) {
    registers.write(IMR_V2_CLEAR, bits);
    registers.write(ISR_V2, bits);
    let _ = registers.read(ISR_V2);
}

pub(super) fn dispatch_v2(registers: &mut impl Registers, owned_mask: u32) -> Result<u32, ()> {
    let status = registers.read(ISR_V2);
    if status == u32::MAX {
        mask_v2(registers, owned_mask);
        return Err(());
    }
    let owned = status & owned_mask;
    if owned != 0 {
        registers.write(IMR_V2_CLEAR, owned_mask);
        registers.write(ISR_V2, owned);
        let _ = registers.read(ISR_V2);
    }
    Ok(owned)
}

pub(super) fn rearm_v2(
    registers: &mut impl Registers,
    owned_mask: u32,
    interrupted: impl FnOnce() -> bool,
) -> Result<bool, ()> {
    registers.write(IMR_V2_SET, owned_mask);
    let status = registers.read(ISR_V2);
    if status == u32::MAX {
        mask_v2(registers, owned_mask);
        return Err(());
    }
    if interrupted() || (status & owned_mask) != 0 {
        mask_v2(registers, owned_mask);
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Device { mask: u32, status: u32, acked: u32, arrive_on_arm: u32, interrupt_on_arm: bool, inaccessible: bool }
    impl Registers for Device {
        fn read(&mut self, offset: usize) -> u32 {
            if self.inaccessible { return u32::MAX; }
            match offset {
                MASK | IMR_V2_SET => self.mask,
                STATUS | ISR_V2 => self.status,
                _ => panic!("register"),
            }
        }
        fn write(&mut self, offset: usize, value: u32) {
            match offset {
                MASK => { self.mask = value; if value != 0 { self.status |= self.arrive_on_arm; if self.interrupt_on_arm { self.mask = 0; self.status = 0; } } }
                STATUS => { self.acked |= value; self.status &= !value; }
                IMR_V2_SET => {
                    self.mask |= value;
                    if value != 0 {
                        self.status |= self.arrive_on_arm;
                        if self.interrupt_on_arm {
                            self.mask &= !value;
                            self.status &= !value;
                        }
                    }
                }
                IMR_V2_CLEAR => { self.mask &= !value; }
                ISR_V2 => { self.acked |= value; self.status &= !value; }
                _ => panic!("register"),
            }
        }
    }
    #[test]
    fn interrupt_masks_before_ack_and_preserves_unowned_causes() {
        let mut device = Device { mask: OWNED_EVENTS, status: 0x85, ..Default::default() };
        assert_eq!(dispatch(&mut device), Ok(5));
        assert_eq!((device.mask, device.acked, device.status), (0, 5, 0x80));
    }
    #[test]
    fn interrupt_arriving_during_rearm_cannot_be_slept_through() {
        let mut device = Device { arrive_on_arm: 1, ..Default::default() };
        assert_eq!(rearm(&mut device, || false), Ok(true));
        assert_eq!(device.mask, 0);
        assert_eq!(device.status, 1);
    }
    #[test]
    fn quiet_rearm_preserves_only_owned_enable_bits() {
        let mut device = Device { status: 0x80, ..Default::default() };
        assert_eq!(rearm(&mut device, || false), Ok(false));
        assert_eq!(device.mask, OWNED_EVENTS);
        assert_eq!(device.status, 0x80);
    }
    #[test]
    fn inaccessible_device_remains_masked() {
        let mut device = Device { inaccessible: true, ..Default::default() };
        assert_eq!(dispatch(&mut device), Err(()));
        assert_eq!(device.mask, 0);
        assert_eq!(rearm(&mut device, || false), Err(()));
        assert_eq!(device.mask, 0);
    }
    #[test]
    fn isr_mask_and_ack_during_arm_is_readiness_before_or_after_generation_publication() {
        for (active_handlers, generation_changed) in [(1, false), (0, true)] {
            let mut device = Device { interrupt_on_arm: true, ..Default::default() };
            assert_eq!(rearm(&mut device, || active_handlers != 0 || generation_changed), Ok(true));
            assert_eq!(device.mask, 0);
        }
    }

    #[test]
    fn dispatch_and_rearm_v2_are_per_queue_and_isolated() {
        let mut device = Device {
            mask: V2_Q0_EVENTS | V2_Q1_EVENTS,
            status: V2_ROK_Q0 | V2_ROK_Q1 | V2_TOK_Q0,
            ..Default::default()
        };
        assert_eq!(dispatch_v2(&mut device, V2_Q1_EVENTS), Ok(V2_ROK_Q1));
        assert_eq!(device.mask, V2_Q0_EVENTS);
        assert_eq!(device.status, V2_ROK_Q0 | V2_TOK_Q0);
        assert_eq!(device.acked, V2_ROK_Q1);

        assert_eq!(dispatch_v2(&mut device, V2_Q0_EVENTS), Ok(V2_ROK_Q0 | V2_TOK_Q0));
        assert_eq!(device.mask, 0);
        assert_eq!(device.status, 0);

        assert_eq!(rearm_v2(&mut device, V2_Q0_EVENTS, || false), Ok(false));
        assert_eq!(device.mask, V2_Q0_EVENTS);
        assert_eq!(rearm_v2(&mut device, V2_Q1_EVENTS, || false), Ok(false));
        assert_eq!(device.mask, V2_Q0_EVENTS | V2_Q1_EVENTS);

        // Rearm race on Q1 leaves Q0 armed while Q1 returns true and re-masks Q1.
        device.mask = V2_Q0_EVENTS;
        assert_eq!(rearm_v2(&mut device, V2_Q1_EVENTS, || true), Ok(true));
        assert_eq!(device.mask, V2_Q0_EVENTS);

        // Latched V2_ROK_Q1 while masked is cleared by mask_and_ack_v2 without touching Q0.
        device.mask = V2_Q0_EVENTS;
        device.status = V2_ROK_Q0 | V2_ROK_Q1;
        mask_and_ack_v2(&mut device, V2_Q1_EVENTS);
        assert_eq!(device.mask, V2_Q0_EVENTS);
        assert_eq!(device.status, V2_ROK_Q0);
        assert_eq!(rearm_v2(&mut device, V2_Q1_EVENTS, || false), Ok(false));
        assert_eq!(device.mask, V2_Q0_EVENTS | V2_Q1_EVENTS);

        device.inaccessible = true;
        assert_eq!(dispatch_v2(&mut device, V2_Q0_EVENTS), Err(()));
        assert_eq!(rearm_v2(&mut device, V2_Q1_EVENTS, || false), Err(()));
    }
}
