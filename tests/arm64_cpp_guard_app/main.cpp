// Guest-side ABI test for Itanium/libc++ function-local static guard
// primitives on iOS ARM64. Compiled with the real iOS ARM64 SDK and
// -nostdlib++, so `___cxa_guard_acquire`, `___cxa_guard_release` and
// `___cxa_guard_abort` are imported and resolved through the experimental
// ARM64 dyld/HLE path instead of the host's C++ runtime.
//
// The test covers:
// - a compiler-emitted function-local static initialized exactly once;
// - acquire -> in-progress, release -> initialized, subsequent acquire -> 0;
// - acquire -> abort -> in-progress cleared, retry acquires again;
// - independent guard objects and preservation of adjacent guest memory.

#include <stddef.h>
#include <stdint.h>

extern "C" int __cxa_guard_acquire(uint64_t *);
extern "C" void __cxa_guard_release(uint64_t *);
extern "C" void __cxa_guard_abort(uint64_t *);

static volatile int init_calls = 0;
static volatile int seed = 41;

static int compute_value() {
    ++init_calls;
    return seed + 1;
}

static int once_value() {
    static int value = compute_value();
    return value;
}

int main() {
    // Compiler-emitted guard path: the dynamic initializer must run once.
    if (once_value() != 42) return 10;
    if (init_calls != 1) return 11;
    if (once_value() != 42) return 12;
    if (init_calls != 1) return 13;

    // Direct state-machine checks. Keep 0xA5 canaries on both sides of the
    // 8-byte guard object; guard primitives must not touch them.
    alignas(8) unsigned char arena[24];
    for (size_t i = 0; i < sizeof(arena); ++i) arena[i] = 0xa5;
    uint64_t *guard = reinterpret_cast<uint64_t *>(arena + 8);
    *guard = 0;

    if (__cxa_guard_acquire(guard) != 1) return 20;
    if (arena[8] != 0x02) return 21;
    if (arena[7] != 0xa5 || arena[16] != 0xa5) return 22;
    __cxa_guard_abort(guard);
    if (arena[8] != 0x00) return 23;
    if (arena[7] != 0xa5 || arena[16] != 0xa5) return 24;

    if (__cxa_guard_acquire(guard) != 1) return 25;
    if ((arena[8] & 0x02) == 0) return 26;
    __cxa_guard_release(guard);
    if (arena[8] != 0x01) return 27;
    if (__cxa_guard_acquire(guard) != 0) return 28;
    if (arena[8] != 0x01) return 29;
    if (arena[7] != 0xa5 || arena[16] != 0xa5) return 30;

    // A second guard object is independent of the first.
    uint64_t guard2 = 0;
    if (__cxa_guard_acquire(&guard2) != 1) return 31;
    if ((guard2 & 0xff) != 0x02) return 32;
    __cxa_guard_release(&guard2);
    if (guard2 != 1) return 33;

    // A pre-initialized guard is reported as already done without writes.
    uint64_t guard3 = 1;
    if (__cxa_guard_acquire(&guard3) != 0) return 34;
    if (guard3 != 1) return 35;

    return 0;
}