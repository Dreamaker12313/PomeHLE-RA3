// Guest-side ABI test for the libc/pthread/mach primitives needed by the
// UnityFramework module initializers (#538 and its siblings) on iOS ARM64.
// Built against the real iOS SDK so every import goes through PomeHLE's HLE.

#include <errno.h>
#include <fcntl.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdint.h>
#include <string.h>
#include <sys/stat.h>
#include <stdlib.h>
#include <unistd.h>

extern size_t malloc_size(const void *ptr);

static pthread_mutex_t static_mutex = PTHREAD_MUTEX_INITIALIZER;

static void zero_mutex(pthread_mutex_t *mutex) {
    volatile unsigned char *bytes = (volatile unsigned char *)mutex;
    for (unsigned long i = 0; i < sizeof(*mutex); i++) bytes[i] = 0;
}

int main(void) {
    // getpagesize() must report a sane, mapped guest page size.
    int page_size = getpagesize();
    if (page_size < 4096 || (page_size & (page_size - 1)) != 0) return 10;

    // mach_timebase_info must fill both halves and mach_absolute_time must be
    // a monotonic 64-bit value compatible with the 1:1 timebase.
    mach_timebase_info_data_t timebase;
    timebase.numer = 0;
    timebase.denom = 0;
    if (mach_timebase_info(&timebase) != KERN_SUCCESS) return 11;
    if (timebase.numer == 0 || timebase.denom == 0) return 12;
    uint64_t t0 = mach_absolute_time();
    uint64_t t1 = mach_absolute_time();
    if (t1 < t0) return 13;

    // posix_memalign must validate alignment without clobbering *memptr, then
    // write the aligned allocated pointer on success.
    void *sentinel = (void *)(uintptr_t)0x12345678u;
    void *ptr = sentinel;
    if (posix_memalign(&ptr, 3, 32) != EINVAL) return 14;
    if (ptr != sentinel) return 15;
    ptr = sentinel;
    if (posix_memalign(&ptr, 0, 32) != EINVAL) return 16;
    if (ptr != sentinel) return 17;
    ptr = 0;
    if (posix_memalign(&ptr, 64, 128) != 0) return 18;
    if (ptr == 0) return 19;
    if (((uintptr_t)ptr & 63u) != 0) return 20;
    unsigned char *bytes = (unsigned char *)ptr;
    for (int i = 0; i < 128; i++) bytes[i] = (unsigned char)(i * 7 + 1);
    for (int i = 0; i < 128; i++) {
        if (bytes[i] != (unsigned char)(i * 7 + 1)) return 21;
    }
    free(ptr);

    // Darwin's static initializer must be recognized by lock/unlock.
    if (pthread_mutex_lock(&static_mutex) != 0) return 22;
    if (pthread_mutex_unlock(&static_mutex) != 0) return 23;

    // A zeroed (never initialized) mutex is invalid, not silently accepted.
    pthread_mutex_t zeroed;
    zero_mutex(&zeroed);
    if (pthread_mutex_lock(&zeroed) != EINVAL) return 24;

    // Normal mutex: trylock while locked reports EBUSY; unlock while unlocked
    // reports EPERM.
    pthread_mutex_t normal;
    if (pthread_mutex_init(&normal, 0) != 0) return 25;
    if (pthread_mutex_lock(&normal) != 0) return 26;
    if (pthread_mutex_trylock(&normal) != EBUSY) return 27;
    if (pthread_mutex_unlock(&normal) != 0) return 28;
    if (pthread_mutex_unlock(&normal) != EPERM) return 29;
    if (pthread_mutex_lock(&normal) != 0) return 30;
    if (pthread_mutex_destroy(&normal) != EBUSY) return 31;
    if (pthread_mutex_unlock(&normal) != 0) return 32;
    if (pthread_mutex_destroy(&normal) != 0) return 33;

    // Recursive mutex attributes must survive attr -> init -> lock/depth/destroy.
    pthread_mutexattr_t attr;
    if (pthread_mutexattr_init(&attr) != 0) return 34;
    if (pthread_mutexattr_settype(&attr, PTHREAD_MUTEX_RECURSIVE) != 0) return 35;
    pthread_mutex_t recursive;
    if (pthread_mutex_init(&recursive, &attr) != 0) return 36;
    if (pthread_mutexattr_destroy(&attr) != 0) return 37;
    if (pthread_mutex_lock(&recursive) != 0) return 38;
    if (pthread_mutex_lock(&recursive) != 0) return 39;
    if (pthread_mutex_trylock(&recursive) != 0) return 40;
    if (pthread_mutex_unlock(&recursive) != 0) return 41;
    if (pthread_mutex_unlock(&recursive) != 0) return 42;
    if (pthread_mutex_unlock(&recursive) != 0) return 43;
    if (pthread_mutex_unlock(&recursive) != EPERM) return 44;
    if (pthread_mutex_destroy(&recursive) != 0) return 45;

    // Darwin's pthread_key_t is a 64-bit slot index into the pthread struct
    // (dynamic keys start at 0x100). The caller reads all 8 bytes, so the
    // upper half must be written, and inline TPIDRRO access must agree with
    // pthread_getspecific/setspecific.
    pthread_key_t key = (pthread_key_t)0x1122334455667788ULL;
    if (pthread_key_create(&key, 0) != 0) return 46;
    if (key < 0x100 || key >= 0x300) return 47;
    if ((key & 0xffff000000000000ULL) != 0) return 48;
    pthread_key_t key2 = (pthread_key_t)0xaaaaaaaaaaaaaaaaULL;
    if (pthread_key_create(&key2, 0) != 0) return 49;
    if (key2 <= key || key2 >= 0x300) return 50;
    if ((key2 & 0xffff000000000000ULL) != 0) return 51;
    uint64_t thread_pointer = 0;
    __asm__ volatile("mrs %0, TPIDRRO_EL0" : "=r"(thread_pointer));
    volatile uint64_t *slots =
        (volatile uint64_t *)(thread_pointer & ~(uint64_t)7);
    if (pthread_setspecific(key, (void *)(uintptr_t)0x123456789abcdef0ULL) != 0)
        return 52;
    if (slots[key] != 0x123456789abcdef0ULL) return 53;
    slots[key] = 0xfedcba9876543210ULL;
    if ((uint64_t)(uintptr_t)pthread_getspecific(key) != 0xfedcba9876543210ULL)
        return 54;
    if (pthread_key_delete(key) != 0) return 55;
    if (slots[key] != 0) return 56;
    if (pthread_key_delete(key2) != 0) return 57;

    // realloc must preserve the old bytes into the new block and malloc_size
    // must report at least the requested usable size.
    unsigned char *r = (unsigned char *)malloc(16);
    if (r == 0) return 58;
    for (int i = 0; i < 16; i++) r[i] = (unsigned char)(0xa0 + i);
    r = (unsigned char *)realloc(r, 64);
    if (r == 0) return 59;
    for (int i = 0; i < 16; i++) {
        if (r[i] != (unsigned char)(0xa0 + i)) return 60;
    }
    if (malloc_size(r) < 64) return 61;
    for (int i = 0; i < 64; i++) r[i] = (unsigned char)(i * 3 + 5);
    r = (unsigned char *)realloc(r, 24);
    if (r == 0) return 62;
    for (int i = 0; i < 24; i++) {
        if (r[i] != (unsigned char)(i * 3 + 5)) return 63;
    }
    if (malloc_size(r) < 24) return 64;
    free(r);
    r = (unsigned char *)realloc(0, 32);
    if (r == 0 || malloc_size(r) < 32) return 65;
    free(r);

    // File HLE: open/read/lseek/close and stat must expose real file bytes
    // and a real Darwin stat layout rather than leaving the caller's stack
    // uninitialized.
    int fd = open("/etc/hosts", O_RDONLY);
    if (fd < 0) return 66;
    char fbuf[16];
    ssize_t nread = read(fd, fbuf, sizeof(fbuf));
    if (nread <= 0) return 67;
    if (lseek(fd, 0, SEEK_SET) != 0) return 68;
    char fbuf2[16];
    if (read(fd, fbuf2, (size_t)nread) != nread) return 69;
    if (memcmp(fbuf, fbuf2, (size_t)nread) != 0) return 70;
    if (close(fd) != 0) return 71;
    struct stat st;
    memset(&st, 0x5a, sizeof(st));
    if (stat("/etc/hosts", &st) != 0) return 72;
    if (st.st_size <= 0) return 73;
    if ((st.st_mode & S_IFMT) != S_IFREG) return 74;
    memset(&st, 0x5a, sizeof(st));
    if (stat("/definitely/not/here", &st) != -1) return 75;
    if (errno != ENOENT) return 76;

    return 0;
}
