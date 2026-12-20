// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <errno.h>
#include <signal.h>
#include <sys/ptrace.h>
#include <sys/syscall.h>
#include <sys/user.h>
#include <sys/wait.h>
#include <unistd.h>

#include "../../common/test.h"
#include "../../common/yama_ptrace_scope.h"

FN_TEST(edit_syscall_at_entry)
{
	SKIP_TEST_IF(read_yama_scope() == YAMA_SCOPE_NO_ATTACH);

	pid_t parent = getpid();
	pid_t pid = TEST_SUCC(fork());
	if (pid == 0) {
		CHECK(ptrace(PTRACE_TRACEME, 0, 0, 0));
		CHECK(kill(getpid(), SIGSTOP));
		CHECK_WITH(syscall(SYS_getpid), _ret == parent);
		CHECK_WITH(syscall(SYS_getpid), _ret == 31337);
		_exit(0);
	}

	int status;
	TEST_RES(waitpid(pid, &status, 0), _ret == pid && WIFSTOPPED(status) &&
						   WSTOPSIG(status) == SIGSTOP);

	for (int i = 0; i < 2; i++) {
		struct user_regs_struct regs;
		TEST_SUCC(ptrace(PTRACE_SYSCALL, pid, 0, 0));
		TEST_RES(waitpid(pid, &status, 0),
			 _ret == pid && WIFSTOPPED(status) &&
				 WSTOPSIG(status) == SIGTRAP);
		TEST_RES(ptrace(PTRACE_GETREGS, pid, 0, &regs),
			 _ret == 0 && regs.orig_rax == SYS_getpid &&
				 (long)regs.rax == -ENOSYS);

		// Redirect the first call. Cancel the second and supply its result.
		if (i == 0) {
			regs.orig_rax = SYS_getppid;
		} else {
			regs.orig_rax = -1UL;
			regs.rax = 31337;
		}
		TEST_SUCC(ptrace(PTRACE_SETREGS, pid, 0, &regs));

		TEST_SUCC(ptrace(PTRACE_SYSCALL, pid, 0, 0));
		TEST_RES(waitpid(pid, &status, 0),
			 _ret == pid && WIFSTOPPED(status) &&
				 WSTOPSIG(status) == SIGTRAP);
		TEST_RES(ptrace(PTRACE_GETREGS, pid, 0, &regs),
			 _ret == 0 &&
				 (long)regs.rax == (i == 0 ? parent : 31337));
	}

	TEST_SUCC(ptrace(PTRACE_CONT, pid, 0, 0));
	TEST_RES(waitpid(pid, &status, 0),
		 _ret == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}
END_TEST()
