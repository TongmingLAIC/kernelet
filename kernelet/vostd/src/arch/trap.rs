// SPDX-License-Identifier: MPL-2.0

//! The raw user context, which is also the shape the endovisor copies to and
//! from `task_pt_regs(current)`.

use super::cpu::context::{self, GeneralRegs};

/// Linux x86-64 user code and data selectors used by the carrier.
pub const USER_CS_VALUE: usize = 0x33;
pub const USER_SS_VALUE: usize = 0x2b;

/// Userspace context.
///
/// On bare metal the trailing fields are filled in by the trap handler from the
/// hardware.
/// Here the endovisor fills them in from Linux's `struct pt_regs`
/// and its page-fault information.
/// `fault_addr` is an addition to real OSTD's layout, which reads CR2 instead.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RawUserContext {
    pub(crate) general: GeneralRegs,
    pub(crate) trap_num: usize,
    pub(crate) error_code: usize,
    pub(crate) fault_addr: usize,
    pub(crate) fs_base: usize,
    pub(crate) gs_base: usize,
    pub(crate) fsindex: u16,
    pub(crate) gsindex: u16,
    pub(crate) pkru: u32,
    pub(crate) frame: usize,
}

const _: () = assert!(core::mem::size_of::<RawUserContext>() == 200);
const _: () = assert!(core::mem::offset_of!(RawUserContext, frame) == 192);

// Linux x86-64 pt_regs word indices, in the host structure's field order.
const PT_REGS_R15: usize = 0;
const PT_REGS_R14: usize = 1;
const PT_REGS_R13: usize = 2;
const PT_REGS_R12: usize = 3;
const PT_REGS_RBP: usize = 4;
const PT_REGS_RBX: usize = 5;
const PT_REGS_R11: usize = 6;
const PT_REGS_R10: usize = 7;
const PT_REGS_R9: usize = 8;
const PT_REGS_R8: usize = 9;
const PT_REGS_RAX: usize = 10;
const PT_REGS_RCX: usize = 11;
const PT_REGS_RDX: usize = 12;
const PT_REGS_RSI: usize = 13;
const PT_REGS_RDI: usize = 14;
// Word 15 is orig_ax, which is not a GeneralRegs field.
const PT_REGS_RIP: usize = 16;
pub(crate) const PT_REGS_CS: usize = 17;
pub(crate) const PT_REGS_FLAGS: usize = 18;
const PT_REGS_RSP: usize = 19;
pub(crate) const PT_REGS_SS: usize = 20;

// GeneralRegs order, mapped onto the named Linux frame words above.
pub(crate) const PT_REGS_INDICES: [usize; 18] = [
    PT_REGS_RAX,
    PT_REGS_RBX,
    PT_REGS_RCX,
    PT_REGS_RDX,
    PT_REGS_RSI,
    PT_REGS_RDI,
    PT_REGS_RBP,
    PT_REGS_RSP,
    PT_REGS_R8,
    PT_REGS_R9,
    PT_REGS_R10,
    PT_REGS_R11,
    PT_REGS_R12,
    PT_REGS_R13,
    PT_REGS_R14,
    PT_REGS_R15,
    PT_REGS_RIP,
    PT_REGS_FLAGS,
];
const _: () = assert!(core::mem::size_of::<GeneralRegs>() == 18 * core::mem::size_of::<usize>());

impl RawUserContext {
    /// Copies the canonical registers while guest scheduling is excluded.
    pub(crate) fn snapshot(&self, _guard: &crate::irq::DisabledLocalIrqGuard) -> Self {
        let mut owned = *self;
        // RAX is always canonical in this task-private buffer, including
        // across a suspended syscall. The other words may live in the frame.
        if self.frame != 0 {
            let dst = core::ptr::addr_of_mut!(owned.general).cast::<usize>();
            // SAFETY: the current task owns this carrier frame while IRQs are
            // masked; both layouts contain the eighteen mapped register words.
            unsafe {
                for (index, frame_index) in PT_REGS_INDICES.iter().enumerate().skip(1) {
                    dst.add(index)
                        .write((self.frame as *const usize).add(*frame_index).read());
                }
            }
        }
        owned.frame = 0;
        owned
    }

    /// Makes the task's canonical general registers independent of its carrier.
    pub(crate) fn release_frame(&mut self, guard: &crate::irq::DisabledLocalIrqGuard) {
        if self.frame != 0 {
            *self = self.snapshot(guard);
        }
    }

    /// Installs an independent context in the current carrier's stable frame.
    pub(crate) fn bind_frame(&mut self, frame: usize, guard: &crate::irq::DisabledLocalIrqGuard) {
        if self.frame == frame {
            return;
        }
        assert_ne!(frame, 0);
        self.release_frame(guard);
        self.general.rflags = context::normalize_user_rflags(self.general.rflags);
        let src = core::ptr::addr_of!(self.general).cast::<usize>();
        // SAFETY: IRQ exclusion and the scheduler's task ownership transaction
        // give this current task exclusive access to the published carrier frame.
        unsafe {
            for (index, frame_index) in PT_REGS_INDICES.iter().enumerate() {
                (frame as *mut usize)
                    .add(*frame_index)
                    .write(src.add(index).read());
            }
            (frame as *mut usize).add(PT_REGS_CS).write(USER_CS_VALUE);
            (frame as *mut usize).add(PT_REGS_SS).write(USER_SS_VALUE);
        }
        self.frame = frame;
    }
}
