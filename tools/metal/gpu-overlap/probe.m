// gpu_overlap_probe: does this Mac's GPU run two compute workloads at once?
// (21 December 2026: in a trace of the game two compute encoders never overlapped; this asks the hardware.)
//
// No game, no cache, nothing of the project: two kernels made here from source.
//   A "chase": few threads (THREADS_A), each a long chain of dependent reads through a big table
//               (the next index is what was just read): narrow and latency-bound, like the light's kernels.
//   B "arith": many threads (1024x1024: it fills the GPU, the control), each a loop of float arithmetic with no
//               memory traffic.
//   N "narrow arith": the same arithmetic on THREADS_N threads in 8 groups: narrow like the light's chains
//               (6 to 13 % of the GPU busy), so that a pair can fit side by side.
// Each is first sized so that alone it takes about TARGET_MS of GPU time (GPUStartTime..GPUEndTime of its
// command buffer). Then, REPS times each, by median:
//   alone A, alone B                                  one queue, one command buffer
//   two queues: A|B, A|A, B|B                         committed back to back, one per queue
//   one queue, two command buffers: A,B               the control: the same commits on a single queue
//   one queue, one encoder, serial: A,B               the control inside one command buffer
//   one queue, one encoder, MTLDispatchTypeConcurrent: A,B
// For each pair: each one's own time, the time from the first start to the last end ("together"), and the
// overlap: how much of the shorter one's time the two were both on the GPU, in percent (two command buffers),
// or 100 * (A alone + B alone - together) / min(A alone, B alone) for one encoder.
// "together" near max(A, B): they ran at once; near A + B: one after the other.
//
// On an M1 Max (21 December 2026, three runs of 40, medians): alone A 2.83 ms, N 3.00; two queues A|N 3.03 together
// (overlap 100 %); one queue with two command buffers 5.76 (0 %); one encoder, serial 5.83; one encoder with
// MTLDispatchTypeConcurrent 3.00. So two narrow kernels do run at once, on two queues or in a concurrent encoder, never
// in the order of one queue. A|A on two queues took 10.5 ms (both read one 64 MiB table), 2.81 in a concurrent encoder.
//
// Build and run (under a minute):
//   clang -fobjc-arc -O2 -framework Metal -framework Foundation tools/metal/gpu-overlap/probe.m -o /tmp/gpu-overlap
//   /tmp/gpu-overlap [target_ms=3] [reps=40]
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>

static NSString *const SOURCE = @""
"#include <metal_stdlib>\n"
"using namespace metal;\n"
"struct Args { uint steps; uint mask; };\n"
"kernel void chase(device uint *table [[buffer(0)]], device uint *out [[buffer(1)]], constant Args &a [[buffer(2)]],\n"
"                  uint3 id [[thread_position_in_grid]]) {\n"
"    uint i = (id.x * 2654435761u) & a.mask;\n"
"    uint sum = 0;\n"
"    for (uint s = 0; s < a.steps; s++) { i = table[i] & a.mask; sum += i; }\n"
"    out[id.x] = sum;\n"
"}\n"
"kernel void arith(device float *out [[buffer(1)]], constant Args &a [[buffer(2)]],\n"
"                  uint3 id [[thread_position_in_grid]]) {\n"
"    float x = float(id.x & 1023u) * 0.001f + 0.5f, y = float(id.y & 1023u) * 0.001f + 0.25f;\n"
"    for (uint s = 0; s < a.steps; s++) { x = fract(x * 1.6180339f + y); y = sqrt(y * x + 0.37f) - floor(y); }\n"
"    out[id.y * 1024u + id.x] = x + y;\n"
"}\n";

typedef struct { uint32_t steps, mask; } Args;

enum { THREADS_A = 256, TABLE_WORDS = 1 << 24 /* 64 MiB */, GRID_B = 1024, THREADS_N = 2048, GROUP_N = 256 };

typedef struct {
    __unsafe_unretained id<MTLComputePipelineState> pipeline;
    __unsafe_unretained id<MTLBuffer> table, out, args;
    MTLSize grid, group;
} Work;

static void encode(id<MTLComputeCommandEncoder> e, Work w) {
    [e setComputePipelineState:w.pipeline];
    if (w.table) [e setBuffer:w.table offset:0 atIndex:0];
    [e setBuffer:w.out offset:0 atIndex:1];
    [e setBuffer:w.args offset:0 atIndex:2];
    [e dispatchThreads:w.grid threadsPerThreadgroup:w.group];
}

static id<MTLCommandBuffer> buffer_of(id<MTLCommandQueue> q, Work w) {
    id<MTLCommandBuffer> b = [q commandBuffer];
    id<MTLComputeCommandEncoder> e = [b computeCommandEncoder];
    encode(e, w);
    [e endEncoding];
    return b;
}

static int by_value(const void *a, const void *b) { double x = *(const double *)a, y = *(const double *)b; return (x > y) - (x < y); }
static double median(double *v, int n) { qsort(v, n, sizeof *v, by_value); return n % 2 ? v[n / 2] : (v[n / 2 - 1] + v[n / 2]) / 2; }

static double alone_ms(id<MTLCommandQueue> q, Work w, int reps) {
    double t[reps];
    for (int i = 0; i < reps; i++) {
        id<MTLCommandBuffer> b = buffer_of(q, w);
        [b commit];
        [b waitUntilCompleted];
        if (b.error) { fprintf(stderr, "command buffer error: %s\n", b.error.localizedDescription.UTF8String); exit(1); }
        t[i] = (b.GPUEndTime - b.GPUStartTime) * 1e3;
    }
    return median(t, reps);
}

// Sizes w's steps so that alone it takes about `target` ms.
static void size_to(id<MTLCommandQueue> q, Work w, double target) {
    Args *a = w.args.contents;
    a->steps = 64;
    for (int round = 0; round < 12; round++) {
        double ms = alone_ms(q, w, 5);
        if (ms > target * 0.9 && ms < target * 1.1) break;
        double scale = target / (ms > 0.01 ? ms : 0.01);
        if (scale > 8) scale = 8;
        uint32_t next = (uint32_t)(a->steps * scale);
        a->steps = next < 1 ? 1 : next;
    }
}

typedef struct { double a, b, together, overlap; } Pair;

// Two command buffers committed back to back, on q1 and q2 (the same queue: the control).
static Pair pair_ms(id<MTLCommandQueue> q1, id<MTLCommandQueue> q2, Work wa, Work wb, int reps) {
    double ta[reps], tb[reps], tt[reps], to[reps];
    for (int i = 0; i < reps; i++) {
        id<MTLCommandBuffer> a = buffer_of(q1, wa), b = buffer_of(q2, wb);
        // (Alternating which goes first, so that neither is always the one that waits.)
        if (i % 2) { [b commit]; [a commit]; } else { [a commit]; [b commit]; }
        [a waitUntilCompleted];
        [b waitUntilCompleted];
        double as = a.GPUStartTime, ae = a.GPUEndTime, bs = b.GPUStartTime, be = b.GPUEndTime;
        ta[i] = (ae - as) * 1e3;
        tb[i] = (be - bs) * 1e3;
        tt[i] = (fmax(ae, be) - fmin(as, bs)) * 1e3;
        double both = fmin(ae, be) - fmax(as, bs), shorter = fmin(ae - as, be - bs);
        to[i] = shorter > 0 ? 100 * fmax(both, 0) / shorter : 0;
    }
    return (Pair){median(ta, reps), median(tb, reps), median(tt, reps), median(to, reps)};
}

// One command buffer, one encoder of the dispatch type given, both dispatches.
static double one_encoder_ms(id<MTLCommandQueue> q, Work wa, Work wb, MTLDispatchType type, int reps) {
    double t[reps];
    for (int i = 0; i < reps; i++) {
        id<MTLCommandBuffer> b = [q commandBuffer];
        id<MTLComputeCommandEncoder> e = [b computeCommandEncoderWithDispatchType:type];
        encode(e, wa);
        encode(e, wb);
        [e endEncoding];
        [b commit];
        [b waitUntilCompleted];
        t[i] = (b.GPUEndTime - b.GPUStartTime) * 1e3;
    }
    return median(t, reps);
}

int main(int argc, char **argv) {
    @autoreleasepool {
        double target = argc > 1 ? atof(argv[1]) : 3.0;
        int reps = argc > 2 ? atoi(argv[2]) : 40;
        if (target <= 0 || reps < 3 || reps > 1000) { fprintf(stderr, "usage: %s [target_ms=3] [reps=40]\n", argv[0]); return 2; }
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (!device) { fprintf(stderr, "no Metal device\n"); return 1; }
        NSError *error = nil;
        id<MTLLibrary> library = [device newLibraryWithSource:SOURCE options:nil error:&error];
        if (!library) { fprintf(stderr, "library: %s\n", error.localizedDescription.UTF8String); return 1; }
        id<MTLComputePipelineState> chase = [device newComputePipelineStateWithFunction:[library newFunctionWithName:@"chase"] error:&error];
        id<MTLComputePipelineState> arith = [device newComputePipelineStateWithFunction:[library newFunctionWithName:@"arith"] error:&error];
        if (!chase || !arith) { fprintf(stderr, "pipeline: %s\n", error.localizedDescription.UTF8String); return 1; }

        // Each workload its own buffers (two of each, for A|A and B|B): nothing shared, so nothing orders them.
        id<MTLBuffer> table = [device newBufferWithLength:TABLE_WORDS * 4 options:MTLResourceStorageModeShared];
        uint32_t *words = table.contents, seed = 12345;
        for (uint32_t i = 0; i < TABLE_WORDS; i++) { seed = seed * 1664525u + 1013904223u; words[i] = seed >> 4; }
        Work a[2], b[2], n[2];
        NSMutableArray *keep = [NSMutableArray array];
        for (int k = 0; k < 2; k++) {
            id<MTLBuffer> out_a = [device newBufferWithLength:THREADS_A * 4 options:MTLResourceStorageModeShared];
            id<MTLBuffer> args_a = [device newBufferWithLength:sizeof(Args) options:MTLResourceStorageModeShared];
            id<MTLBuffer> out_b = [device newBufferWithLength:GRID_B * GRID_B * 4 options:MTLResourceStorageModePrivate];
            id<MTLBuffer> args_b = [device newBufferWithLength:sizeof(Args) options:MTLResourceStorageModeShared];
            // (A|A reads one table: a read by both orders nothing.)
            id<MTLBuffer> out_n = [device newBufferWithLength:THREADS_N * 4 options:MTLResourceStorageModePrivate];
            id<MTLBuffer> args_n = [device newBufferWithLength:sizeof(Args) options:MTLResourceStorageModeShared];
            [keep addObjectsFromArray:@[out_a, args_a, out_b, args_b, out_n, args_n]];
            n[k] = (Work){arith, nil, out_n, args_n, MTLSizeMake(THREADS_N, 1, 1), MTLSizeMake(GROUP_N, 1, 1)};
            ((Args *)args_a.contents)->mask = TABLE_WORDS - 1;
            a[k] = (Work){chase, table, out_a, args_a, MTLSizeMake(THREADS_A, 1, 1), MTLSizeMake(64, 1, 1)};
            b[k] = (Work){arith, nil, out_b, args_b, MTLSizeMake(GRID_B, GRID_B, 1), MTLSizeMake(8, 8, 1)};
        }
        id<MTLCommandQueue> q1 = [device newCommandQueue], q2 = [device newCommandQueue];

        // Warm up, then size each to the target and give its twin the same steps.
        alone_ms(q1, a[0], 5);
        alone_ms(q1, b[0], 5);
        size_to(q1, a[0], target);
        size_to(q1, b[0], target);
        alone_ms(q1, n[0], 5);
        size_to(q1, n[0], target);
        ((Args *)n[1].args.contents)->steps = ((Args *)n[0].args.contents)->steps;
        ((Args *)a[1].args.contents)->steps = ((Args *)a[0].args.contents)->steps;
        ((Args *)b[1].args.contents)->steps = ((Args *)b[0].args.contents)->steps;

        double alone_a = alone_ms(q1, a[0], reps), alone_b = alone_ms(q1, b[0], reps), alone_n = alone_ms(q1, n[0], reps);
        printf("device: %s; target %.1f ms, %d repetitions, medians; GPU time of command buffers\n", device.name.UTF8String, target, reps);
        printf("A chase: %d threads, %u dependent reads each over a %d MiB table; B arith: %dx%d threads, %u steps each\n",
               THREADS_A, ((Args *)a[0].args.contents)->steps, TABLE_WORDS * 4 >> 20, GRID_B, GRID_B, ((Args *)b[0].args.contents)->steps);
        printf("N narrow arith: %d threads in groups of %d, %u steps each\n", THREADS_N, GROUP_N, ((Args *)n[0].args.contents)->steps);
        printf("\n%-44s %9s %9s %10s %10s\n", "case", "first ms", "second ms", "together", "overlap %");
        printf("%-44s %9.2f %9s %10s %10s\n", "alone A", alone_a, "-", "-", "-");
        printf("%-44s %9.2f %9s %10s %10s\n", "alone B", alone_b, "-", "-", "-");
        printf("%-44s %9.2f %9s %10s %10s\n", "alone N", alone_n, "-", "-", "-");
        struct { const char *name; __unsafe_unretained id<MTLCommandQueue> x, y; Work wa, wb; } pairs[] = {
            {"two queues: A | N", q1, q2, a[0], n[0]},
            {"two queues: N | N", q1, q2, n[0], n[1]},
            {"one queue, two command buffers: A, N", q1, q1, a[0], n[0]},
            {"one queue, two command buffers: N, N", q1, q1, n[0], n[1]},
            {"two queues: A | B", q1, q2, a[0], b[0]},
            {"two queues: A | A", q1, q2, a[0], a[1]},
            {"two queues: B | B", q1, q2, b[0], b[1]},
            {"one queue, two command buffers: A, B", q1, q1, a[0], b[0]},
            {"one queue, two command buffers: A, A", q1, q1, a[0], a[1]},
        };
        for (size_t i = 0; i < sizeof pairs / sizeof *pairs; i++) {
            Pair p = pair_ms(pairs[i].x, pairs[i].y, pairs[i].wa, pairs[i].wb, reps);
            printf("%-44s %9.2f %9.2f %10.2f %10.0f\n", pairs[i].name, p.a, p.b, p.together, p.overlap);
        }
        struct { const char *name; MTLDispatchType type; Work wa, wb; double x, y; } encoders[] = {
            {"one encoder, serial: A, N", MTLDispatchTypeSerial, a[0], n[0], alone_a, alone_n},
            {"one encoder, concurrent: A, N", MTLDispatchTypeConcurrent, a[0], n[0], alone_a, alone_n},
            {"one encoder, serial: N, N", MTLDispatchTypeSerial, n[0], n[1], alone_n, alone_n},
            {"one encoder, concurrent: N, N", MTLDispatchTypeConcurrent, n[0], n[1], alone_n, alone_n},
            {"one encoder, serial: A, B", MTLDispatchTypeSerial, a[0], b[0], alone_a, alone_b},
            {"one encoder, concurrent: A, B", MTLDispatchTypeConcurrent, a[0], b[0], alone_a, alone_b},
            {"one encoder, serial: A, A", MTLDispatchTypeSerial, a[0], a[1], alone_a, alone_a},
            {"one encoder, concurrent: A, A", MTLDispatchTypeConcurrent, a[0], a[1], alone_a, alone_a},
        };
        for (size_t i = 0; i < sizeof encoders / sizeof *encoders; i++) {
            double t = one_encoder_ms(q1, encoders[i].wa, encoders[i].wb, encoders[i].type, reps);
            double saved = 100 * (encoders[i].x + encoders[i].y - t) / fmin(encoders[i].x, encoders[i].y);
            printf("%-44s %9s %9s %10.2f %10.0f\n", encoders[i].name, "-", "-", t, saved);
        }
        printf("\nreading: together near the longer of the two = they ran at once (overlap near 100); near their sum = one after the other (near 0).\n");
        printf("a pair's own times longer than alone = they ran at once and shared the GPU: then compare together with the sum of the alone times.\n");
    }
    return 0;
}
