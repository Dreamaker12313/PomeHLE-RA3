// Guest-side ABI test for libc++ `std::__1::basic_string<char>` on iOS ARM64.
// Compiled with the real iOS ARM64 SDK and -nostdlib++, so the out-of-line
// string primitives are imported and resolved through the experimental ARM64
// dyld/HLE path instead of the host's libc++.
//
// The test checks the exact 24-byte guest representation, short and long
// construction, copy construction with independent deep ownership, destructor
// safety, and that adjacent guest memory is never overwritten.

#include <new>
#include <stddef.h>
#include <stdint.h>
#include <string>

extern "C" int memcmp(const void *, const void *, size_t);

static int call_memcmp(const void *a, const void *b, size_t n) {
    int (*volatile fn)(const void *, const void *, size_t) = memcmp;
    return fn(a, b, n);
}

static bool bytes_equal(const char *a, const char *b, size_t n) {
    for (size_t i = 0; i < n; ++i) {
        if ((unsigned char)a[i] != (unsigned char)b[i]) return false;
    }
    return true;
}

static bool all_guard(const unsigned char *p, size_t n, unsigned char value) {
    for (size_t i = 0; i < n; ++i) {
        if (p[i] != value) return false;
    }
    return true;
}

static uint64_t load_u64(const unsigned char *p) {
    uint64_t value = 0;
    for (int i = 7; i >= 0; --i) value = (value << 8) | p[i];
    return value;
}

int main() {
    if (sizeof(std::string) != 24) return 10;

    // Short-string boundary: 22 bytes fit inline, byte 23 holds size/flags.
    const char short22_text[] = "abcdefghijklmnopqrstuv";
    std::string s22(short22_text, 22);
    if (s22.size() != 22) return 11;
    if (!bytes_equal(s22.data(), short22_text, 22)) return 12;
    if (s22.c_str()[22] != '\0') return 13;
    const unsigned char *rep22 =
        reinterpret_cast<const unsigned char *>(&s22);
    if (rep22[23] & 0x80) return 14;
    if ((rep22[23] & 0x7f) != 22) return 15;
    if (!bytes_equal(reinterpret_cast<const char *>(rep22), short22_text, 22))
        return 16;

    // Long-string boundary: 23 bytes must use the heap representation.
    const char long23_text[] = "abcdefghijklmnopqrstuvw";
    std::string s23(long23_text, 23);
    if (s23.size() != 23) return 17;
    if (!bytes_equal(s23.data(), long23_text, 23)) return 18;
    if (s23.c_str()[23] != '\0') return 19;
    const unsigned char *rep23 =
        reinterpret_cast<const unsigned char *>(&s23);
    if (!(rep23[23] & 0x80)) return 20;
    if (load_u64(rep23 + 8) != 23) return 21;
    if ((load_u64(rep23 + 16) & 0x7fffffffffffffffULL) < 23) return 22;

    // Heap string larger than SSO capacity.
    char long_buf[40];
    for (int i = 0; i < 40; ++i) long_buf[i] = (char)('A' + (i % 26));
    std::string long_src(long_buf, 40);
    if (long_src.size() != 40) return 23;
    if (!bytes_equal(long_src.data(), long_buf, 40)) return 24;
    if (long_src.c_str()[40] != '\0') return 25;
    const unsigned char *long_rep =
        reinterpret_cast<const unsigned char *>(&long_src);
    if (!(long_rep[23] & 0x80)) return 26;
    if (load_u64(long_rep + 8) != 40) return 27;
    const char *long_src_data = long_src.data();

    // Copy construction must be a deep copy: separate storage and contents.
    std::string long_copy(long_src);
    if (long_copy.size() != 40) return 28;
    if (!bytes_equal(long_copy.data(), long_buf, 40)) return 29;
    if (long_copy.c_str()[40] != '\0') return 30;
    if (long_copy.data() == long_src.data()) return 31;
    if (long_copy.data() == long_src_data) return 32;

    // Mutating the source buffer must not affect the copy.
    const_cast<char *>(long_src.data())[0] = 'Z';
    if (long_copy.data()[0] == 'Z') return 33;
    if (long_copy.data()[0] != long_buf[0]) return 34;

    // Short copy must copy inline bytes independently as well.
    std::string short_src(short22_text, 22);
    std::string short_copy(short_src);
    if (short_copy.size() != 22) return 35;
    if (!bytes_equal(short_copy.data(), short22_text, 22)) return 36;
    if (short_copy.data() == short_src.data()) return 37;
    const unsigned char *short_copy_rep =
        reinterpret_cast<const unsigned char *>(&short_copy);
    if (short_copy_rep[23] & 0x80) return 38;
    if ((short_copy_rep[23] & 0x7f) != 22) return 39;
    const_cast<char *>(short_src.data())[0] = 'Q';
    if (short_copy.data()[0] != short22_text[0]) return 40;

    // Empty string construction/termination.
    std::string empty("");
    if (empty.size() != 0) return 41;
    if (empty.c_str()[0] != '\0') return 42;

    // Destructor and adjacent-memory safety. Place two strings back-to-back
    // inside a larger arena with 0xA5 guards around them.
    alignas(16) unsigned char arena[16 + 24 + 24 + 16];
    for (size_t i = 0; i < sizeof(arena); ++i) arena[i] = 0xa5;
    std::string *left = new (arena + 16) std::string(long_buf, 40);
    std::string *right = new (arena + 16 + 24) std::string(short22_text, 22);
    if (!all_guard(arena, 16, 0xa5)) return 43;
    if (!all_guard(arena + 16 + 24 + 24, 16, 0xa5)) return 44;
    if (left->size() != 40) return 45;
    if (!bytes_equal(left->data(), long_buf, 40)) return 46;
    if (right->size() != 22) return 47;
    if (!bytes_equal(right->data(), short22_text, 22)) return 48;

    // A copy of a heap string made in a separate guarded slot remains
    // independent, and copying must not touch either set of guards.
    alignas(16) unsigned char copy_arena[16 + 24 + 16];
    for (size_t i = 0; i < sizeof(copy_arena); ++i) copy_arena[i] = 0xa5;
    std::string *copy_of_left =
        new (copy_arena + 16) std::string(*left);
    if (!all_guard(copy_arena, 16, 0xa5)) return 49;
    if (!all_guard(copy_arena + 16 + 24, 16, 0xa5)) return 50;
    if (copy_of_left->size() != 40) return 51;
    if (!bytes_equal(copy_of_left->data(), long_buf, 40)) return 52;
    if (copy_of_left->data() == left->data()) return 53;

    // Destroying the left long string must not touch the right neighbor or the
    // surrounding guards.
    left->~basic_string();
    if (!all_guard(arena, 16, 0xa5)) return 54;
    if (right->size() != 22) return 55;
    if (!bytes_equal(right->data(), short22_text, 22)) return 56;
    if (!all_guard(arena + 16 + 24 + 24, 16, 0xa5)) return 57;
    if (copy_of_left->size() != 40) return 58;
    if (!bytes_equal(copy_of_left->data(), long_buf, 40)) return 59;

    // Destroying the copy and the right neighbor must stay within bounds and
    // leave the original left buffer's contents readable elsewhere if copied.
    copy_of_left->~basic_string();
    right->~basic_string();
    if (!all_guard(arena, 16, 0xa5)) return 60;
    if (!all_guard(arena + 16 + 24 + 24, 16, 0xa5)) return 61;
    if (!all_guard(copy_arena, 16, 0xa5)) return 62;
    if (!all_guard(copy_arena + 16 + 24, 16, 0xa5)) return 63;

    // The stack objects (short and long) are destroyed naturally on return,
    // exercising D1Ev on both representations after the explicit guarded
    // destructor checks above.
    if (!bytes_equal(s23.data(), long23_text, 23)) return 64;
    if (short_copy.size() != 22) return 65;
    if (empty.size() != 0) return 66;

    // `memcmp` is used by PlayFabParty's string-keyed map comparator. Verify
    // real byte ordering rather than the unknown-SVC zero return: compare
    // unsigned bytes (0x7f < 0x80), equality, and a later-byte difference.
    const unsigned char cmp_a[4] = {0x7f, 0x00, 0x00, 0x00};
    const unsigned char cmp_b[4] = {0x80, 0x00, 0x00, 0x00};
    const unsigned char cmp_c[4] = {0x7f, 0x00, 0x00, 0x01};
    if (!(call_memcmp(cmp_a, cmp_b, 4) < 0)) return 67;
    if (!(call_memcmp(cmp_b, cmp_a, 4) > 0)) return 68;
    if (call_memcmp(cmp_a, cmp_a, 4) != 0) return 69;
    if (!(call_memcmp(cmp_a, cmp_c, 4) < 0)) return 70;
    if (!(call_memcmp(cmp_c, cmp_a, 4) > 0)) return 71;

    // Substring copy constructor and rfind, both emitted out-of-line by
    // libc++ and observed during Unity IL2CPP startup.
    std::string sub_long(long_src, 5, 12);
    if (sub_long.size() != 12) return 72;
    if (!bytes_equal(sub_long.data(), long_buf + 5, 12)) return 73;
    std::string sub_short(short22_text, 2, 8);
    if (sub_short.size() != 8) return 74;
    if (!bytes_equal(sub_short.data(), short22_text + 2, 8)) return 75;
    if (long_src.rfind('A') != 26) return 76;
    // long_src[0] was mutated to 'Z' above, so only index 26 remains 'A'.
    if (long_src.rfind('A', 25) != std::string::npos) return 77;
    if (long_src.rfind('!') != std::string::npos) return 78;
    if (short_src.rfind('v') != 21) return 79;
    // short_src[0] was mutated to 'Q' above as well.
    if (short_src.rfind('a', 0) != std::string::npos) return 80;
    return 0;
}
