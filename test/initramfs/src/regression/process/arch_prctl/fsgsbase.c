// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <errno.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <asm/prctl.h>
#include <cpuid.h>
#include <sys/syscall.h>
#include <unistd.h>

#include "../../common/test.h"

#define CPUID_FSGSBASE (1U << 0)

static unsigned long gs_slots[2];
static sigjmp_buf fsgsbase_probe;
static volatile sig_atomic_t id_signal_seen;

static void fsgsbase_sigill(int signum)
{
	siglongjmp(fsgsbase_probe, 1);
}

static void id_signal_handler(int signum)
{
	id_signal_seen = 1;
}

// Keep stack-writing assembly in leaf helpers, away from caller red-zone locals.
static __attribute__((noinline)) unsigned long read_flags(void)
{
	unsigned long flags;
	asm volatile("pushfq; popq %0" : "=r"(flags));
	return flags;
}

static __attribute__((noinline)) void write_flags(unsigned long flags)
{
	asm volatile("pushq %0; popfq" : : "r"(flags) : "cc", "memory");
}

FN_TEST(preserve_id_flag_across_signal)
{
	const unsigned long id_flag = 1UL << 21;
	struct sigaction old_action;
	struct sigaction action = { .sa_handler = id_signal_handler };
	TEST_SUCC(sigemptyset(&action.sa_mask));
	TEST_SUCC(sigaction(SIGUSR1, &action, &old_action));
	unsigned long original = read_flags();
	unsigned long expected = (original ^ id_flag) & id_flag;

	id_signal_seen = 0;
	write_flags(original ^ id_flag);
	TEST_RES(raise(SIGUSR1), _ret == 0 && id_signal_seen == 1);
	TEST_RES(read_flags(), (_ret & id_flag) == expected);
	write_flags(original);
	TEST_SUCC(sigaction(SIGUSR1, &old_action, NULL));
}
END_TEST()

static int cpu_has_fsgsbase(void)
{
	unsigned int eax;
	unsigned int ebx;
	unsigned int ecx;
	unsigned int edx;

	if (!__get_cpuid_count(7, 0, &eax, &ebx, &ecx, &edx)) {
		return 0;
	}

	if (!(ebx & CPUID_FSGSBASE)) {
		return 0;
	}

	// CPUID reports hardware capability even if the OS disabled FSGSBASE.
	// Probe without changing TLS, and restore the previous signal handler.
	struct sigaction old_action;
	struct sigaction action = { .sa_handler = fsgsbase_sigill };
	CHECK(sigemptyset(&action.sa_mask));
	CHECK(sigaction(SIGILL, &action, &old_action));
	volatile sig_atomic_t enabled = 0;
	if (sigsetjmp(fsgsbase_probe, 1) == 0) {
		asm volatile("rdgsbase %%rax" : : : "rax");
		enabled = 1;
	}
	CHECK(sigaction(SIGILL, &old_action, NULL));
	return enabled;
}

static int arch_get_gs(uintptr_t *gs_base)
{
	return syscall(SYS_arch_prctl, ARCH_GET_GS, gs_base);
}

static int arch_set_gs(uintptr_t gs_base)
{
	return syscall(SYS_arch_prctl, ARCH_SET_GS, gs_base);
}

static uintptr_t read_gsbase(void)
{
	uintptr_t gs_base;

	asm volatile("rdgsbase %0" : "=r"(gs_base) : : "memory");
	return gs_base;
}

static void write_gsbase(uintptr_t gs_base)
{
	asm volatile("wrgsbase %0" : : "r"(gs_base) : "memory");
}

FN_TEST(sync_gsbase_from_cpu)
{
	SKIP_TEST_IF(!cpu_has_fsgsbase());

	uintptr_t got_gs;

	uintptr_t syscall_gs = (uintptr_t)&gs_slots[0];
	TEST_SUCC(arch_set_gs(syscall_gs));
	usleep(100); // Trigger a syscall and context switch.
	TEST_RES(read_gsbase(), _ret == syscall_gs);
	TEST_RES(arch_get_gs(&got_gs), got_gs == syscall_gs);

	uintptr_t fsgsbase_gs = (uintptr_t)&gs_slots[1];
	write_gsbase(fsgsbase_gs);
	usleep(100); // Trigger a syscall and context switch.
	TEST_RES(read_gsbase(), _ret == fsgsbase_gs);
	TEST_RES(arch_get_gs(&got_gs), got_gs == fsgsbase_gs);
}
END_TEST()

// A blocking syscall can move the task away from the carrier whose pt_regs
// held these registers. Callee-saved registers must survive the whole yield.
static int yield_preserves_registers(void)
{
	register unsigned long first asm("r12") = 0x123456789abcdef0UL;
	register unsigned long second asm("r13") = 0x0fedcba987654321UL;
	register long number asm("rax") = SYS_sched_yield;

	asm volatile("syscall"
		     : "+a"(number), "+r"(first), "+r"(second)
		     :
		     : "rcx", "r11", "memory");
	return number == 0 && first == 0x123456789abcdef0UL &&
	       second == 0x0fedcba987654321UL;
}

FN_TEST(sync_gsbase_across_syscalls_and_blocking)
{
	SKIP_TEST_IF(!cpu_has_fsgsbase());
	uintptr_t original = read_gsbase();

	for (int i = 0; i < 32; i++) {
		uintptr_t expected = (uintptr_t)&gs_slots[i % 2];
		uintptr_t observed;

		write_gsbase(expected);
		TEST_SUCC(syscall(SYS_getpid));
		TEST_RES(read_gsbase(), _ret == expected);
		TEST_RES(yield_preserves_registers(), _ret == 1);
		TEST_SUCC(usleep(100));
		TEST_RES(read_gsbase(), _ret == expected);
		TEST_RES(arch_get_gs(&observed), observed == expected);
	}
	write_gsbase(original);
}
END_TEST()
