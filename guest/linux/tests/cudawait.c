// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
/* Whether a program that waits for the card is told the truth: a kernel that runs for some seconds counts in memory the
 * CPU can read, and once cuCtxSynchronize says it's done, every count has to be there. It waits as programs do that choose
 * nothing, by looking at memory, and asks the driver only after a second of that. So a run on the host and one in a guest
 * differ if the driver's answer there is another. Usage: cudawait [SECONDS]. Build: gcc -std=gnu17 -O2 -o cudawait cudawait.c -ldl */
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static const char ptx[] =
    ".version 8.0\n.target sm_75\n.address_size 64\n"
    ".visible .entry count(.param .u64 a, .param .u32 loops) {\n"
    " .reg .pred %p; .reg .b32 %r<8>; .reg .b64 %d<4>;\n"
    " ld.param.u64 %d1,[a]; ld.param.u32 %r1,[loops];\n"
    " mov.u32 %r2,%ctaid.x; mov.u32 %r3,%ntid.x; mov.u32 %r4,%tid.x; mad.lo.s32 %r5,%r2,%r3,%r4;\n"
    " mul.wide.u32 %d2,%r5,4; add.s64 %d3,%d1,%d2; mov.u32 %r6,0;\n"
    "L: add.s32 %r6,%r6,1; st.global.u32 [%d3],%r6; setp.lt.u32 %p,%r6,%r1; @%p bra L;\n"
    " ret;\n}\n";

enum { COUNTS = 256 * 64 };
typedef int (*F)();
#define LOAD(n) F n = (F)dlsym(h, #n "_v2"); if (!n) { n = (F)dlsym(h, #n); }
#define C(x) do { int r_ = (x); if (r_) { printf("%s = %d\n", #x, r_); return 1; } } while (0)

static double now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

static unsigned wrong(const volatile uint32_t *p, uint32_t want)
{
    unsigned n = 0;
    for (int i = 0; i < COUNTS; i++) n += p[i] != want;
    return n;
}

int main(int argc, char **argv)
{
    double seconds = argc > 1 ? atof(argv[1]) : 3, took = 0;
    void *h = dlopen("libcuda.so.1", RTLD_NOW);
    if (!h) { printf("%s\n", dlerror()); return 1; }
    LOAD(cuInit) LOAD(cuDeviceGet) LOAD(cuCtxCreate) LOAD(cuModuleLoadData) LOAD(cuModuleGetFunction)
    LOAD(cuMemAllocManaged) LOAD(cuLaunchKernel)
    F cuCtxSynchronize = (F)dlsym(h, "cuCtxSynchronize"); /* its _v2 takes a context */
    int dev, failed = 0;
    void *ctx, *mod, *fn;
    uint32_t *p, loops = 1 << 20;

    C(cuInit(0));
    C(cuDeviceGet(&dev, 0));
    C(cuCtxCreate(&ctx, 0, dev));
    C(cuModuleLoadData(&mod, ptx));
    C(cuModuleGetFunction(&fn, mod, "count"));
    C(cuMemAllocManaged(&p, COUNTS * sizeof(*p), 1));
    /* Longer each time, until one takes long enough. */
    while (took < seconds * 0.8 && !failed) {
        void *args[] = { &p, &loops };
        double start;
        unsigned bad;

        memset(p, 0, COUNTS * sizeof(*p));
        start = now();
        C(cuLaunchKernel(fn, COUNTS / 256, 1, 1, 256, 1, 1, 0, NULL, args, NULL));
        C(cuCtxSynchronize());
        took = now() - start;
        bad = wrong(p, loops);
        printf("told it's done after %.3f s: %u of %d counts wrong\n", took, bad, COUNTS);
        if (bad) {
            /* Not before the card is done, as the memory goes with the program. */
            failed = 1;
            while (wrong(p, loops) && now() - start < 60);
            printf("done after %.3f s\n", now() - start);
        }
        double more = seconds / (took + 1e-4);
        if (took < seconds * 0.8) loops *= more > 8 ? 8 : more < 1.5 ? 1.5 : more;
    }
    puts(failed ? "FAIL" : "PASS");
    return failed;
}
