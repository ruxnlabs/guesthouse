// SPDX-License-Identifier: MIT
//
// The decoder's job queue (video_queue.h) on the host, over pthreads.

#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

typedef int BOOL;
typedef unsigned UINT, DWORD;
typedef pthread_mutex_t SRWLOCK;
typedef pthread_cond_t CONDITION_VARIABLE;
typedef pthread_t *HANDLE;
#define TRUE 1
#define FALSE 0
#define WINAPI
#define INFINITE 0
#define AcquireSRWLockExclusive pthread_mutex_lock
#define ReleaseSRWLockExclusive pthread_mutex_unlock
#define WakeConditionVariable pthread_cond_signal
#define WakeAllConditionVariable pthread_cond_broadcast
#define SleepConditionVariableSRW(c, l, ms, flags) pthread_cond_wait(c, l)

struct start { DWORD (*run)(void *); void *arg; };

static void *begin(void *arg)
{
	struct start s = *(struct start *)arg;
	free(arg);
	s.run(s.arg);
	return NULL;
}

static HANDLE CreateThread(void *a, int b, DWORD (*run)(void *), void *arg, int c, void *d)
{
	(void)a; (void)b; (void)c; (void)d;
	struct start *s = malloc(sizeof(*s));
	HANDLE t = malloc(sizeof(*t));
	*s = (struct start){ run, arg };
	if (pthread_create(t, NULL, begin, s)) abort();
	return t;
}

static void WaitForSingleObject(HANDLE t, int ms) { (void)ms; pthread_join(*t, NULL); }
static void CloseHandle(HANDLE t) { free(t); }

#include "../../guest/drivers/windows-pvg/ruxnwddm/video_queue.h"

#define CHECK(what) do { if (!(what)) { printf("video-queue: line %d: %s\n", __LINE__, #what); exit(1); } } while (0)

struct job { struct video_job base; int number, result; };

static int ran, fail_at;
static pthread_mutex_t gate = PTHREAD_MUTEX_INITIALIZER;

static BOOL run(void *owner, struct video_job *base)
{
	struct job *job = (struct job *)base;
	CHECK(owner == &ran);
	pthread_mutex_lock(&gate);
	pthread_mutex_unlock(&gate);
	if (job->number % 7 == 0) usleep(30);
	job->result = job->number * 3;
	ran++;
	return job->number != fail_at;
}

static struct job *make(int number)
{
	struct job *job = calloc(1, sizeof(*job));
	job->number = number;
	return job;
}

static void order(BOOL threaded)
{
	struct video_queue q = { .lock = PTHREAD_MUTEX_INITIALIZER, .work = PTHREAD_COND_INITIALIZER,
				 .done = PTHREAD_COND_INITIALIZER };
	int next = 1;
	ran = 0;
	fail_at = -1;
	video_queue_start(&q, &ran, run, threaded);
	CHECK(!video_queue_take(&q, TRUE));
	for (int i = 1; i <= 20000; i++) {
		video_queue_push(&q, &make(i)->base);
		struct job *job;
		while ((job = (struct job *)video_queue_take(&q, q.count >= 8))) {
			CHECK(job->base.ok && job->number == next && job->result == next * 3);
			next++;
			free(job);
		}
		CHECK(q.count < 8);
	}
	for (struct job *job; (job = (struct job *)video_queue_take(&q, TRUE)); free(job)) CHECK(job->number == next++);
	CHECK(next == 20001 && ran == 20000 && !q.count);

	// The third of five fails and takes the two after it along. Once all
	// are back the queue works again.
	fail_at = 3;
	ran = 0;
	if (threaded) pthread_mutex_lock(&gate);
	for (int i = 1; i <= 5; i++) video_queue_push(&q, &make(i)->base);
	if (threaded) {
		CHECK(!video_queue_take(&q, FALSE) && q.count == 5);
		pthread_mutex_unlock(&gate);
	}
	for (int i = 1; i <= 5; i++) {
		struct job *job = (struct job *)video_queue_take(&q, TRUE);
		CHECK(job && job->number == i && job->base.ok == (i < 3));
		free(job);
	}
	CHECK(ran == 3);
	video_queue_push(&q, &make(9)->base);
	struct job *job = (struct job *)video_queue_take(&q, TRUE);
	CHECK(job && job->base.ok);
	free(job);
	video_queue_end(&q);
}

int main(void)
{
	order(FALSE);
	order(TRUE);
	puts("video-queue: ok");
	return 0;
}
