// Built with:
//   clang --target=powerpc-unknown-eabi -mcpu=750 -O2 -ffreestanding -nostdlib -fno-builtin -c os_init_audio.c
//   ld.lld -T link.ld os_init_audio.o -o os_init_audio.elf && llvm-objcopy --strip-all os_init_audio.elf
// link.ld: ENTRY(_start) SECTIONS { . = 0x80003100; .text : { *(.text*) } .rodata : { *(.rodata*) }
//          .data : { *(.data*) *(.sdata*) } .bss : { *(.bss*) *(.sbss*) } }
// __OSInitAudioSystem as the SDK has it (after the decompilation projects), run on the
// emulator to check every wait in it ends. Marker: 0x80001000 = 1 when done.
typedef unsigned char u8; typedef unsigned short u16; typedef unsigned int u32; typedef int s32;
#define DSP ((volatile u16*)0xCC005000)
// (a stand-in for the SDK's init microcode: "si @DMBH, #8054; si @DMBL, #4348; halt")
static u8 DSPInitCode[128] = { 0x16, 0xFC, 0x80, 0x54, 0x16, 0xFD, 0x43, 0x48, 0x00, 0x21 };
static inline u32 OSGetTick(void) { u32 t; __asm__ volatile("mftb %0" : "=r"(t)); return t; }
static void copy(u8* d, const u8* s, int n) { while (n--) *d++ = *s++; }
static u8 save[128];
void __OSInitAudioSystem(void) {
    u16 reg16; u32 start_tick;
    copy(save, (u8*)0x81000000, 128);
    copy((u8*)0x81000000, DSPInitCode, 128);
    DSP[9] = 0x43;
    DSP[5] = 0x8AC;
    DSP[5] |= 1;
    while (DSP[5] & 1);
    DSP[0] = 0;
    while (((DSP[2] << 16) | DSP[3]) & 0x80000000);
    *(volatile u32*)&DSP[16] = 0x1000000;
    *(volatile u32*)&DSP[18] = 0;
    *(volatile u32*)&DSP[20] = 0x20;
    reg16 = DSP[5];
    while (!(reg16 & 0x20)) reg16 = DSP[5];
    DSP[5] = reg16;
    start_tick = OSGetTick();
    while ((s32)(OSGetTick() - start_tick) < 0x892);
    *(volatile u32*)&DSP[16] = 0x1000000;
    *(volatile u32*)&DSP[18] = 0;
    *(volatile u32*)&DSP[20] = 0x20;
    reg16 = DSP[5];
    while (!(reg16 & 0x20)) reg16 = DSP[5];
    DSP[5] = reg16;
    DSP[5] &= ~0x800;
    while ((DSP[5]) & 0x400);
    DSP[5] &= ~4;
    reg16 = DSP[2];
    while (!(reg16 & 0x8000)) reg16 = DSP[2];
    (void)DSP[3];
    DSP[5] |= 4;
    DSP[5] = 0x8AC;
    DSP[5] |= 1;
    while (DSP[5] & 1);
    copy((u8*)0x81000000, save, 128);
}
void _start(void) {
    __OSInitAudioSystem();
    *(volatile u32*)0x80001000 = 1;
    for (;;);
}
