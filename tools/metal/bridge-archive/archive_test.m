// The bridge's pipeline archive (VICTORY_METAL_CACHE), without the game: loads victory_metal.so in this
// process, calls its init (0) and make_pipeline (6) for each DXIL compute program given, and exits, so the
// bridge's save at exit runs. Run it twice on one cache folder: the first run builds, adds and saves; the
// second finds every pipeline in the archive. The bridge's own "pipeline archive" line says so (stderr).
// Usage: archive_test <victory_metal.so> <abi> <program.dxil>...
#import <Foundation/Foundation.h>
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <stdatomic.h>

typedef uint64_t u64;
typedef long (*call)(void *);
struct init_args { u64 abi, ok, completion, errors, gpu_ns, max_buffer, working_set, unified, max_samplers; char name[64]; char err[128]; };
struct pipeline_args { u64 kind, dxil, len, ok, handle, threads_x, threads_y, threads_z, convert_us, build_us; char err[256]; };

int main(int argc, char **argv)
{
    if (argc < 4) { fprintf(stderr, "usage: archive_test <victory_metal.so> <abi> <program.dxil>...\n"); return 2; }
    void *so = dlopen(argv[1], RTLD_NOW);
    if (!so) { fprintf(stderr, "dlopen: %s\n", dlerror()); return 1; }
    const call *funcs = dlsym(so, "__wine_unix_call_funcs");
    if (!funcs) { fprintf(stderr, "no __wine_unix_call_funcs\n"); return 1; }
    static u64 completion, errors, gpu_ns;
    struct init_args ia = {.abi = strtoull(argv[2], NULL, 0), .completion = (u64)&completion, .errors = (u64)&errors, .gpu_ns = (u64)&gpu_ns};
    funcs[0](&ia);
    if (!ia.ok) { fprintf(stderr, "init: %s\n", ia.err); return 1; }
    printf("device %s\n", ia.name);
    // ARCHIVE_TEST_THREADS=<n>: the programs made from n threads at once, as the game's pipeline workers do.
    int threads = getenv("ARCHIVE_TEST_THREADS") ? atoi(getenv("ARCHIVE_TEST_THREADS")) : 1;
    __block _Atomic int made = 0;
    __block _Atomic int next = 3;
    dispatch_apply((size_t)(threads > 0 ? threads : 1), dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^(size_t t) {
        (void)t;
        for (int i; (i = atomic_fetch_add(&next, 1)) < argc;) {
            NSData *d = [NSData dataWithContentsOfFile:@(argv[i])];
            if (!d) { fprintf(stderr, "%s: not read\n", argv[i]); continue; }
            struct pipeline_args pa = {.kind = 0, .dxil = (u64)d.bytes, .len = d.length};
            funcs[6](&pa);
            if (!pa.handle || argc < 40)
                printf("%s: %s, convert %llu us, build %llu us%s%s\n", argv[i], pa.handle ? "made" : "FAILED",
                       pa.convert_us, pa.build_us, pa.err[0] ? ": " : "", pa.err);
            if (pa.handle) atomic_fetch_add(&made, 1);
        }
    });
    printf("made %d of %d\n", made, argc - 3);
    // ARCHIVE_TEST_SLEEP=<s>: stays that long before exiting (the bridge's own saves, 8 s after an add).
    if (getenv("ARCHIVE_TEST_SLEEP")) sleep((unsigned)atoi(getenv("ARCHIVE_TEST_SLEEP")));
    return made == argc - 3 ? 0 : 1;
}
