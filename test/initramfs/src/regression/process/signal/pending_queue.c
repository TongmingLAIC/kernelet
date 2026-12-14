// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <signal.h>
#include <sys/syscall.h>
#include <unistd.h>

#include "../../common/test.h"

static volatile sig_atomic_t standard_received;
static volatile sig_atomic_t realtime_received;
static int realtime_signal;
static sigset_t original_mask;
static struct sigaction original_standard_action;
static struct sigaction original_realtime_action;

static void count_signal(int signal)
{
	if (signal == SIGUSR1)
		standard_received++;
	else if (signal == realtime_signal)
		realtime_received++;
}

FN_SETUP(block_signals)
{
	realtime_signal = SIGRTMIN;
	struct sigaction action = { .sa_handler = count_signal };
	CHECK(sigemptyset(&action.sa_mask));
	CHECK(sigaction(SIGUSR1, &action, &original_standard_action));
	CHECK(sigaction(realtime_signal, &action, &original_realtime_action));

	sigset_t blocked;
	CHECK(sigemptyset(&blocked));
	CHECK(sigaddset(&blocked, SIGUSR1));
	CHECK(sigaddset(&blocked, realtime_signal));
	CHECK(sigprocmask(SIG_BLOCK, &blocked, &original_mask));
}
END_SETUP()

FN_TEST(blocked_standard_signals_coalesce)
{
	pid_t pid = getpid();
	TEST_SUCC(kill(pid, SIGUSR1));
	TEST_SUCC(kill(pid, SIGUSR1));
	for (int i = 0; i < 4; i++)
		TEST_RES(syscall(SYS_getpid),
			 _ret == pid && standard_received == 0);

	sigset_t pending;
	TEST_SUCC(sigpending(&pending));
	TEST_RES(sigismember(&pending, SIGUSR1), _ret == 1);
	sigset_t unblocked;
	TEST_SUCC(sigemptyset(&unblocked));
	TEST_SUCC(sigaddset(&unblocked, SIGUSR1));
	TEST_SUCC(sigprocmask(SIG_UNBLOCK, &unblocked, NULL));
	for (int i = 0; i < 4 && standard_received == 0; i++)
		TEST_RES(syscall(SYS_getpid), _ret == pid);
	TEST_RES(sigpending(&pending), _ret == 0 && standard_received == 1);
	TEST_RES(sigismember(&pending, SIGUSR1), _ret == 0);
}
END_TEST()

FN_TEST(realtime_queue_remains_pending_after_one_dequeue)
{
	pid_t pid = getpid();
	for (int i = 0; i < 3; i++)
		TEST_SUCC(kill(pid, realtime_signal));

	sigset_t selected;
	TEST_SUCC(sigemptyset(&selected));
	TEST_SUCC(sigaddset(&selected, realtime_signal));
	siginfo_t info = {};
	struct timespec immediate = {};
	TEST_RES(sigtimedwait(&selected, &info, &immediate),
		 _ret == realtime_signal && info.si_pid == pid);
	sigset_t pending;
	TEST_RES(sigpending(&pending), _ret == 0 && realtime_received == 0);
	TEST_RES(sigismember(&pending, realtime_signal), _ret == 1);

	TEST_SUCC(sigprocmask(SIG_UNBLOCK, &selected, NULL));
	for (int i = 0; i < 4 && realtime_received < 2; i++)
		TEST_RES(syscall(SYS_getpid), _ret == pid);
	TEST_RES(sigpending(&pending), _ret == 0 && realtime_received == 2);
	TEST_RES(sigismember(&pending, realtime_signal), _ret == 0);
}
END_TEST()

FN_SETUP(restore_signals)
{
	CHECK(sigaction(SIGUSR1, &original_standard_action, NULL));
	CHECK(sigaction(realtime_signal, &original_realtime_action, NULL));
	CHECK(sigprocmask(SIG_SETMASK, &original_mask, NULL));
}
END_SETUP()
