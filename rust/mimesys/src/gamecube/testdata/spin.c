// Built with:
//   clang --target=powerpc-unknown-eabi -mcpu=750 -O2 -ffreestanding -nostdlib -fno-builtin -c spin.c
//   ld.lld -T link.ld spin.o -o spin.elf && llvm-objcopy --strip-all spin.elf
// (link.ld as in os_sram.c)
// A main loop that waits for the retrace as Paper Mario's does: while a flag is 0 it calls
// a yield that saves all of the thread and loads it again (stmw / lmw, SPRs, rfi, with
// interrupts off). The VI interrupt handler sets the flag. Each frame does some work.
// 0x80001000: frames done; 0x80001004: a hash of the work.
typedef unsigned int u32;
#define OUT ((volatile u32*)0x80001000)
#define R16(a) (*(volatile unsigned short*)(0xCC000000 | (a)))
#define R32(a) (*(volatile u32*)(0xCC000000 | (a)))
__asm__(
    ".text\n.globl ext_handler\n.globl ext_end\n"
    "ext_handler:\n"
    " mtsprg 0,3\n mtsprg 1,4\n"
    " lis 3,0xCC00\n lhz 4,0x2030(3)\n andi. 4,4,0x7FFF\n sth 4,0x2030(3)\n"
    " lhz 4,0x2034(3)\n andi. 4,4,0x7FFF\n sth 4,0x2034(3)\n"
    " lis 3,0x8000\n li 4,1\n stw 4,0x1010(3)\n"
    " mfsprg 3,0\n mfsprg 4,1\n rfi\n"
    "ext_end:\n"
    // yield(context): interrupts off, all saved, a ready bit set and cleared, all loaded, rfi
    ".globl yield\nyield:\n"
    " mfmsr 5\n rlwinm 6,5,0,17,15\n mtmsr 6\n"
    " stw 1,4(3)\n stmw 13,52(3)\n mfcr 6\n stw 6,128(3)\n"
    " mfspr 6,912\n stw 6,164(3)\n mfspr 6,913\n stw 6,168(3)\n"
    " mflr 6\n stw 6,132(3)\n stw 5,136(3)\n"
    " lwz 6,140(3)\n ori 6,6,0x10\n stw 6,140(3)\n bl 2f\n"
    " lwz 6,140(3)\n rlwinm 6,6,0,28,26\n stw 6,140(3)\n bl 2f\n"
    " lwz 6,164(3)\n mtspr 912,6\n lwz 6,168(3)\n mtspr 913,6\n"
    " lwz 6,128(3)\n mtcrf 255,6\n lmw 13,52(3)\n"
    " lwz 6,132(3)\n mtlr 6\n mtspr 26,6\n lwz 6,136(3)\n mtspr 27,6\n li 6,0\n rfi\n"
    "2: blr\n");
extern u32 ext_handler[], ext_end[];
void yield(u32*);
static u32 context[64];
void _start(void) {
    volatile u32* d = (volatile u32*)0x80000500;
    for (u32* a = ext_handler; a < ext_end; a++) *d++ = *a;
    volatile u32* flag = (volatile u32*)0x80001010;
    *flag = 0;
    R16(0x2030) = 0x1001; R16(0x2032) = 0x0001;
    R16(0x2034) = 0x1001; R16(0x2036) = 0x0001;
    R32(0x3004) = 0x100;
    u32 m; __asm__ volatile("mfmsr %0" : "=r"(m)); __asm__ volatile("mtmsr %0" :: "r"(m | 0x8000));
    u32 h = 1;
    for (u32 f = 1;; f++) {
        while (!*flag) yield(context);
        *flag = 0;
        for (u32 k = 0; k < 20000; k++) h = h * 33 + (k ^ f);
        OUT[1] = h;
        OUT[0] = f;
    }
}
