# vOSTD task/preempt

Processor-local preemption state and guards defer scheduling while a task holds a critical section.

ABI 65551 stores `!need_preempt` in bit 0 and increments depth by two. Bits 1..30 hold up to 1,073,741,823 completed guards; bit 31 remains part of the nonzero depth while an excessive acquisition rolls back. `add` followed by `js` replaces a separate precheck load, mask and comparison. Request-bit updates never change depth, and rollback subtracts only the failed increment before panicking. A caught panic therefore retains the existing guards without a phantom acquisition.

No constructor returns successfully while the sign bit is set. Ordinary upcalls cannot nest on their task IRQ stack, maintenance upcalls cannot nest while active, and Linux IRQ/NMI handlers do not acquire guest guards. These entry restrictions bound simultaneous rejected increments far below the overflow reserve; this argument must be reconsidered if nested guest entry is introduced. The isolated depth test checks both request states and a nested rejected constructor before outer rollback; it is not a real interrupt injection.
