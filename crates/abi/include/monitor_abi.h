/* SPDX-License-Identifier: GPL-2.0-or-later OR LGPL-3.0-or-later */
/*
 * What the monitor and the program that starts its virtual machine share. The
 * same as crates/abi/src/lib.rs, whose comments say what each field means; a
 * test there compares the two.
 */
#ifndef MONITOR_ABI_H
#define MONITOR_ABI_H

#include <assert.h>
#include <stddef.h>
#include <stdint.h>

#define MONITOR_MAGIC 0x00726f74696e6f6dULL
#define MONITOR_VERSION 8
#define MONITOR_LOW_END 0xfec00000ULL
#define MONITOR_VECTOR 0xe0
#define MONITOR_PORT 0x5e00
#define MONITOR_MAX_CPUS 64
#define MONITOR_ALIVE_STEP 64
#define MONITOR_STATE_LEN 0x40000
/* In MonitorBoot.wide. Every start and reset begins with MONITOR_MAY_WIDEN, if the VMM knows the call "wider". */
#define MONITOR_WIDE 1
#define MONITOR_MAY_WIDEN 2
#define MONITOR_WIDE_SECOND 3
/* In own_cpus of the image: KVM's leaves of CPUID may be at 0x40000100. */
#define MONITOR_FINDS_KVM 0x100
/* There as well: it knows looks_only of the boot's. */
#define MONITOR_LOOKS 0x200
/* There as well: it knows cpu_numbers of the boot's. One without this numbers by 16, whatever stands there, and says nothing. */
#define MONITOR_NUMBERS_CPUS 0x400
/* There as well: it knows midr of the boot's. One without this shows its own number, whatever stands there. */
#define MONITOR_NAMES_CPU 0x1000
/* What cpu_numbers may be: vCPU 16 is 0x100 in MPIDR_EL1, or 0x10. */
#define MONITOR_CPUS_BY_16 0
#define MONITOR_CPUS_IN_A_ROW 1
/* There as well: it needs no TSC deadline timer, if the boot has apic_hz. */
#define MONITOR_COUNTS 0x2000
/* There as well: it knows clocks_apart of the boot's. With one without this a host that needs it is refused. */
#define MONITOR_CLOCKS_APART 0x4000
/*
 * There as well, from this bit on: how many MiB before the end of the boot's cache the kernel's translated code begins, rounded down to
 * 2 MiB, if the cache is eight times as long. 0 in a monitor from before that.
 */
#define MONITOR_KERNELS_CODE 16

/*
 * What the monitor asks for of its CPU at the start, and ends without, as cpuid says it in subleaf 0: name, leaf, register, bit.
 * The timer of apic_hz isn't in it: KVM says apart that it makes one for every CPU.
 */
#define MONITOR_NEEDS(NEED) \
    NEED("time-stamp counter of a constant rate", 0x80000007, edx, 8) \
    NEED("x2APIC", 0x1, ecx, 21) \
    NEED("XSAVE", 0x1, ecx, 26) \
    NEED("CMPXCHG16B", 0x1, ecx, 13) \
    NEED("SSE4.2", 0x1, ecx, 20) \
    NEED("POPCNT", 0x1, ecx, 23) \
    NEED("PCLMULQDQ", 0x1, ecx, 1) \
    NEED("AES", 0x1, ecx, 25) \
    NEED("FMA", 0x1, ecx, 12) \
    NEED("F16C", 0x1, ecx, 29) \
    NEED("MOVBE", 0x1, ecx, 22) \
    NEED("LZCNT", 0x80000001, ecx, 5) \
    NEED("AVX2", 0x7, ebx, 5) \
    NEED("BMI1", 0x7, ebx, 3) \
    NEED("BMI2", 0x7, ebx, 8) \
    NEED("FSGSBASE", 0x7, ebx, 0) \
    NEED("SMEP", 0x7, ebx, 7) \
    NEED("SMAP", 0x7, ebx, 20) \
    NEED("NX", 0x80000001, edx, 20) \
    NEED("SYSCALL", 0x80000001, edx, 11)

typedef struct MonitorImageHeader {
    uint8_t jump[8];
    uint64_t magic;
    uint32_t version;
    /* In the lowest byte how many vCPUs of its own it asks for: none. And MONITOR_FINDS_KVM, MONITOR_LOOKS, MONITOR_NUMBERS_CPUS,
     * MONITOR_COUNTS, MONITOR_NAMES_CPU and MONITOR_CLOCKS_APART, and a number from bit MONITOR_KERNELS_CODE on. */
    uint32_t own_cpus;
    uint64_t memory;
} MonitorImageHeader;

typedef struct MonitorSpan {
    uint64_t at;
    uint64_t len;
} MonitorSpan;

typedef struct MonitorEngineKey {
    uint32_t name;
    uint32_t bits;
    uint8_t key[32];
} MonitorEngineKey;

typedef struct MonitorEngine {
    uint64_t at;
    uint32_t spi;
    uint32_t keys;
    MonitorEngineKey key[4];
} MonitorEngine;

typedef struct MonitorBoot {
    uint64_t magic;
    uint32_t version;
    uint32_t cpus;
    MonitorSpan image;
    MonitorSpan heap;
    MonitorSpan cache;
    MonitorSpan shared;
    MonitorSpan ram;
    uint64_t low_base;
    uint64_t arm_entry;
    uint64_t arm_x0;
    uint64_t counter_hz;
    uint64_t tsc_hz;
    uint32_t pa_bits;
    uint32_t spis;
    uint64_t gicd;
    uint64_t gicr;
    uint64_t store_len;
    /* Not 0: only look whether the machine can go on from `state`, and make the call "fits" or "no state". */
    uint32_t looks_only;
    /* MONITOR_CPUS_BY_16 or MONITOR_CPUS_IN_A_ROW: how the guest numbers its vCPUs. */
    uint32_t cpu_numbers;
    MonitorSpan firmware;
    MonitorEngine engine;
    MonitorSpan state;
    /* 0, or 1 for a vCPU beside those of the guest, number `cpus`. The monitor does without. */
    uint32_t own_cpus;
    /* Not 0 where the CPU leaves the machine for mwait and mwaitx: KVM did not take KVM_X86_DISABLE_EXITS_MWAIT. */
    uint32_t mwait_leaves;
    /* MONITOR_WIDE, MONITOR_WIDE_SECOND, MONITOR_MAY_WIDEN, or 0. */
    uint32_t wide;
    /* What MIDR_EL1 reads, or 0 for the monitor's own number. A machine that goes on from `state` keeps the one that it has shown. */
    uint32_t midr;
    /* The rate at which the timer of the vCPUs' APICs counts, undivided: for a CPU without a TSC deadline timer. 0: not told. */
    uint64_t apic_hz;
    /* Not 0: the vCPUs' time-stamp counters may differ by milliseconds, as where the host's Linux keeps time by something else. */
    uint32_t clocks_apart;
} MonitorBoot;

#define MONITOR_LOG_LEN (16384 - 496)

typedef struct MonitorShared {
    uint64_t level[16];
    uint64_t raised[16];
    uint32_t irq_cpu;
    uint32_t park;
    uint64_t registers_at;
    uint64_t registers_size;
    uint64_t save_at;
    uint64_t save_len;
    uint64_t saved;
    uint64_t plain[8][2];
    uint64_t plain_changes;
    uint64_t log_end;
    uint8_t log[MONITOR_LOG_LEN];
    uint64_t given;
    uint64_t reads_at;
    uint64_t alive_at;
    uint64_t reserved;
    uint64_t state_at;
    uint64_t state_len;
} MonitorShared;

#define MONITOR_ITEMS 64

typedef struct MonitorItem {
    uint32_t what;
    uint32_t done;
    uint64_t at;
    uint64_t to;
    uint64_t len;
} MonitorItem;

enum MonitorDo {
    MONITOR_DO_WRITE = 1,
    MONITOR_DO_GIVE_BACK = 2,
    MONITOR_DO_READ_AHEAD = 3,
    MONITOR_DO_READ = 4,
};

typedef struct MonitorRegisters {
    uint64_t x[31];
    uint64_t sp_el0;
    uint64_t sp_el1;
    uint64_t pc;
    uint64_t pstate;
    uint32_t fpcr;
    uint32_t fpsr;
    uint64_t v[32][2];
    uint64_t tpidr_el0;
    uint64_t tpidrro_el0;
    uint64_t tpidr_el1;
    uint64_t sctlr;
    uint64_t tcr;
    uint64_t ttbr0;
    uint64_t ttbr1;
    uint64_t mair;
    uint64_t cpacr;
    uint64_t vbar;
    uint64_t esr;
    uint64_t far;
    uint64_t elr;
    uint64_t spsr;
    uint64_t par;
    uint64_t contextidr;
    uint32_t on;
    uint32_t parked;
} MonitorRegisters;

enum MonitorCall {
    MONITOR_CALL_OFF = 1,
    MONITOR_CALL_RESET = 2,
    MONITOR_CALL_CRASH = 3,
    MONITOR_CALL_LOG = 4,
    MONITOR_CALL_PARKED = 5,
    MONITOR_CALL_READY = 6,
    MONITOR_CALL_SAVE = 7,
    MONITOR_CALL_NO_STATE = 8,
    MONITOR_CALL_REFUSED = 9,
    /* place << 8 | count << 16 | this */
    MONITOR_CALL_READ = 10,
    MONITOR_CALL_FITS = 11,
    /* Park all, then go on from the state in a new monitor with MONITOR_WIDE, or with MONITOR_WIDE_SECOND if this one had MONITOR_WIDE. It returns at once. */
    MONITOR_CALL_WIDER = 12,
};

static_assert(sizeof(MonitorImageHeader) == 32, "MonitorImageHeader");
static_assert(sizeof(MonitorBoot) == 416, "MonitorBoot");
static_assert(offsetof(MonitorBoot, image) == 16, "image");
static_assert(offsetof(MonitorBoot, shared) == 64, "shared");
static_assert(offsetof(MonitorBoot, low_base) == 96, "low_base");
static_assert(offsetof(MonitorBoot, tsc_hz) == 128, "tsc_hz");
static_assert(offsetof(MonitorBoot, gicr) == 152, "gicr");
static_assert(offsetof(MonitorBoot, store_len) == 160, "store_len");
static_assert(offsetof(MonitorBoot, looks_only) == 168, "looks_only");
static_assert(offsetof(MonitorBoot, engine) == 192, "engine");
static_assert(offsetof(MonitorBoot, state) == 368, "state");
static_assert(offsetof(MonitorBoot, own_cpus) == 384, "own_cpus");
static_assert(offsetof(MonitorBoot, mwait_leaves) == 388, "mwait_leaves");
static_assert(offsetof(MonitorBoot, wide) == 392, "wide");
static_assert(offsetof(MonitorBoot, apic_hz) == 400, "apic_hz");
static_assert(offsetof(MonitorBoot, midr) == 396, "midr");
static_assert(offsetof(MonitorBoot, clocks_apart) == 408, "clocks_apart");
static_assert(sizeof(MonitorEngineKey) == 40, "MonitorEngineKey");
static_assert(offsetof(MonitorEngine, key) == 16, "key");
static_assert(sizeof(MonitorShared) == 16384, "MonitorShared");
static_assert(offsetof(MonitorShared, irq_cpu) == 256, "irq_cpu");
static_assert(offsetof(MonitorShared, registers_at) == 264, "registers_at");
static_assert(offsetof(MonitorShared, save_at) == 280, "save_at");
static_assert(offsetof(MonitorShared, plain) == 304, "plain");
static_assert(offsetof(MonitorShared, log) == 448, "log");
static_assert(offsetof(MonitorShared, given) == 16336, "given");
static_assert(offsetof(MonitorShared, reads_at) == 16344, "reads_at");
static_assert(offsetof(MonitorShared, alive_at) == 16352, "alive_at");
static_assert(offsetof(MonitorShared, state_at) == 16368, "state_at");
static_assert(sizeof(MonitorItem) == 32, "MonitorItem");
static_assert(offsetof(MonitorItem, done) == 4, "done");
static_assert(offsetof(MonitorItem, at) == 8, "at");
static_assert(offsetof(MonitorItem, to) == 16, "to");
static_assert(offsetof(MonitorItem, len) == 24, "len");
static_assert(sizeof(MonitorRegisters) == 936, "MonitorRegisters");
static_assert(offsetof(MonitorRegisters, sp_el0) == 248, "sp_el0");
static_assert(offsetof(MonitorRegisters, fpcr) == 280, "fpcr");
static_assert(offsetof(MonitorRegisters, v) == 288, "v");
static_assert(offsetof(MonitorRegisters, sctlr) == 824, "sctlr");
static_assert(offsetof(MonitorRegisters, on) == 928, "on");
static_assert(offsetof(MonitorRegisters, parked) == 932, "parked");

#endif
