// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <pthread.h>
#include <stdint.h>
#include <sys/syscall.h>

#include "test.h"

// Linux x86 UAPI values; the fixture's musl sysroot lacks `asm/prctl.h`.
#define ARCH_SET_GS 0x1001
#define ARCH_GET_GS 0x1004
#define RFLAGS_ID (UINT64_C(1) << 21)

enum { THREADS = 4, ROUNDS = 2000 };

static _Thread_local volatile uint64_t tls_marker;
static pthread_barrier_t ready;

// Read flags without using storage in the compiler's red zone.
static uint64_t read_flags(void)
{
	uint64_t flags;

	__asm__ volatile("leaq -128(%%rsp), %%rsp; pushfq; popq %0; "
			 "leaq 128(%%rsp), %%rsp"
			 : "=r"(flags)
			 :
			 : "memory");
	return flags;
}

// Restore the caller's original flags after checking user-controlled ID.
static void write_flags(uint64_t flags)
{
	__asm__ volatile("leaq -128(%%rsp), %%rsp; pushq %0; popfq; "
			 "leaq 128(%%rsp), %%rsp"
			 :
			 : "r"(flags)
			 : "memory", "cc");
}

// Check user TLS and an XMM register across guest scheduling and host entry.
static void *check_thread(void *argument)
{
	uint64_t identity = (uintptr_t)argument;
	uint64_t pattern = UINT64_C(0x3ff1234567890000) | identity;
	uint64_t gs_marker = UINT64_C(0x7ab1000000000000) | identity;
	uint64_t saved_flags = read_flags();
	unsigned long saved_gs;
	pthread_t self = pthread_self();
	int result;

	tls_marker = identity;
	result = pthread_barrier_wait(&ready);
	expect(result == 0 || result == PTHREAD_BARRIER_SERIAL_THREAD,
	       "thread barrier failed: %d", result);
	expect(syscall(SYS_arch_prctl, ARCH_GET_GS, &saved_gs) == 0,
	       "read original GS base");
	expect(syscall(SYS_arch_prctl, ARCH_SET_GS, &gs_marker) == 0,
	       "install thread GS base");
	for (int round = 0; round < ROUNDS; round++) {
		uint64_t observed, observed_gs, observed_flags;
		uint64_t wanted_flags =
			(saved_flags & ~RFLAGS_ID) |
			(((round + identity) & 1) ? RFLAGS_ID : 0);
		for (int direct = 0; direct < 2; direct++) {
			long number = direct ? SYS_getppid : SYS_sched_yield;
			long call = number;

			// Keep the XMM value live across the actual syscall instruction.
			// A C function call could legitimately clobber this register.
			__asm__ volatile(
				"leaq -128(%%rsp), %%rsp\n\t"
				"pushq %[flags]; popfq\n\t"
				"movq %[pattern], %%xmm0\n\t"
				"syscall\n\t"
				"pushfq; popq %[observed_flags]\n\t"
				"leaq 128(%%rsp), %%rsp\n\t"
				"movq %%xmm0, %[observed]\n\t"
				"movq %%gs:0, %[observed_gs]"
				: "+a"(call), [observed] "=r"(observed),
				  [observed_gs] "=r"(observed_gs),
				  [observed_flags] "=r"(observed_flags)
				: [pattern] "r"(pattern), [flags] "r"(
								  wanted_flags)
				: "rcx", "r11", "xmm0", "memory", "cc");
			expect(number == SYS_sched_yield ? call == 0 : call > 0,
			       "syscall %ld returned %ld", number, call);
			expect((observed_flags & RFLAGS_ID) ==
				       (wanted_flags & RFLAGS_ID),
			       "thread %lu lost RFLAGS.ID at round %d",
			       identity, round);
			expect(observed == pattern && observed_gs == gs_marker,
			       "thread %lu lost XMM/GS across syscall %ld",
			       identity, number);
		}

		if (round < 2) {
			unsigned int maximum, ebx, ecx, edx;

			__asm__ volatile("cpuid"
					 : "=a"(maximum), "=b"(ebx), "=c"(ecx),
					   "=d"(edx)
					 : "0"(0));
			expect(maximum >= 1 && (ebx | ecx | edx),
			       "CPUID unavailable with ID=%d",
			       !!(wanted_flags & RFLAGS_ID));
			expect(syscall(SYS_getppid) > 0, "getppid failed");
			expect((read_flags() & RFLAGS_ID) ==
				       (wanted_flags & RFLAGS_ID),
			       "getppid changed RFLAGS.ID");
		}
		expect(observed == pattern,
		       "thread %lu lost XMM state at round %d", identity,
		       round);
		expect(observed_gs == gs_marker,
		       "thread %lu lost GS state at round %d", identity, round);
		expect(tls_marker == identity &&
			       pthread_equal(pthread_self(), self),
		       "thread %lu lost TLS at round %d", identity, round);
	}
	write_flags(saved_flags);
	expect(syscall(SYS_arch_prctl, ARCH_SET_GS, saved_gs) == 0,
	       "restore original GS base");
	return NULL;
}

int main(void)
{
	pthread_t threads[THREADS];

	expect(!(read_flags() & RFLAGS_ID),
	       "exec starts with forced RFLAGS.ID");
	alarm(30);
	expect(pthread_barrier_init(&ready, NULL, THREADS) == 0,
	       "initialize thread barrier");
	for (uintptr_t index = 0; index < THREADS; index++) {
		int result = pthread_create(&threads[index], NULL, check_thread,
					    (void *)(index + 1));
		expect(result == 0, "pthread_create failed: %d", result);
	}
	for (int index = 0; index < THREADS; index++)
		expect(pthread_join(threads[index], NULL) == 0, "join worker");
	expect(pthread_barrier_destroy(&ready) == 0, "destroy thread barrier");
	record(1, "PORT TLS and XMM state passed: %d threads, %d yields each\n",
	       THREADS, ROUNDS);
	record(1, "PORT GS base state passed: %d threads, %d yields each\n",
	       THREADS, ROUNDS);
	record(1,
	       "PORT RFLAGS ID state passed: default zero, toggles, CPUID, getppid, yields\n");
	return 0;
}
