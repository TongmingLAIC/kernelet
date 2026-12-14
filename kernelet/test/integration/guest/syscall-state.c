// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <signal.h>
#include <sys/prctl.h>
#include <sys/ptrace.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/user.h>
#include <sys/wait.h>

#include "test.h"

static volatile sig_atomic_t ticks;
static volatile sig_atomic_t user_signals;

static void signal_handler(int signo)
{
	if (signo == SIGVTALRM)
		ticks++;
	else if (signo == SIGUSR1)
		user_signals++;
}

static void wait_success(pid_t pid)
{
	int status;

	require_sys(waitpid(pid, &status, 0) == pid, "waitpid");
	expect(WIFEXITED(status) && WEXITSTATUS(status) == 0,
	       "child %d failed with status %#x", pid, status);
}

// Observe a real parent change while repeatedly issuing getppid.
static void test_reparent(void)
{
	int report[2], release[2];
	pid_t reaper = getpid(), observed[2];
	char byte = 0;

	require_sys(prctl(PR_SET_CHILD_SUBREAPER, 1) == 0, "become subreaper");
	require_sys(pipe(report) == 0 && pipe(release) == 0, "reparent pipes");
	pid_t parent = fork();
	require_sys(parent >= 0, "fork intermediate parent");
	if (parent == 0) {
		close(report[0]);
		close(release[1]);
		pid_t child = fork();
		require_sys(child >= 0, "fork orphan");
		if (child == 0) {
			close(release[0]);
			pid_t initial[2] = { getpid(), syscall(SYS_getppid) };
			write_all(report[1], initial, sizeof(initial));
			close(report[1]);
			alarm(5);
			for (;;) {
				long current = syscall(SYS_getppid);

				if (current == reaper)
					break;
				expect(current == initial[1],
				       "unexpected parent %ld", current);
			}
			_exit(0);
		}
		close(report[1]);
		read_all(release[0], &byte, 1);
		close(release[0]);
		_exit(0);
	}
	close(report[1]);
	close(release[0]);
	read_all(report[0], observed, sizeof(observed));
	close(report[0]);
	expect(observed[1] == parent, "initial parent PID mismatch");
	write_all(release[1], &byte, 1);
	close(release[1]);
	wait_success(parent);
	wait_success(observed[0]);
	require_sys(prctl(PR_SET_CHILD_SUBREAPER, 0) == 0, "clear subreaper");
	record(1, "PORT direct reparent passed\n");
}

// A tight getppid loop must still receive user CPU timers and pending signals.
static void test_signals(void)
{
	struct sigaction action = { .sa_handler = signal_handler };
	struct itimerval timer = {
		.it_interval = { .tv_usec = 1000 },
		.it_value = { .tv_usec = 1000 },
	};
	struct itimerval disarmed = { 0 };
	sigset_t mask;
	long parent = syscall(SYS_getppid);

	sigemptyset(&action.sa_mask);
	require_sys(sigaction(SIGVTALRM, &action, NULL) == 0,
		    "virtual timer handler");
	require_sys(sigaction(SIGUSR1, &action, NULL) == 0,
		    "user signal handler");
	require_sys(setitimer(ITIMER_VIRTUAL, &timer, NULL) == 0,
		    "start virtual timer");
	while (ticks < 12)
		expect(syscall(SYS_getppid) == parent,
		       "getppid during virtual timer");
	require_sys(setitimer(ITIMER_VIRTUAL, &disarmed, NULL) == 0,
		    "stop virtual timer");
	sigemptyset(&mask);
	sigaddset(&mask, SIGUSR1);
	require_sys(sigprocmask(SIG_BLOCK, &mask, NULL) == 0, "block signal");
	require_sys(kill(getpid(), SIGUSR1) == 0, "queue blocked signal");
	for (int i = 0; i < 10000; i++)
		expect(syscall(SYS_getppid) == parent,
		       "getppid with blocked signal");
	expect(user_signals == 0, "blocked signal was delivered");
	require_sys(sigprocmask(SIG_UNBLOCK, &mask, NULL) == 0,
		    "unblock signal");
	expect(user_signals == 1, "queued signal was lost");
	record(1, "PORT direct signals passed\n");
}

// Both ptrace syscall stops must remain observable, including return mutation.
static void test_ptrace(void)
{
	const long replacement = 0x23456;
	int status, getppid_stops = 0;
	pid_t child = fork();

	require_sys(child >= 0, "fork traced child");
	if (child == 0) {
		require_sys(ptrace(PTRACE_TRACEME, 0, 0, 0) == 0, "traceme");
		require_sys(kill(getpid(), SIGSTOP) == 0, "trace stop");
		_exit(syscall(SYS_getppid) == replacement ? 0 : 1);
	}
	require_sys(waitpid(child, &status, 0) == child,
		    "wait initial ptrace stop");
	expect(WIFSTOPPED(status) && WSTOPSIG(status) == SIGSTOP,
	       "missing initial ptrace stop: %#x", status);
	require_sys(ptrace(PTRACE_SETOPTIONS, child, 0,
			   PTRACE_O_TRACESYSGOOD) == 0,
		    "set ptrace syscall option");
	for (int stop = 0; stop < 64; stop++) {
		struct user_regs_struct regs;

		require_sys(ptrace(PTRACE_SYSCALL, child, 0, 0) == 0,
			    "resume traced syscall");
		require_sys(waitpid(child, &status, 0) == child,
			    "wait syscall stop");
		if (WIFEXITED(status)) {
			expect(WEXITSTATUS(status) == 0 && getppid_stops == 2,
			       "ptrace exit=%d getppid stops=%d",
			       WEXITSTATUS(status), getppid_stops);
			record(1, "PORT direct ptrace passed\n");
			return;
		}
		expect(WIFSTOPPED(status) &&
			       WSTOPSIG(status) == (SIGTRAP | 0x80),
		       "unexpected ptrace status %#x", status);
		require_sys(ptrace(PTRACE_GETREGS, child, 0, &regs) == 0,
			    "read traced registers");
		if (regs.orig_rax == SYS_getppid) {
			getppid_stops++;
			if (getppid_stops == 2) {
				regs.rax = replacement;
				require_sys(ptrace(PTRACE_SETREGS, child, 0,
						   &regs) == 0,
					    "modify getppid return");
			}
		}
	}
	expect(0, "ptrace did not finish within 64 stops");
}

int main(void)
{
	alarm(15);
	test_reparent();
	test_signals();
	test_ptrace();
	alarm(0);
	record(1, "PORT ordinary syscall semantics passed\n");
	return 0;
}
