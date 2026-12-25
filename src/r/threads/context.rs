//! x86-64 System V stack continuations. A suspended stack stays pinned and
//! must only be resumed on its original carrier. No Rust reference into its
//! active frames may be used by the parent while the continuation is running.

pub(super) use super::stack::Stack;

/// Switch the low-address process view while retaining all host kernel and
/// guarded-stack mappings. Restore the returned CR3 before polling other work.
///
/// The caller owns the new tables and every stack they expose for this entire
/// interval. Flush global translations too: a host low identity mapping must
/// never survive as a scoped thread's view of the Hull parent's stack.
#[cfg(not(target_os = "linux"))]
pub(super) unsafe fn replace_address_space(next: u64) -> u64 {
    use x86_64::PhysAddr;
    use x86_64::registers::control::{Cr3, Cr4, Cr4Flags};
    use x86_64::structures::paging::PhysFrame;

    let (frame, flags) = Cr3::read_raw();
    let previous = frame.start_address().as_u64() | u64::from(flags);
    if previous == next {
        return previous;
    }
    let cr4 = Cr4::read_raw();
    let global = Cr4Flags::PAGE_GLOBAL.bits();
    unsafe {
        if cr4 & global != 0 {
            Cr4::write_raw(cr4 & !global);
        }
        Cr3::write_raw(
            PhysFrame::containing_address(PhysAddr::new(next & 0x000f_ffff_ffff_f000)),
            (next & 0xfff) as u16,
        );
        if cr4 & global != 0 {
            Cr4::write_raw(cr4);
        }
    }
    previous
}

core::arch::global_asm!(
    ".global trueos_thread_context_swap",
    ".type trueos_thread_context_swap,@function",
    "trueos_thread_context_swap:",
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    // Control state plus all sixteen 256-bit vector registers. The upper
    // halves are ordinary program state for AVX2 tasks and app threads.
    "sub rsp, 544",
    "stmxcsr [rsp]",
    "fnstcw [rsp + 4]",
    "vmovdqu [rsp + 32], ymm0",
    "vmovdqu [rsp + 64], ymm1",
    "vmovdqu [rsp + 96], ymm2",
    "vmovdqu [rsp + 128], ymm3",
    "vmovdqu [rsp + 160], ymm4",
    "vmovdqu [rsp + 192], ymm5",
    "vmovdqu [rsp + 224], ymm6",
    "vmovdqu [rsp + 256], ymm7",
    "vmovdqu [rsp + 288], ymm8",
    "vmovdqu [rsp + 320], ymm9",
    "vmovdqu [rsp + 352], ymm10",
    "vmovdqu [rsp + 384], ymm11",
    "vmovdqu [rsp + 416], ymm12",
    "vmovdqu [rsp + 448], ymm13",
    "vmovdqu [rsp + 480], ymm14",
    "vmovdqu [rsp + 512], ymm15",
    "mov [rdi], rsp",
    "mov rsp, [rsi]",
    "vmovdqu ymm0, [rsp + 32]",
    "vmovdqu ymm1, [rsp + 64]",
    "vmovdqu ymm2, [rsp + 96]",
    "vmovdqu ymm3, [rsp + 128]",
    "vmovdqu ymm4, [rsp + 160]",
    "vmovdqu ymm5, [rsp + 192]",
    "vmovdqu ymm6, [rsp + 224]",
    "vmovdqu ymm7, [rsp + 256]",
    "vmovdqu ymm8, [rsp + 288]",
    "vmovdqu ymm9, [rsp + 320]",
    "vmovdqu ymm10, [rsp + 352]",
    "vmovdqu ymm11, [rsp + 384]",
    "vmovdqu ymm12, [rsp + 416]",
    "vmovdqu ymm13, [rsp + 448]",
    "vmovdqu ymm14, [rsp + 480]",
    "vmovdqu ymm15, [rsp + 512]",
    "ldmxcsr [rsp]",
    "fldcw [rsp + 4]",
    "add rsp, 544",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret",
    ".size trueos_thread_context_swap, .-trueos_thread_context_swap",
    ".global trueos_thread_context_start",
    ".type trueos_thread_context_start,@function",
    "trueos_thread_context_start:",
    "mov rdi, r12",
    "sub rsp, 8",
    "call r13",
    "ud2",
    ".size trueos_thread_context_start, .-trueos_thread_context_start",
);

#[cfg(all(test, target_arch = "x86_64"))]
core::arch::global_asm!(
    ".global trueos_thread_test_ymm_swap",
    ".type trueos_thread_test_ymm_swap,@function",
    "trueos_thread_test_ymm_swap:",
    "push r12",
    "mov r12, rdx",
    "vmovdqu ymm0, [r12]",
    "call trueos_thread_context_swap",
    "vpcmpeqb ymm1, ymm0, [r12]",
    "vpmovmskb eax, ymm1",
    "cmp eax, -1",
    "sete al",
    "movzx eax, al",
    "vzeroupper",
    "pop r12",
    "ret",
    ".size trueos_thread_test_ymm_swap, .-trueos_thread_test_ymm_swap",
);

unsafe extern "C" {
    fn trueos_thread_context_swap(from: *mut usize, to: *const usize);
    fn trueos_thread_context_start();
    #[cfg(all(test, target_arch = "x86_64"))]
    fn trueos_thread_test_ymm_swap(from: *mut usize, to: *const usize, pattern: *const u8) -> u8;
}

impl Stack {
    pub(super) unsafe fn initialize(
        &mut self,
        data: *mut (),
        entry: unsafe extern "C" fn(*mut ()) -> !,
    ) -> usize {
        // After ret, RSP is 8 modulo 16, as required on SysV function entry.
        let top = unsafe { self.ptr().as_ptr().add(self.len() & !15).sub(8) };
        // The saved frame is six callee-saved GPRs, a return address, and the
        // 544-byte MXCSR/x87/control/YMM area consumed by context_swap.
        let frame = unsafe { top.sub(600).cast::<usize>() };
        unsafe {
            core::ptr::write_bytes(frame.cast::<u8>(), 0, 600);
            frame.add(0).write(0x037f_0000_1f80); // x87 control word, MXCSR
            frame.add(68).write(0); // r15
            frame.add(69).write(0); // r14
            frame.add(70).write(entry as usize); // r13
            frame.add(71).write(data as usize); // r12
            frame.add(72).write(0); // rbx
            frame.add(73).write(0); // rbp
            frame
                .add(74)
                .write(trueos_thread_context_start as *const () as usize);
        }
        frame as usize
    }
}

/// Caller guarantees both stacks remain valid and exclusively owned until
/// control returns, and calls occur on the same carrier with no held lock.
pub(super) unsafe fn swap(from: *mut usize, to: *const usize) {
    unsafe { trueos_thread_context_swap(from, to) }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;

    #[repr(align(32))]
    struct YmmPattern([u8; 32]);

    impl YmmPattern {
        const fn new(seed: u8) -> Self {
            let mut bytes = [0; 32];
            let mut index = 0;
            while index < bytes.len() {
                bytes[index] = seed.wrapping_add(index as u8);
                index += 1;
            }
            Self(bytes)
        }

        fn as_ptr(&self) -> *const u8 {
            self.0.as_ptr()
        }
    }

    #[repr(align(32))]
    struct YmmState {
        parent: usize,
        child: usize,
        parent_pattern: YmmPattern,
        child_pattern: YmmPattern,
        child_prepared: bool,
        child_result: u8,
    }

    struct State {
        parent: usize,
        child: usize,
        stage: usize,
        address: usize,
    }

    unsafe extern "C" fn entry(data: *mut ()) -> ! {
        let state = data.cast::<State>();
        let mut retained = [17usize; 128];
        unsafe {
            (*state).address = retained.as_ptr() as usize;
            (*state).stage = 1;
            swap(&mut (*state).child, &(*state).parent);
            assert_eq!((*state).stage, 2);
            retained[31] += 5;
            assert_eq!(retained[31], 22);
            (*state).stage = 3;
            swap(&mut (*state).child, &(*state).parent);
        }
        panic!("completed continuation resumed")
    }

    unsafe extern "C" fn ymm_entry(data: *mut ()) -> ! {
        let state = data.cast::<YmmState>();
        unsafe {
            (*state).child_prepared = true;
            (*state).child_result = trueos_thread_test_ymm_swap(
                &mut (*state).child,
                &(*state).parent,
                (*state).child_pattern.as_ptr(),
            );
            swap(&mut (*state).child, &(*state).parent);
        }
        panic!("completed YMM continuation resumed")
    }

    #[test]
    fn retains_independent_frames_across_multiple_resumes() {
        let mut stack = Stack::new(256 * 1024).unwrap();
        let mut state = State {
            parent: 0,
            child: 0,
            stage: 0,
            address: 0,
        };
        state.child = unsafe { stack.initialize((&mut state as *mut State).cast(), entry) };
        unsafe { swap(&mut state.parent, &state.child) };
        assert_eq!(state.stage, 1);
        assert!(state.address >= stack.ptr().as_ptr() as usize);
        assert!(state.address < stack.ptr().as_ptr() as usize + stack.len());
        state.stage = 2;
        unsafe { swap(&mut state.parent, &state.child) };
        assert_eq!(state.stage, 3);
    }

    #[test]
    fn preserves_all_ymm_bits_across_thread_switches() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let mut stack = Stack::new(256 * 1024).unwrap();
        let mut state = YmmState {
            parent: 0,
            child: 0,
            parent_pattern: YmmPattern::new(0x10),
            child_pattern: YmmPattern::new(0x90),
            child_prepared: false,
            child_result: 0,
        };
        state.child = unsafe { stack.initialize((&mut state as *mut YmmState).cast(), ymm_entry) };

        let parent_result = unsafe {
            trueos_thread_test_ymm_swap(
                &mut state.parent,
                &state.child,
                state.parent_pattern.as_ptr(),
            )
        };
        assert_eq!(parent_result, 1);
        assert!(state.child_prepared);

        unsafe { swap(&mut state.parent, &state.child) };
        assert_eq!(state.child_result, 1);
    }
}
