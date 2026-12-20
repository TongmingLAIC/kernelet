// SPDX-License-Identifier: GPL-2.0
#include <linux/kbuild.h>

#include "kernelet.h"

#define REC_OFFSET(name, member)                             \
	DEFINE(KLET_REC_##name,                              \
	       (long)offsetof(struct klet_carrier, member) - \
		       (long)offsetof(struct klet_carrier, vrec))

int main(void)
{
	REC_OFFSET(SLICE_DEADLINE, slice_deadline_ns);
	REC_OFFSET(CTX, ctx);
	REC_OFFSET(STATE, state);
	REC_OFFSET(CORO_SP, coro_sp);
	REC_OFFSET(LINUX_SP, linux_sp);
	REC_OFFSET(PENDING, vrec.pending);
	DEFINE(KLET_STATE_USER, KLET_USER);
	DEFINE(KLET_STATE_RUNNING, KLET_RUNNING);
	DEFINE(KLET_PENDING_EVENT, KLET_RUN_KERNEL_EVENT);
	return 0;
}
