// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { ROUNDS = 6, CASES = 5, PAGE = 4096 };
static int request[2], ready[2], response[2];

static void check(int success, const char *operation)
{
	if (!success) {
		perror(operation);
		exit(1);
	}
}

static uint64_t now(void)
{
	struct timespec time;
	check(clock_gettime(CLOCK_MONOTONIC, &time) == 0, "clock_gettime");
	return (uint64_t)time.tv_sec * 1000000000 + time.tv_nsec;
}

static void pin(void)
{
	cpu_set_t cpus;
	CPU_ZERO(&cpus);
	CPU_SET(0, &cpus);
	check(sched_setaffinity(0, sizeof(cpus), &cpus) == 0, "pin CPU 0");
}

static void check_access(volatile unsigned char *address, int write_access,
			 int expected_signal)
{
	int status;
	pid_t child = fork();
	check(child >= 0, "fork access probe");
	if (child == 0) {
		if (write_access)
			*address = 79;
		else
			(void)*address;
		_exit(0);
	}
	check(waitpid(child, &status, 0) == child, "wait access probe");
	check(expected_signal ? WIFSIGNALED(status) &&
					WTERMSIG(status) == expected_signal :
				WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "access probe result");
}

static void check_permissions(void)
{
	size_t length = 4 * 1024 * 1024 + PAGE;
	volatile unsigned char *base = mmap(NULL, length + 2 * PAGE,
					    PROT_READ | PROT_WRITE,
					    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	check(base != MAP_FAILED, "permission mapping");
	volatile unsigned char *memory = base + PAGE;
	memory[0] = 17;
	memory[length - PAGE] = 29;
	check(mprotect((void *)memory, length, PROT_NONE) == 0, "deny access");
	check_access(memory, 0, SIGSEGV);
	check_access(memory + length - PAGE, 0, SIGSEGV);
	check(mprotect((void *)memory, length, PROT_READ) == 0, "allow reads");
	check(memory[0] == 17 && memory[length - PAGE] == 29 &&
		      memory[2 * 1024 * 1024] == 0,
	      "sparse contents after protection");
	check_access(memory, 1, SIGSEGV);
	check_access(memory + length - PAGE, 1, SIGSEGV);
	// Pages outside the requested range must remain writable.
	base[0] = 31;
	base[length + PAGE] = 37;
	check(mprotect((void *)memory, length, PROT_READ | PROT_WRITE) == 0,
	      "restore writes");
	check_access(memory, 1, 0);
	check(memory[0] == 17, "private child write changed parent");
	memory[0] = 41;
	memory[length - PAGE] = 43;
	check(base[0] == 31 && base[length + PAGE] == 37,
	      "outside range contents");
	check(munmap((void *)base, length + 2 * PAGE) == 0, "unmap probes");
	puts("RESP-PERMISSIONS PASS none/read/write sparse edges private-COW");
}

static void *observer(void *unused)
{
	(void)unused;
	pin();
	// Warm the clock, pipe and timer paths before any measured protection.
	(void)now();
	for (int sample = 0; sample < CASES * ROUNDS; sample++) {
		char token;
		uint64_t due, awake;
		struct timespec deadline;
		check(read(request[0], &token, 1) == 1, "observer request");
		check(sched_getcpu() == 0, "observer CPU before sleep");
		due = now() + 1000000;
		deadline.tv_sec = due / 1000000000;
		deadline.tv_nsec = due % 1000000000;
		check(write(ready[1], &due, sizeof(due)) == sizeof(due),
		      "observer ready");
		int result;
		do {
			result = clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME,
						 &deadline, NULL);
		} while (result == EINTR);
		check(result == 0, "observer sleep");
		awake = now();
		check(sched_getcpu() == 0, "observer CPU after sleep");
		check(write(response[1], &awake, sizeof(awake)) ==
			      sizeof(awake),
		      "observer response");
	}
	return NULL;
}

static void *run(void *unused)
{
	const unsigned sizes[] = { 0, 4, 64, 256, 1048576 };
	pthread_t thread;
	(void)unused;
	pin();
	check(sched_getcpu() == 0, "worker CPU");
	check_permissions();
	check(pipe(request) == 0 && pipe(ready) == 0 && pipe(response) == 0,
	      "pipes");
	check(pthread_create(&thread, NULL, observer, NULL) == 0,
	      "pthread_create");
	puts("RESP-BEGIN version=2 rounds=6 warmups=1 guest_cpu=0");
	for (unsigned item = 0; item < CASES; item++) {
		size_t length = (size_t)sizes[item] * 1024 * 1024;
		int sparse = sizes[item] == 1048576;
		size_t pages = sparse ? 3 : length / PAGE;
		size_t sparse_offsets[] = { 0, length / 2, length - PAGE };
		volatile unsigned char *memory = NULL;
		if (length) {
			memory = mmap(NULL, length, PROT_READ | PROT_WRITE,
				      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
			check(memory != MAP_FAILED, "mmap");
		}
		for (int round = 0; round < ROUNDS; round++) {
			uint64_t due, awake, start, end;
			// Fault and dirty every page outside the measurement interval.
			for (size_t page = 0; page < pages; page++) {
				size_t offset = sparse ? sparse_offsets[page] :
							 page * PAGE;
				memory[offset] =
					(unsigned char)(offset / PAGE + round);
			}
			check(write(request[1], "x", 1) == 1, "request");
			check(read(ready[0], &due, sizeof(due)) == sizeof(due),
			      "ready");
			start = now();
			if (length)
				check(mprotect((void *)memory, length,
					       PROT_READ) == 0,
				      "mprotect read");
			end = now();
			check(read(response[0], &awake, sizeof(awake)) ==
				      sizeof(awake),
			      "response");
			check(awake >= due, "timer returned early");
			printf("RESP size_mib=%u round=%d start_ns=%lu end_ns=%lu "
			       "due_ns=%lu awake_ns=%lu cpu=%d\n",
			       sizes[item], round, start, end, due, awake,
			       sched_getcpu());
			for (size_t page = 0; page < pages; page++) {
				size_t offset = sparse ? sparse_offsets[page] :
							 page * PAGE;
				check(memory[offset] ==
					      (unsigned char)(offset / PAGE +
							      round),
				      "mapping contents");
			}
			if (length)
				check(mprotect((void *)memory, length,
					       PROT_READ | PROT_WRITE) == 0,
				      "mprotect write");
		}
		if (length)
			check(munmap((void *)memory, length) == 0, "munmap");
	}
	check(pthread_join(thread, NULL) == 0, "pthread_join");
	puts("RESP-END");
	return NULL;
}

int main(int argc, char **argv)
{
	pthread_t worker;
	if (argc == 2 && !strcmp(argv[1], "--help")) {
		puts("Usage: mprotect: compare total protection time and same-CPU "
		     "1 ms timer lateness; round 0 is warmup");
		return 0;
	}
	check(argc == 1, "arguments");
	alarm(180);
	// Use a single-CPU guest: Asterinas neither migrates running threads
	// after an affinity change nor inherits affinity when cloning them.
	pin();
	check(pthread_create(&worker, NULL, run, NULL) == 0, "create worker");
	check(pthread_join(worker, NULL) == 0, "join worker");
	return 0;
}
