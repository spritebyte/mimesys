// Built with:
//   clang --target=powerpc-unknown-eabi -mcpu=750 -O2 -ffreestanding -nostdlib -fno-builtin -c jit_game.c
//   ld.lld -T link.ld jit_game.o -o jit_game.elf && llvm-objcopy --strip-all jit_game.elf
// (link.ld as in os_sram.c). The ps_xform words were encoded by hand (the assembler has no
// paired singles); each is named in its comment.
// Game-like work for the CPU JIT's benchmark: each "frame" transforms vertices stored as
// s16 with a paired-single matrix routine (psq_l with GQR1 = s16 / 256, ps_mul / ps_madd /
// ps_sum0, psq_st: the SDK's PSMTXMultVec), moves particles with single floats (lfs,
// fmadds, fcmpu, stfs, frsp), and updates objects through function pointers and structs.
// The results go to 0x80001004 on; 0x80001000 = 1 when done.
typedef unsigned char u8; typedef unsigned short u16; typedef unsigned int u32; typedef int s32;
typedef short s16;
#define OUT ((volatile u32*)0x80001000)
#define FRAMES 400
#define NV 512
#define NP 256
#define NO 64

static u32 seed = 12345;
static u32 rnd(void) { seed = seed * 1103515245u + 12345u; return seed >> 8; }

void ps_xform(const float* m, const s16* in, float* out, int n);
__asm__(
    ".text\n"
    ".globl ps_xform\n"
    ".p2align 2\n"
    "ps_xform:\n"
    " mtctr 6\n"
    "1:\n"
    " .long 0xE0041000  # psq_l f0,0(r4),0,1\n"
    " .long 0xE0249004  # psq_l f1,4(r4),1,1\n"
    " .long 0xE0430000  # psq_l f2,0(r3),0,0\n"
    " .long 0xE0630008  # psq_l f3,8(r3),0,0\n"
    " .long 0x10820032  # ps_mul f4,f2,f0\n"
    " .long 0x10A3207A  # ps_madd f5,f3,f1,f4\n"
    " .long 0xE1030010  # psq_l f8,16(r3),0,0\n"
    " .long 0x10C52994  # ps_sum0 f6,f5,f6,f5\n"
    " .long 0xE1230018  # psq_l f9,24(r3),0,0\n"
    " .long 0x11480032  # ps_mul f10,f8,f0\n"
    " .long 0xF0C58000  # psq_st f6,0(r5),1,0\n"
    " .long 0x1169507A  # ps_madd f11,f9,f1,f10\n"
    " .long 0xE0430020  # psq_l f2,32(r3),0,0\n"
    " .long 0x118B5B14  # ps_sum0 f12,f11,f12,f11\n"
    " .long 0xE0630028  # psq_l f3,40(r3),0,0\n"
    " .long 0x10820032  # ps_mul f4,f2,f0\n"
    " .long 0xF1858004  # psq_st f12,4(r5),1,0\n"
    " .long 0x10A3207A  # ps_madd f5,f3,f1,f4\n"
    " .long 0x10C52994  # ps_sum0 f6,f5,f6,f5\n"
    " .long 0xF0C58008  # psq_st f6,8(r5),1,0\n"
    " addi 4,4,6\n"
    " addi 5,5,12\n"
    " bdnz 1b\n"
    " blr\n");

static float mtx[12];
static s16 verts[NV * 3];
static float xformed[NV * 3];

struct particle { float x, y, z, vx, vy, vz; u32 bounces; };
static struct particle parts[NP];

struct obj;
typedef void (*update_fn)(struct obj*, u32);
struct obj { update_fn fn; s32 hp; u32 state; s32 x, y; struct obj* target; };
static struct obj objs[NO];

__attribute__((noinline)) static void walk(struct obj* o, u32 t) { o->x += (s32)(t & 3) - 1; o->state = (o->state + 1) & 7; }
__attribute__((noinline)) static void chase(struct obj* o, u32 t) {
    struct obj* g = o->target;
    o->x += o->x < g->x ? 1 : -1;
    o->y += o->y < g->y ? 1 : -1;
    if (o->x == g->x && o->y == g->y) { g->hp -= 3; o->state ^= 1; }
}
__attribute__((noinline)) static void idle(struct obj* o, u32 t) { if ((t ^ o->state) % 17 == 0) o->hp++; }
static update_fn const fns[3] = { walk, chase, idle };

static float fsqrt_approx(float x) {
    // a few Newton steps (the SDK uses frsqrte; plain arithmetic here)
    float r = x > 1.0f ? x * 0.5f : 1.0f;
    for (int k = 0; k < 4; k++) r = 0.5f * (r + x / r);
    return r;
}

void _start(void) {
    // GQR1: loads and stores as s16 scaled by 2^-8
    __asm__ volatile("lis 3,0x0807\n ori 3,3,0x0807\n mtspr 913,3" ::: "r3");
    for (int i = 0; i < NV * 3; i++) verts[i] = (s16)(rnd() & 0xFFFF);
    for (int i = 0; i < NP; i++) {
        struct particle* p = &parts[i];
        p->x = (float)(rnd() & 1023) * 0.1f; p->y = (float)(rnd() & 1023) * 0.1f; p->z = 0.0f;
        p->vx = (float)((s32)(rnd() & 255) - 128) * 0.01f; p->vy = (float)(rnd() & 255) * 0.02f; p->vz = 0.5f;
        p->bounces = 0;
    }
    for (int i = 0; i < NO; i++) {
        objs[i].fn = fns[rnd() % 3]; objs[i].hp = 100; objs[i].state = rnd() & 7;
        objs[i].x = (s32)(rnd() & 63); objs[i].y = (s32)(rnd() & 63); objs[i].target = &objs[(i * 7 + 3) % NO];
    }
    float angle = 0.0f;
    u32 vsum = 0;
    for (u32 f = 0; f < FRAMES; f++) {
        // a rotation-ish matrix (no trig: a small-angle update kept normalised)
        float c = 1.0f - angle * angle * 0.5f, s = angle;
        float n = fsqrt_approx(c * c + s * s);
        c /= n; s /= n;
        mtx[0] = c; mtx[1] = -s; mtx[2] = 0.0f; mtx[3] = 1.0f + (float)f;
        mtx[4] = s; mtx[5] = c; mtx[6] = 0.0f; mtx[7] = -2.0f;
        mtx[8] = 0.0f; mtx[9] = 0.0f; mtx[10] = 1.0f; mtx[11] = 0.25f;
        angle += 0.013f;
        ps_xform(mtx, verts, xformed, NV);
        for (int i = 0; i < NV * 3; i += 7) vsum = vsum * 31 + (u32)(s32)(xformed[i] * 16.0f);
        // particles
        const float dt = 1.0f / 60.0f, g = -9.8f;
        for (int i = 0; i < NP; i++) {
            struct particle* p = &parts[i];
            p->vy += g * dt;
            p->x += p->vx * dt; p->y += p->vy * dt; p->z += p->vz * dt;
            if (p->y < 0.0f) { p->y = -p->y; p->vy = -p->vy * 0.8f; p->bounces++; }
            if (p->x < 0.0f || p->x > 100.0f) p->vx = -p->vx;
        }
        // objects
        for (int i = 0; i < NO; i++) objs[i].fn(&objs[i], f + (u32)i);
    }
    u32 psum = 0;
    for (int i = 0; i < NP; i++) psum = psum * 17 + parts[i].bounces + (u32)(s32)(parts[i].y * 64.0f);
    u32 osum = 0;
    for (int i = 0; i < NO; i++) osum = osum * 13 + (u32)objs[i].hp + objs[i].state + (u32)objs[i].x;
    OUT[1] = vsum;
    OUT[2] = psum;
    OUT[3] = osum;
    OUT[0] = 1;
    for (;;) {}
}
