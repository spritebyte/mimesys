// Built with:
//   clang --target=powerpc-unknown-eabi -mcpu=750 -O2 -ffreestanding -nostdlib -fno-builtin -c os_sram.c
//   ld.lld -T link.ld os_sram.o -o os_sram.elf && llvm-objcopy --strip-all os_sram.elf
// link.ld: ENTRY(_start) SECTIONS { . = 0x80003100; .text : { *(.text*) } .rodata : { *(.rodata*) }
//          .data : { *(.data*) *(.sdata*) } .bss : { *(.bss*) *(.sbss*) } }
// The SDK's SRAM read in __OSInitSram (EXISelect / EXIImm / EXISync / EXIDma), and
// OSReport's UART write, as register accesses. Marker: 0x80001000 = 1 when done; the
// SRAM lands at 0x80002000.
typedef unsigned char u8; typedef unsigned short u16; typedef unsigned int u32;
#define REG(ch, n) (((volatile u32*)0xCC006800)[(ch) * 5 + (n)])
static void select_dev(int ch, int dev, int freq) {
    u32 cpr = REG(ch, 0);
    cpr &= 0x405;
    cpr |= ((1 << dev) << 7) | (freq << 4);
    REG(ch, 0) = cpr;
}
static void deselect(int ch) { REG(ch, 0) &= 0x405; }
static u32 imm(int ch, u32 data, int len, int type) {
    if (type != 0) REG(ch, 4) = data;
    REG(ch, 3) = ((len - 1) << 4) | (type << 2) | 1;
    while (REG(ch, 3) & 1);
    return REG(ch, 4);
}
static void dma(int ch, void* buf, u32 len, int type) {
    REG(ch, 1) = (u32)buf & 0x3FFFFE0;
    REG(ch, 2) = len;
    REG(ch, 3) = (type << 2) | 3;
    while (REG(ch, 3) & 1);
}
void _start(void) {
    select_dev(0, 1, 3);
    imm(0, 0x20000100, 4, 1);
    dma(0, (void*)0x80002000, 64, 0);
    deselect(0);
    // OSReport: "ok\n" to the UART, a byte at a time
    select_dev(0, 1, 3);
    imm(0, 0xA0010000, 4, 1);
    const char* s = "ok\n";
    for (; *s; s++) imm(0, (u32)*s << 24, 1, 1);
    deselect(0);
    *(volatile u32*)0x80001000 = 1;
    for (;;);
}
