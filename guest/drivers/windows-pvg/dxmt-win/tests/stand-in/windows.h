// SPDX-License-Identifier: MIT
// As much of Windows as winemetal's own sources need, on another system. Only
// for tests/lock-wait.sh. Time runs stand_in_scale times as fast.
#ifndef STAND_IN_WINDOWS_H
#define STAND_IN_WINDOWS_H

#include <pthread.h>
#include <sched.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

typedef int BOOL;
typedef int32_t LONG, HRESULT;
typedef uint32_t DWORD, ULONG, UINT;
typedef int64_t LONGLONG;
typedef uint64_t ULONG64;
typedef uintptr_t ULONG_PTR;
typedef void *HANDLE, *LPVOID, *HMODULE, *HINSTANCE;
typedef union { int64_t QuadPart; } LARGE_INTEGER;
typedef struct { DWORD LowPart; LONG HighPart; } LUID;
typedef struct { DWORD dwLength; uint64_t ullAvailPhys; } MEMORYSTATUSEX;
#define TRUE 1
#define FALSE 0
#define WINAPI
#define MAX_PATH 260
#define INVALID_HANDLE_VALUE ((HANDLE)-1)
#define FILE_APPEND_DATA 0
#define FILE_SHARE_READ 0
#define OPEN_ALWAYS 0
#define FILE_ATTRIBUTE_NORMAL 0
#define __declspec(x)
#define CONTAINING_RECORD(p, type, field) ((type *)((char *)(p) - offsetof(type, field)))

#define InterlockedExchange(p, v) __atomic_exchange_n(p, v, __ATOMIC_SEQ_CST)
#define InterlockedIncrement(p) __atomic_add_fetch(p, 1, __ATOMIC_SEQ_CST)
#define InterlockedDecrement(p) __atomic_sub_fetch(p, 1, __ATOMIC_SEQ_CST)
static inline LONG InterlockedCompareExchange(volatile LONG *p, LONG v, LONG old)
{
	__atomic_compare_exchange_n(p, &old, v, false, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
	return old;
}

typedef struct { pthread_mutex_t m; _Atomic(pthread_t) owner; LONG RecursionCount; } CRITICAL_SECTION;
static inline void InitializeCriticalSection(CRITICAL_SECTION *c)
{
	pthread_mutexattr_t a;

	pthread_mutexattr_init(&a);
	pthread_mutexattr_settype(&a, PTHREAD_MUTEX_RECURSIVE);
	pthread_mutex_init(&c->m, &a);
	c->RecursionCount = 0;
}
static inline void DeleteCriticalSection(CRITICAL_SECTION *c) { pthread_mutex_destroy(&c->m); }
static inline void EnterCriticalSection(CRITICAL_SECTION *c) { pthread_mutex_lock(&c->m); c->owner = pthread_self(); c->RecursionCount++; }
static inline void LeaveCriticalSection(CRITICAL_SECTION *c)
{
	if (c->owner != pthread_self() || c->RecursionCount < 1)
		abort();	// another thread's
	if (!--c->RecursionCount)
		c->owner = NULL;
	pthread_mutex_unlock(&c->m);
}

extern _Atomic unsigned stand_in_scale;
// This much longer lasts a short look, for a slow test. Defined here, so that
// another stand-in for the Mac need not know of it.
__attribute__((weak)) _Atomic unsigned stand_in_patience = 1;
typedef pthread_rwlock_t SRWLOCK;
#define SRWLOCK_INIT PTHREAD_RWLOCK_INITIALIZER
#define AcquireSRWLockExclusive(l) ((void)pthread_rwlock_wrlock(l))
#define TryAcquireSRWLockExclusive(l) (!pthread_rwlock_trywrlock(l))
#define ReleaseSRWLockExclusive(l) ((void)pthread_rwlock_unlock(l))
#define AcquireSRWLockShared(l) ((void)pthread_rwlock_rdlock(l))
#define ReleaseSRWLockShared(l) ((void)pthread_rwlock_unlock(l))

uint64_t GetTickCount64(void);
void Sleep(DWORD ms);
BOOL SetEvent(HANDLE h);
#define YieldProcessor() sched_yield()
static inline DWORD GetEnvironmentVariableA(const char *name, char *out, DWORD size)
{
	const char *v = getenv(name);

	if (!v || strlen(v) >= size)
		return 0;
	strcpy(out, v);
	return (DWORD)strlen(v);
}
static inline BOOL GlobalMemoryStatusEx(MEMORYSTATUSEX *m) { m->ullAvailPhys = 8ull << 30; return TRUE; }
static inline BOOL QueryPerformanceCounter(LARGE_INTEGER *v)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	v->QuadPart = (t.tv_sec * 1000000000ll + t.tv_nsec) / stand_in_patience;
	return TRUE;
}
static inline BOOL QueryPerformanceFrequency(LARGE_INTEGER *v) { v->QuadPart = 1000000000; return TRUE; }

#endif
