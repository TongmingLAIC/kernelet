// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE

#include <limits.h>
#include <sys/syscall.h>
#include <unistd.h>

#include "../common/test.h"

FN_TEST(unknown_syscalls_return_enosys)
{
	TEST_ERRNO(syscall(-1L), ENOSYS);
	TEST_ERRNO(syscall(LONG_MAX), ENOSYS);
	TEST_ERRNO(syscall(1000000L), ENOSYS);

	// The x86-64 ABI retains this unused number inside its syscall range.
#ifdef SYS_tuxcall
	TEST_ERRNO(syscall(SYS_tuxcall), ENOSYS);
#endif
}
END_TEST()
