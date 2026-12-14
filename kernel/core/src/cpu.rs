// SPDX-License-Identifier: MPL-2.0

/// A trait that describes the Linux system call convention (ABI) for the user context.
pub(crate) trait LinuxAbi {
    /// Gets the system call number.
    fn syscall_num(&self) -> usize;

    /// Reads the syscall selected after an actual ptrace entry stop.
    /// `orig_ret` preserves the pre-entry return/first-argument register.
    /// A skipped syscall is represented by `None` on architectures using it.
    fn syscall_num_after_ptrace(&self, _orig_ret: Option<usize>) -> Option<usize> {
        Some(self.syscall_num())
    }

    /// Gets the return value of the system call.
    fn syscall_ret(&self) -> usize;

    /// Sets the return value of the system call.
    fn set_syscall_ret(&mut self, ret: usize);

    /// Gets the arguments of the system call.
    fn syscall_args(&self) -> [usize; 6];

    /// Gets one argument without reading arguments unused by the handler.
    fn syscall_arg(&self, index: usize) -> usize {
        self.syscall_args()[index]
    }
}
