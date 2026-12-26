// Built with:
//   clang --target=powerpc-unknown-eabi -mcpu=750 -O2 -ffreestanding -nostdlib -fno-builtin -c jit_link.c
//   ld.lld -T link.ld jit_link.o -o jit_link.elf && llvm-objcopy --strip-all jit_link.elf
// (link.ld as in os_sram.c)
// For the CPU JIT's links between blocks: what has to stop a run of linked blocks at the
// right place. Decrementer, VI and PE finish interrupts arrive in the middle of short loops,
// calls through pointers and code that turns interrupts off and on; each handler mixes the
// address it interrupted into a hash, so an interrupt one block early or late shows. Code is
// rewritten while a linked loop runs it, FP is turned off and on, and one wait is an idle
// loop. The results go to 0x80001004 on; 0x80001000 = 1 when done.
typedef unsigned char u8; typedef unsigned short u16; typedef unsigned int u32; typedef int s32;
#define OUT ((volatile u32*)0x80001000)
#define R16(a) (*(volatile u16*)(0xCC000000 | (a)))
#define R32(a) (*(volatile u32*)(0xCC000000 | (a)))
// 0x80001100: decrementer count and hash, external count and hash, finish flag
#define IRQ ((volatile u32*)0x80001100)

__asm__(
    ".text\n.globl dec_handler\n.globl dec_end\n.globl ext_handler\n.globl ext_end\n"
    "dec_handler:\n"
    " mtsprg 0,3\n mtsprg 1,4\n mtsprg 2,5\n mfcr 5\n mtsprg 3,5\n"
    " lis 3,0x8000\n ori 3,3,0x1100\n"
    " lwz 4,0(3)\n addi 4,4,1\n stw 4,0(3)\n"
    " mfspr 5,26\n lwz 4,4(3)\n rotlwi 4,4,5\n add 4,4,5\n stw 4,4(3)\n"
    " li 4,377\n mtdec 4\n"
    " mfsprg 5,3\n mtcrf 255,5\n mfsprg 3,0\n mfsprg 4,1\n mfsprg 5,2\n rfi\n"
    "dec_end:\n"
    "ext_handler:\n"
    " mtsprg 0,3\n mtsprg 1,4\n mtsprg 2,5\n mfcr 5\n mtsprg 3,5\n"
    " lis 3,0x8000\n ori 3,3,0x1100\n"
    " lwz 4,8(3)\n addi 4,4,1\n stw 4,8(3)\n"
    " mfspr 5,26\n lwz 4,12(3)\n rotlwi 4,4,7\n add 4,4,5\n stw 4,12(3)\n"
    " lis 5,0xCC00\n"
    // VI: clear the display interrupt; PE: acknowledge the finish and set the flag
    " lhz 4,0x2030(5)\n andi. 4,4,0x7FFF\n sth 4,0x2030(5)\n"
    " lhz 4,0x2034(5)\n andi. 4,4,0x7FFF\n sth 4,0x2034(5)\n"
    " lwz 4,0x3000(5)\n andi. 4,4,0x400\n beq 1f\n"
    " li 4,0xB\n sth 4,0x100A(5)\n lwz 4,16(3)\n addi 4,4,1\n stw 4,16(3)\n"
    "1:\n"
    " mfsprg 5,3\n mtcrf 255,5\n mfsprg 3,0\n mfsprg 4,1\n mfsprg 5,2\n rfi\n"
    "ext_end:\n"
    ".globl patch\n.p2align 5\npatch:\n li 3,0\n blr\n.p2align 5\n");
extern u32 dec_handler[], dec_end[], ext_handler[], ext_end[], patch[];
int patch_fn(u32) __asm__("patch");

static void put(u32 at, u32* a, u32* b) { volatile u32* d = (volatile u32*)at; while (a < b) *d++ = *a++; }
static u32 msr(void) { u32 m; __asm__ volatile("mfmsr %0" : "=r"(m)); return m; }
static void set_msr(u32 m) { __asm__ volatile("mtmsr %0" :: "r"(m)); }

__attribute__((noinline)) static u32 a1(u32 x) { return x * 5 + 1; }
__attribute__((noinline)) static u32 a2(u32 x) { return (x >> 3) ^ 0x1234; }
__attribute__((noinline)) static u32 a3(u32 x) { u32 s = 0; for (u32 k = 0; k < (x & 7); k++) s += x << k; return s; }
static u32 (*const fns[3])(u32) = { a1, a2, a3 };
static u32 buf[64];
static volatile double dv = 1.5;
static int (*volatile patch_ptr)(u32) = patch_fn;

__attribute__((noinline)) static void copy(volatile u32* d, const u32* s, u32 n) { while (n--) *d++ = *s++; }

void _start(void) {
    put(0x80000900, dec_handler, dec_end);
    put(0x80000500, ext_handler, ext_end);
    for (int i = 0; i < 5; i++) IRQ[i] = 0;
    // the FIFO: 40000 bytes at 100000, linked, finish interrupts on
    R32(0x300C) = 0x100000; R32(0x3010) = 0x13FFE0; R32(0x3014) = 0x100000;
    R16(0x20) = 0; R16(0x22) = 0x10; R16(0x24) = 0xFFE0; R16(0x26) = 0x13;
    R16(0x30) = 0; R16(0x32) = 0; R16(0x34) = 0; R16(0x36) = 0x10; R16(0x38) = 0; R16(0x3A) = 0x10;
    R16(0x02) = 0x11;
    R16(0x100A) = 0xA;
    R16(0x2030) = 0x1001; R16(0x2032) = 0x0001;
    R32(0x3004) = 0x500;
    __asm__ volatile("mtdec %0" :: "r"(400));
    u32 on = msr() | 0x8000, h = 1;
    set_msr(on);
    for (u32 f = 0; f < 20000; f++) {
        for (u32 k = 0; k < 6; k++) h = fns[(h + k) % 3](h);
        for (u32 k = 0; k < 64; k++) buf[k] = h + k * f;
        copy(buf + 32, buf, 32);
        for (u32 k = 0; k < 64; k += 3) h ^= buf[k];
        if (f % 3 == 0) {
            // interrupts off for a while
            set_msr(on & ~0x8000u);
            for (u32 k = 0; k < 40; k++) h = h * 33 + buf[k & 63];
            set_msr(on);
        }
        if (f % 7 == 0) {
            dv = dv * 1.0001;
            set_msr(on & ~0x2000u);
            h += patch_fn(h);
            set_msr(on);
        }
        if (f % 11 == 0) {
            // draw done through the gather pipe, then wait for its interrupt (an idle loop)
            u32 was = IRQ[4];
            R32(0x8000) = 0x61450000; R32(0x8000) = 0x02000000;
            for (int k = 0; k < 6; k++) R32(0x8000) = 0;
            while (IRQ[4] == was);
        }
        if (f % 50 == 0) {
            // new code in a function a linked loop calls
            patch[0] = 0x38600000 | (f & 0x7FFF);
            __asm__ volatile("dcbst 0,%0\n sync\n icbi 0,%0\n isync" :: "r"(patch));
        }
        if (f % 50 == 25) {
            // and with no icbi (the JIT drops the old code at the store)
            // (called through a pointer: a block of its own, linked to before and after)
            for (u32 k = 0; k < 9; k++) h = h * 5 + patch_ptr(k);
            patch[0] = 0x38600000 | (f * 3 & 0x7FFF);
            for (u32 k = 0; k < 9; k++) h = h * 5 + patch_ptr(k);
        }
        for (u32 k = 0; k < 9; k++) h = h * 7 + patch_fn(k);
        if (f % 13 == 0) {
            // a finish held back by the PI mask, let through by the store that opens it
            u32 was = IRQ[4];
            R32(0x3004) = 0;
            R32(0x8000) = 0x61450000; R32(0x8000) = 0x02000000;
            for (int k = 0; k < 6; k++) R32(0x8000) = 0;
            while (!(R32(0x3000) & 0x400)) h = h * 3 + 1;
            R32(0x3004) = 0x500;
            for (u32 k = 0; k < 30; k++) h = fns[k % 3](h) + IRQ[4] - was;
        }
        // the time base: a run of blocks cut differently would show
        u32 t; __asm__ volatile("mftb %0" : "=r"(t)); h ^= t;
    }
    set_msr(on & ~0x8000u);
    OUT[1] = h; OUT[2] = (u32)(dv * 1000000.0);
    for (int i = 0; i < 5; i++) OUT[3 + i] = IRQ[i];
    OUT[0] = 1;
    for (;;);
}
