// Guest-side check that `abort()` is a terminal failure in the ARM64 session
// rather than an unknown SVC that returns zero and lets the caller continue.

extern void abort(void);

int main(void) {
    abort();
    return 42;
}
