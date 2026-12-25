// Built with:
//   clang --target=powerpc-unknown-eabi -mcpu=750 -O2 -ffreestanding -nostdlib -fno-builtin -c jit_mix.c
//   ld.lld -T link.ld jit_mix.o -o jit_mix.elf && llvm-objcopy --strip-all jit_mix.elf
// (link.ld as in os_sram.c)
// A mix for the CPU JIT: sorting (loads / stores / compares), recursion (the stack, LR),
// calls through pointers (bctrl), a jump table (bcctr), divides and 64-bit multiplies,
// doubles, bytes and halfwords, and code that rewrites itself (store, dcbst, icbi). The
// results go to 0x80001004 on; 0x80001000 = 1 when done.
typedef unsigned char u8; typedef unsigned short u16; typedef unsigned int u32; typedef int s32;
typedef unsigned long long u64; typedef signed char s8; typedef short s16;
#define OUT ((volatile u32*)0x80001000)

static u32 seed = 12345;
static u32 rnd(void) { seed = seed * 1103515245u + 12345u; return seed >> 8; }

static s32 arr[400];
static s16 halves[64];
static u8 bytes[64];

__attribute__((noinline)) static u32 fib(u32 n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
__attribute__((noinline)) static u32 f_add(u32 a, u32 b) { return a + b; }
__attribute__((noinline)) static u32 f_xor(u32 a, u32 b) { return a ^ (b << 3); }
__attribute__((noinline)) static u32 f_div(u32 a, u32 b) { return b ? a / b : 7; }
__attribute__((noinline)) static u32 f_mod(u32 a, u32 b) { return b ? (u32)((s32)a % (s32)b) : 9; }
static u32 (*const ops[4])(u32, u32) = { f_add, f_xor, f_div, f_mod };

__attribute__((noinline)) static u32 sw(u32 k, u32 v) {
    switch (k & 7) {
    case 0: return v + 1; case 1: return v * 3; case 2: return v >> 2; case 3: return ~v;
    case 4: return v - 17; case 5: return v << 5; case 6: return v ^ 0x5A5A; default: return v | 0x100;
    }
}

int patched(void);
__asm__(".text\n.globl patched\n.p2align 5\npatched:\n li 3,0\n blr\n.p2align 5\n");

void _start(void) {
    // sort
    for (int i = 0; i < 400; i++) arr[i] = (s32)rnd() - 0x400000;
    for (int i = 1; i < 400; i++) {
        s32 v = arr[i]; int j = i - 1;
        while (j >= 0 && arr[j] > v) { arr[j + 1] = arr[j]; j--; }
        arr[j + 1] = v;
    }
    u32 sum = 0;
    for (int i = 0; i < 400; i++) sum = sum * 31 + (u32)arr[i];
    OUT[1] = sum;
    OUT[2] = (u32)arr[0];
    OUT[3] = (u32)arr[399];
    // recursion
    OUT[4] = fib(20);
    // calls through pointers, a jump table
    u32 acc = 1;
    for (int i = 0; i < 300; i++) acc = ops[i & 3](acc + i, rnd() & 0xFFF) + sw(i, acc);
    OUT[5] = acc;
    // 64-bit multiplies, divides
    u64 m = 1;
    for (int i = 0; i < 100; i++) m = m * (rnd() | 1) + (m >> 17);
    OUT[6] = (u32)(m >> 32);
    OUT[7] = (u32)m;
    // doubles
    double d = 1.0;
    for (int i = 1; i < 200; i++) d = d * 1.0001 + 1.0 / (double)i;
    OUT[8] = (u32)(d * 1000.0);
    // bytes and halfwords, sign extension
    for (int i = 0; i < 64; i++) { bytes[i] = (u8)rnd(); halves[i] = (s16)rnd(); }
    s32 bs = 0;
    for (int i = 0; i < 64; i++) bs += (s8)bytes[i] * halves[63 - i];
    OUT[9] = (u32)bs;
    // code that rewrites itself: patched() returns k after "li r3,k" is stored over its
    // first instruction
    u32 ps = 0;
    for (u32 k = 1; k <= 50; k++) {
        volatile u32* p = (volatile u32*)patched;
        *p = 0x38600000u | k;
        __asm__ volatile("dcbst 0,%0\n sync\n icbi 0,%0\n isync" :: "r"(p) : "memory");
        for (int r = 0; r < 10; r++) ps += (u32)patched();
    }
    OUT[10] = ps;
    OUT[0] = 1;
    for (;;) {}
}
