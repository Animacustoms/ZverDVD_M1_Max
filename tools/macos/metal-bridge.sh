#!/bin/sh
# Builds the bridge to Metal for VICTORY_GPU=metal (crates/victory-gpu/src/metal):
#   tools/macos/metal-bridge.sh OUTPUT_DIR WINDOWS_CC
# It writes OUTPUT_DIR/x86_64-unix/victory_metal.so, an x86_64 macOS library
# that calls Metal, and OUTPUT_DIR/x86_64-windows/victory_metal.dll, a PE stub
# marked as a Wine builtin DLL. Wine loads the stub with the library as its
# unix side when OUTPUT_DIR is on WINEDLLPATH. VIctory loads the stub by its
# full path (VICTORY_METAL_DLL) or from beside victory.exe; Wine then loads
# the WINEDLLPATH copy and binds the library to it.
#
# WINDOWS_CC is the llvm-mingw clang for x86_64-w64-mingw32. The sources are
# kept here because the repository's asset policy allows shell scripts but
# not C or Objective-C files. The library is x86_64 because victory.exe runs
# under Rosetta: one process, one architecture. macOS 15 is the floor: the
# backend keeps all its memory resident through one MTLResidencySet.
set -e
out="$1"
cc="$2"
[ -n "$out" ] && [ -n "$cc" ] || { echo "usage: $0 OUTPUT_DIR WINDOWS_CC" >&2; exit 2; }
mkdir -p "$out/x86_64-unix" "$out/x86_64-windows"
so="$out/x86_64-unix/victory_metal.so"
dll="$out/x86_64-windows/victory_metal.dll"

# The Objective-C source goes to clang in parts, in order, as one text: the
# profiler's Mach looks (VICTORY_PROFILE_MACH) are kept in
# metal-bridge-mach.sh so that each script stays under the asset policy's
# size limit; what clang reads is the same, byte for byte.
here=$(dirname "$0")
{
cat <<'OBJC'
// The unix side of VIctory's Metal backend. Wine calls these entries from
// victory.exe through ntdll's __wine_unix_call with one argument pointer, on
// the calling thread's unix stack (1 MiB). Every argument struct holds only
// 64-bit words and byte arrays, so Win64 and SysV lay it out alike; the Rust
// side (crates/victory-gpu/src/metal/bridge.rs) declares the same structs.
//
// Objects are handed to the PE side as handles: a retained pointer as a
// 64-bit word, released by the release entry. Both halves share one address
// space, so the PE side's memory (command streams, argument bytes, uploads)
// is read here in place.
#import <Metal/Metal.h>
#import <MetalFX/MetalFX.h>
#include <sys/stat.h>
#import <QuartzCore/QuartzCore.h>
#import <QuartzCore/CAMetalLayer.h>
#import <ImageIO/ImageIO.h>
#include <CommonCrypto/CommonDigest.h>
#include <dlfcn.h>
#include <math.h>
#include <stdlib.h>
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <mach/mach_vm.h>
#include <malloc/malloc.h>
#include <libproc.h>
#include <os/lock.h>
#include <pthread.h>
#include <pthread/qos.h>

#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/sysctl.h>

// VICTORY_ENV_READS=1 (log only, off by default; victory-hle's env_reads.rs is the program's side): which variables the
// library asks for. Every getenv below goes through env_read: without the switch one load of a flag and the real
// getenv. With it a name of ours (VICTORY_*, WINE*) is noted the first time with whether it was set, and counted; a
// summary is written 240 s after the first read (a run is often ended by killing the process), with the names set and
// not read by the library, and a name first read after it is said at once.
extern char **environ;
static struct { char name[56]; char value[40]; int set; long reads; } env_names[512];
static int env_count, env_summed;
static long env_not_noted; // reads of names the list had no room for (512 names, 55 characters)
static os_unfair_lock env_lock = OS_UNFAIR_LOCK_INIT;
static void *env_summary(void *unused)
{
    (void)unused;
    sleep(240);
    os_unfair_lock_lock(&env_lock);
    env_summed = 1;
    fprintf(stderr, "victory_metal: env reads (VICTORY_ENV_READS): bridge read %d names; reads not noted (no room, or a name over 55 characters) %ld\n", env_count, env_not_noted);
    for (int i = 0; i < env_count; i++) {
        if (env_names[i].set) fprintf(stderr, "victory_metal: env read: %s set=\"%s\" reads=%ld by=bridge\n", env_names[i].name, env_names[i].value, env_names[i].reads);
        else fprintf(stderr, "victory_metal: env read: %s unset reads=%ld by=bridge\n", env_names[i].name, env_names[i].reads);
    }
    for (char **e = environ; e && *e; e++) {
        if (strncmp(*e, "VICTORY_", 8) != 0 && strncmp(*e, "WINE", 4) != 0) continue;
        const char *eq = strchr(*e, '=');
        size_t n = eq ? (size_t)(eq - *e) : strlen(*e);
        int read = 0;
        for (int i = 0; i < env_count && !read; i++) read = strlen(env_names[i].name) == n && strncmp(env_names[i].name, *e, n) == 0;
        if (!read) fprintf(stderr, "victory_metal: env set but not read by the bridge: %.120s\n", *e);
    }
    os_unfair_lock_unlock(&env_lock);
    return NULL;
}
static char *env_read(const char *name)
{
    static _Atomic int on = -1;
    char *value = getenv(name);
    int now = atomic_load(&on);
    if (now < 0) {
        const char *v = getenv("VICTORY_ENV_READS");
        now = v && strcmp(v, "1") == 0;
        int unknown = -1;
        if (atomic_compare_exchange_strong(&on, &unknown, now) && now) {
            pthread_t t;
            fprintf(stderr, "victory_metal: VICTORY_ENV_READS=1: the variables the library reads are noted; a summary in 240 s\n");
            if (pthread_create(&t, NULL, env_summary, NULL) == 0) pthread_detach(t);
        }
    }
    if (!now || (strncmp(name, "VICTORY_", 8) != 0 && strncmp(name, "WINE", 4) != 0)) return value;
    os_unfair_lock_lock(&env_lock);
    int i = 0;
    while (i < env_count && strcmp(env_names[i].name, name) != 0) i++;
    if (i < env_count) {
        env_names[i].reads++;
    } else if (env_count < 512 && strlen(name) < sizeof env_names[0].name) {
        strcpy(env_names[i].name, name);
        env_names[i].set = value != NULL;
        snprintf(env_names[i].value, sizeof env_names[i].value, "%s", value ? value : "");
        env_names[i].reads = 1;
        env_count++;
        if (env_summed) fprintf(stderr, "victory_metal: env read after the summary: %s %s by=bridge\n", name, value ? "set" : "unset");
    } else {
        env_not_noted++;
    }
    os_unfair_lock_unlock(&env_lock);
    return value;
}
#define getenv env_read

// VICTORY_METAL_QOS=1: a thread that submits or presents is raised to the user-interactive class once, so macOS
// keeps it on the performance cores (Wine gives the title's threads Mach priorities that let them drift to the
// efficiency cores). Off by default.
static void fast_cores(void)
{
    static int on = -1;
    static __thread int done;
    if (on < 0) { const char *e = getenv("VICTORY_METAL_QOS"); on = e && strcmp(e, "0") != 0; }
    if (!on || done) return;
    done = 1;
    int r = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    static _Atomic int told;
    if (atomic_fetch_add(&told, 1) < 4) fprintf(stderr, "victory_metal: thread raised to user-interactive (VICTORY_METAL_QOS): %s\n", r ? strerror(r) : "ok");
}
#include <unistd.h>

typedef uint32_t NTSTATUS;
typedef uint64_t u64;

// Raised whenever an entry, an argument struct or a stream command changes.
#define ABI 53

static id<MTLDevice> device;
static id<MTLCommandQueue> queue;

// VICTORY_MEMORY_LEDGER=1 (off by default; a log line only, nothing behaves otherwise): the device memory the
// bridge makes outside the title's wraps, sections, textures and heap pools, by kind (`lg_v`), and the memory that
// only shows as the device's growth while an object is made (pipelines, the upscaler, the pipeline archives); read by
// the ledger call (26), which VIctory's line adds to what it knows (victory-gpu `metal::ledger`). `lg_seq` moves
// before and after every allocation or free of a buffer, texture or heap here, so a pipeline's making that saw it
// move counts as unmeasured, not as a size. The other counts are a few atomic adds where memory is made, always on.
enum { LG_RING, LG_SCRATCH, LG_HELPERS, LG_UPSCALE, LG_UPSCALE_N, LG_UPSCALE_CLEAN, LG_FG,
       LG_PIPE_BYTES, LG_PIPE_N, LG_PIPE_SAMPLES, LG_RING_FRAME_MOST, LG_RING_FRAMES, LG_RING_UNITS, LG_N };
static _Atomic u64 lg_v[LG_N];
static _Atomic u64 lg_seq;
static int lg_on(void)
{
    static int on = -1;
    if (on < 0) { const char *v = getenv("VICTORY_MEMORY_LEDGER"); on = v && v[0] && strcmp(v, "0") != 0; }
    return on;
}
// Before and after an allocation or a free that the device's size shows.
static inline void lg_mark(void) { if (lg_on()) atomic_fetch_add_explicit(&lg_seq, 1, memory_order_relaxed); }
static inline void lg_add(int k, id<MTLResource> r) { if (r) atomic_fetch_add_explicit(&lg_v[k], r.allocatedSize, memory_order_relaxed); }
static inline void lg_sub(int k, id<MTLResource> r) { if (r) atomic_fetch_sub_explicit(&lg_v[k], r.allocatedSize, memory_order_relaxed); }
// A buffer of the bridge's own, counted under kind `k`.
static id<MTLBuffer> lg_buffer(int k, NSUInteger len, MTLResourceOptions o)
{
    lg_mark();
    id<MTLBuffer> b = [device newBufferWithLength:len options:o];
    lg_mark();
    lg_add(k, b);
    return b;
}
// The process's memory as the kernel counts it (TASK_VM_INFO) and the device's allocated size, at one moment.
enum { LS_DEVICE, LS_FOOTPRINT, LS_RESIDENT, LS_COMPRESSED, LS_INTERNAL, LS_EXTERNAL, LS_GRAPHICS, LS_GRAPHICS_COMPRESSED,
       LS_GRAPHICS_NOFOOTPRINT, LS_SWAPINS, LS_DECOMPRESSIONS, LS_FOOTPRINT_PEAK, LS_RESIDENT_PEAK, LS_WHEN_NS, LS_N };
static u64 now_ns(void);
static void lg_snap(u64 out[LS_N])
{
    memset(out, 0, LS_N * sizeof(u64));
    out[LS_DEVICE] = device ? device.currentAllocatedSize : 0;
    task_vm_info_data_t vi;
    mach_msg_type_number_t n = TASK_VM_INFO_COUNT;
    memset(&vi, 0, sizeof vi);
    if (task_info(mach_task_self(), TASK_VM_INFO, (task_info_t)&vi, &n) == KERN_SUCCESS) {
        out[LS_FOOTPRINT] = vi.phys_footprint;
        out[LS_RESIDENT] = vi.resident_size;
        out[LS_COMPRESSED] = vi.compressed;
        out[LS_INTERNAL] = vi.internal;
        out[LS_EXTERNAL] = vi.external;
        // (The ledger fields come with revision 3, swap-ins with 6: zero where the kernel gave fewer words.)
        if (n >= TASK_VM_INFO_REV3_COUNT) {
            out[LS_GRAPHICS] = (u64)vi.ledger_tag_graphics_footprint;
            out[LS_GRAPHICS_COMPRESSED] = (u64)vi.ledger_tag_graphics_footprint_compressed;
            out[LS_GRAPHICS_NOFOOTPRINT] = (u64)vi.ledger_tag_graphics_nofootprint;
            out[LS_FOOTPRINT_PEAK] = (u64)vi.ledger_phys_footprint_peak;
        }
        if (n >= TASK_VM_INFO_REV5_COUNT) out[LS_DECOMPRESSIONS] = (u64)(uint32_t)vi.decompressions;
        if (n >= TASK_VM_INFO_REV6_COUNT) out[LS_SWAPINS] = (u64)vi.ledger_swapins;
        out[LS_RESIDENT_PEAK] = vi.resident_size_peak;
    }
    out[LS_WHEN_NS] = now_ns();
}
// Moments the ledger call hands on: the device made (before its queue), before the pipeline archives are loaded,
// after; and how many archive files and bytes were loaded (`init_cache`).
static u64 lg_at_device[LS_N], lg_before_archives[LS_N], lg_after_archives[LS_N];
// The upscaler's making (one at a time, on a queue of its own): the sequence and device size before it.
static u64 lg_up_seq, lg_up_dev;
// The scratch ring's bytes the GPU took between two presents (defined with the ring).
static void lg_present_ring(void);
static id<MTLSharedEvent> event;
// Every resource is untracked, so Metal orders nothing by itself: every
// encoder waits for this fence when it starts and updates it when it ends,
// which keeps all work on the queue in order (to be relaxed later).
static id<MTLFence> fence;
// VICTORY_METAL_RR_FRAG_WAIT=3: a second fence that only compute and blit encoders update (never a render pass), so
// a pass prep encoder after a render pass can wait for the compute and blit work before that pass, not for the pass.
static id<MTLFence> gfence;
// VICTORY_METAL_MESH_PULL: a third fence, which a render pass with pulled draws updates after its vertex stage and the
// next pulled draws' kernels wait for: what they write to the scratch ring may take the place of what that pass's
// vertex stage read (its fragment stage reads none of it, so that still overlaps). Made with the ring.
// Two of them, for VICTORY_METAL_MESH_PULL_AHEAD=1: pulled pass i (counted by `pull_seq`) has fence i & 1, so its
// kernels wait for the vertex stage of pulled pass i - 2 and run beside that of pass i - 1, whose place in the ring
// the prep keeps theirs out of: two passes' places are live at most, however many command buffers are in flight.
// Without the switch every pass has fence 0 (the kernels wait for the pass before, as they did).
// `pfence_armed`: a pass updated the fence since a kernels' encoder last waited for it (or since it was made); an
// encoder waits only for an armed one. All of it under the submit lock.
static id<MTLFence> pfence[2];
static int pfence_armed[2];
static u64 pull_seq;
static id<MTLResidencySet> residency;
static os_unfair_lock residency_lock = OS_UNFAIR_LOCK_INIT;
static int residency_dirty;
// Whether an allocation was added since the set was last asked for residency (`requestResidency`), under the
// residency lock. A commit does not clear it: the background commit (VICTORY_METAL_ASYNC_RESIDENCY) used to
// clear `residency_dirty` alone, and the next submit, finding the set clean, then never asked for the new
// allocations (submit asked only with its own commit). With VICTORY_METAL_RESIDENCY_BATCH=1 whoever commits
// asks too, and submit asks whenever this is still set.
static int residency_unrequested;
// VICTORY_METAL_RESIDENCY_BATCH=1: released allocations leave the residency set in batches (at most
// twice a second, kept alive until then) instead of each forcing a commit of the whole set at the next
// submit, and a commit asks for residency at once rather than at the GPU's first use.
static NSMutableArray *res_pending_remove;
static u64 res_last_flush;
static _Atomic u64 res_commits, res_commit_ns;
// Views and textures over a buffer let go, which were never in the set: not asked to leave it (the periodic line).
static _Atomic u64 res_views_out;
static int res_batch(void) { static int on = -1; if (on < 0) { const char *v = getenv("VICTORY_METAL_RESIDENCY_BATCH"); on = v && strcmp(v, "1") == 0; } return on; }
static int detach_on(void);
static void keep_resident(void);
static void retire(id object);
// Metal IR (converted MTLLibrary + reflection) and MTLBinaryArchive disk cache.
static NSString *ir_cache_dir;
static NSString *archive_path;
static NSMutableDictionary<NSString *, NSArray *> *ir_cache;
static os_unfair_lock ir_cache_lock = OS_UNFAIR_LOCK_INIT;
static id<MTLBinaryArchive> binary_archive;
static pthread_rwlock_t archive_lock = PTHREAD_RWLOCK_INITIALIZER;
static dispatch_queue_t archive_save_queue;
static _Atomic u64 archive_dirty_count, archive_save_scheduled, archive_save_soon;
static int gpu_family;
static id<MTLBuffer> ambient_cells, ambient_points;
// VICTORY_METAL_AMBIENT_OPT (`ambient_opt`): the depth cache's pipelines and buffer, the shading pass's groups 32x32.
static id<MTLBuffer> ambient_depth;
static id<MTLComputePipelineState> ambient_cached_gather, ambient_cached_raise;
static int ambient_large_groups;

// VICTORY_METAL_MSC_APPLE10_FLAGS=1 (a probe, off by default): the converter's compatibility
// flags below Apple 10 (LOD bias 8, sample NaN to zero 32, 0x100) are left out, as on an
// M5, whose picture is right where an M2 Pro's world arrives black. Its own cache folder.
static int apple10_flags(void) { static int on = -1; if (on < 0) { const char *v = getenv("VICTORY_METAL_MSC_APPLE10_FLAGS"); on = v && strcmp(v, "1") == 0; } return on; }
// VICTORY_METAL_MSC_COHERENT=0 (a probe, default 1): the converter leaves `globallycoherent` UAVs as ordinary
// ones (IRCompilerSupportGloballyCoherent false), to measure what device coherence costs. Not exact: groups that
// hand data to each other through device memory may read stale values. Its own cache folder (`-c0`) and its own
// IR cache keys, so programs converted either way never mix; the default keeps today's folder.
static int msc_coherent(void) { static int on = -1; if (on < 0) { const char *v = getenv("VICTORY_METAL_MSC_COHERENT"); on = !(v && strcmp(v, "0") == 0); } return on; }
// VICTORY_METAL_MSC_FLAGS=<value> (strtoull base 0) sets the whole mask, over VICTORY_METAL_MSC_APPLE10_FLAGS: its
// own cache folder (`-m<mask>`) and IR cache keys; without it, the mask and keys are today's.
static int msc_flags_set(uint64_t *mask)
{
    static int set = -1;
    static uint64_t value;
    if (set < 0) {
        const char *v = getenv("VICTORY_METAL_MSC_FLAGS");
        char *end = NULL;
        set = 0;
        if (v && v[0]) {
            value = strtoull(v, &end, 0);
            set = end && *end == 0;
        }
    }
    if (set && mask) *mask = value;
    return set;
}
static int msc_flags_custom(void) { return msc_flags_set(NULL); }
// VICTORY_MSC_STAGE_FLAGS=1 (off by default until it is measured; from the macbox-gdk fork: 4f37e27, 69f8ec3,
// 7bf7c24 and the converter part of a7b3583): the converter is set up for the program's stage, read from its
// DXIL container (`configure`), not the same for every program. A compute program: no float-to-unorm patch,
// no payload read workaround, and without the mask's bits that act on positions and screen derivatives
// (positions inf to NaN 2, LOD bias 8, position invariance 16). A vertex program converted by itself: the
// same two off, and no LOD bias 8. A pixel program: no payload read workaround, and without 2 and 16. Any
// program: FP64 emulation only where its feature flags name doubles. Mesh and object programs and the halves
// of the converter's geometry emulation keep every setting. Its own cache folder (`-s1`) and IR cache keys, so
// programs converted either way never mix; without it the folder, the keys and the conversions are today's.
static int msc_stage_flags(void) { static int on = -1; if (on < 0) { const char *v = getenv("VICTORY_MSC_STAGE_FLAGS"); on = v && strcmp(v, "1") == 0; } return on; }
// The converter's compatibility flags (needs gpu_family): bounds check 1, positions inf to NaN 2, minimum LOD
// clamp 4, LOD bias 8 (below Apple 10), position invariance 16, sample NaN to zero 32 (below Apple 10),
// D3DMetal's 0x80 and 0x100 (below Apple 10), and 0x600. Logged once.
static uint64_t msc_compat_flags(void)
{
    uint64_t flags = 1 | 2 | 4 | 16 | 0x80 | 0x600;
    if (gpu_family < 1010 && !apple10_flags()) flags |= 8 | 32 | 0x100;
    msc_flags_set(&flags);
    static _Atomic int told;
    if (!atomic_exchange(&told, 1))
        fprintf(stderr, "victory_metal: msc_flags=0x%llx (family %d, VICTORY_METAL_MSC_FLAGS %s)\n",
                (unsigned long long)flags, gpu_family, msc_flags_set(NULL) ? "set" : "unset");
    return flags;
}

static u64 arc_loaded, arc_size, arc_run_done;
static int arc_segs, arc_loaded_n, arc_kept, arc_seg_adds;
static int arc_seg_draws; // whether a render or mesh pipeline was added to this segment
static NSArray *arc_all;
static NSString *arc_root;
static NSMutableArray *arc_pending, *arc_seg_list;
static int arc_new_segment(void);
static void arc_say(int now);
static void save_archive_at_exit(void);
static void init_cache(void)
{
    for (gpu_family = 1010; gpu_family > 1001 && ![device supportsFamily:(MTLGPUFamily)gpu_family]; gpu_family--) {}
    ir_cache = [NSMutableDictionary new];
    if (getenv("VICTORY_METAL_NO_CACHE")) return;
    const char *raw = getenv("VICTORY_METAL_CACHE");
    if (!raw || !raw[0]) raw = getenv("VICTORY_CACHE_DIR");
    if (!raw || !raw[0]) return;
    // Convert Wine Z:\... paths to POSIX /...
    char buf[1024];
    size_t i = 0, o = 0;
    if ((raw[0] == 'Z' || raw[0] == 'z') && raw[1] == ':') i = 2;
    for (; raw[i] && o + 1 < sizeof(buf); i++) buf[o++] = raw[i] == '\\' ? '/' : raw[i];
    buf[o] = 0;
    if (buf[0] != '/') return;
    NSString *base = [NSString stringWithUTF8String:buf];
    NSString *tag = [NSString stringWithFormat:@"metal-cache-v1-f%d%s%s", gpu_family, apple10_flags() ? "-a10" : "",
                     msc_coherent() ? "" : "-c0"];
    if (msc_flags_custom()) tag = [tag stringByAppendingFormat:@"-m%llx", (unsigned long long)msc_compat_flags()];
    if (msc_stage_flags()) tag = [tag stringByAppendingString:@"-s1"];
    NSString *root = [base stringByAppendingPathComponent:tag];
    ir_cache_dir = [root stringByAppendingPathComponent:@"ir"];
    NSError *err = nil;
    if (![[NSFileManager defaultManager] createDirectoryAtPath:ir_cache_dir withIntermediateDirectories:YES attributes:nil error:&err]) {
        ir_cache_dir = nil;
        return;
    }
    archive_save_queue = dispatch_queue_create("victory.metal.archive_save", DISPATCH_QUEUE_SERIAL);
    // Segments: every pipelines*.metallib of the folder is looked in, none is written again; this run's adds
    // go to new ones (arc_new_segment). One archive saved over and over lost all it held at a failed save
    // ("cannot pack", 15 December) and the next save wrote a small file over the large one.
    NSMutableArray *all = [NSMutableArray new];
    if (lg_on()) lg_snap(lg_before_archives);
    for (NSString *f in [[[NSFileManager defaultManager] contentsOfDirectoryAtPath:root error:nil] sortedArrayUsingSelector:@selector(compare:)]) {
        if (![f hasPrefix:@"pipelines"] || ![f hasSuffix:@".metallib"]) continue;
        MTLBinaryArchiveDescriptor *bd = [MTLBinaryArchiveDescriptor new];
        bd.url = [NSURL fileURLWithPath:[root stringByAppendingPathComponent:f]];
        id<MTLBinaryArchive> a = [device newBinaryArchiveWithDescriptor:bd error:&err];
        if (!a) {
            fprintf(stderr, "victory_metal: pipeline archive %s not loaded (%s)\n", f.UTF8String, err.localizedDescription.UTF8String ?: "?");
            continue;
        }
        [all addObject:a];
        arc_loaded_n++;
        arc_loaded += [[[NSFileManager defaultManager] attributesOfItemAtPath:bd.url.path error:nil] fileSize];
    }
    arc_all = all;
    if (lg_on()) lg_snap(lg_after_archives);
    arc_root = root;
    arc_pending = [NSMutableArray new];
    if (arc_new_segment()) {
        atexit(save_archive_at_exit);
        arc_say(1);
    }
}

// The archive's line (VICTORY_METAL_CACHE, the archive only): lookups found or not, adds and the first
// failed add's NSError, saves and the first failed one's, the file's size; at most every 5 s, at a save, at exit.
static u64 now_ns(void);
static _Atomic u64 arc_n[7], arc_said; // hits, misses, added, add failed, saved, save failed, no fragment stage
static int arc_exiting;
static char arc_add_err[400], arc_save_err[400];
static os_unfair_lock arc_err_lock = OS_UNFAIR_LOCK_INIT;
// A new archive for the adds from here on (under the archive's lock, or at the start), with a file of its own.
static int arc_new_segment(void)
{
    id<MTLBinaryArchive> a = [device newBinaryArchiveWithDescriptor:[MTLBinaryArchiveDescriptor new] error:nil];
    if (!a) return 0;
    binary_archive = a;
    archive_path = [arc_root stringByAppendingPathComponent:[NSString stringWithFormat:@"pipelines-%llx-%d-%d.metallib",
                    (unsigned long long)time(NULL), (int)getpid(), arc_segs++]];
    arc_all = [arc_all arrayByAddingObject:a];
    arc_size = 0;
    arc_seg_adds = 0;
    arc_seg_draws = 0;
    arc_seg_list = [NSMutableArray new];
    return 1;
}
static void arc_say(int now)
{
    u64 t = now_ns(), l = atomic_load(&arc_said);
    if (!now && (t - l < 5000000000ull || !atomic_compare_exchange_strong(&arc_said, &l, t))) return;
    if (now) atomic_store(&arc_said, t);
    os_unfair_lock_lock(&arc_err_lock);
    fprintf(stderr, "victory_metal: pipeline archive: loaded %d (%.1f MB), this run's %d; hits %llu, misses %llu; added %llu, add failed %llu (first: %s); "
            "saves %llu, failed %llu (first: %s), smaller than the file %d; %.1f MB saved in this run's; depth only, not in it %llu\n",
            arc_loaded_n, arc_loaded / 1e6, arc_segs, atomic_load(&arc_n[0]), atomic_load(&arc_n[1]), atomic_load(&arc_n[2]), atomic_load(&arc_n[3]),
            arc_add_err[0] ? arc_add_err : "-", atomic_load(&arc_n[4]), atomic_load(&arc_n[5]), arc_save_err[0] ? arc_save_err : "-", arc_kept,
            (arc_run_done + arc_size) / 1e6, atomic_load(&arc_n[6]));
    os_unfair_lock_unlock(&arc_err_lock);
}
static void arc_note(int i, NSError *e)
{
    atomic_fetch_add(&arc_n[i], 1);
    char *to = i == 3 ? arc_add_err : i == 5 ? arc_save_err : NULL;
    if (to && e) {
        os_unfair_lock_lock(&arc_err_lock);
        if (!to[0]) snprintf(to, 400, "%s (%s %ld)", e.localizedDescription.UTF8String ?: "?", e.domain.UTF8String ?: "?", (long)e.code);
        os_unfair_lock_unlock(&arc_err_lock);
    }
    if (i < 4) arc_say(0);
}

static void save_archive_now(void)
{
    if (!binary_archive || !archive_path) return;
    u64 dirty = atomic_exchange(&archive_dirty_count, 0);
    if (!dirty) return;
    // At exit a thread may hold the lock in a build that will not end: 2 s at most, else nothing is saved.
    int k = 0;
    if (!arc_exiting) pthread_rwlock_wrlock(&archive_lock);
    else while (pthread_rwlock_trywrlock(&archive_lock) && k++ < 200) usleep(10000);
    if (k > 200) return;
    // Its own name: a save at exit may run beside one of the queue's.
    static _Atomic u64 seq;
    NSString *tmp = [NSString stringWithFormat:@"%@.tmp.%d.%llu", archive_path, (int)getpid(), atomic_fetch_add(&seq, 1)];
    NSError *err = nil;
    BOOL ok = [binary_archive serializeToURL:[NSURL fileURLWithPath:tmp] error:&err];
    // VICTORY_METAL_ARCHIVE_FAIL=<n>: the n-th save taken as failed (tools/metal/bridge-archive).
    static int fails, failn = -1;
    if (failn < 0) failn = getenv("VICTORY_METAL_ARCHIVE_FAIL") ? atoi(getenv("VICTORY_METAL_ARCHIVE_FAIL")) : 0;
    if (failn && ++fails == failn) ok = 0;
    u64 size = ok ? [[[NSFileManager defaultManager] attributesOfItemAtPath:tmp error:nil] fileSize] : 0;
    // Smaller than the segment's file: the archive lost what it held; that file stays as it is.
    if (ok && size < arc_size) {
        ok = 0;
        arc_kept++;
    }
    if (ok) {
        rename(tmp.UTF8String, archive_path.UTF8String);
        arc_size = size;
        [arc_pending removeAllObjects];
        // 512 adds (about 120 MB of the game's) or 128 MB a segment: a save stops the builds (the lock) for as
        // long as it writes the segment. And one save a segment that holds a render or mesh pipeline: one added
        // after a save that shares a program with those saved fails the next save ("missing 'vertex' stage in
        // pipeline no. ...", "expecting 'fragment' stage ..."; tools/metal/bridge-archive, 17 December: 180 of
        // the 347 later saves of a segment in the game's logs failed, none of the 227 first ones). Compute
        // pipelines do not.
        if (arc_seg_draws || arc_seg_adds >= 512 || size >= 128000000ull) {
            arc_run_done += size;
            arc_new_segment();
        }
    } else {
        unlink(tmp.UTF8String);
        // The pipeline the error names ("pipeline no. 'N'"), as added to this segment (N and N + 1, which of
        // them it counts from is not known).
        NSRange at = [err.localizedDescription rangeOfString:@"pipeline no. '"];
        for (int j = 0; at.location != NSNotFound && j < 2; j++) {
            NSUInteger n = (NSUInteger)[[err.localizedDescription substringFromIndex:NSMaxRange(at)] integerValue] + j;
            if (n >= arc_seg_list.count) break;
            NSString *t = [[arc_seg_list[n] description] stringByReplacingOccurrencesOfString:@"\n" withString:@" "];
            fprintf(stderr, "victory_metal: pipeline archive: add %lu of the segment of %lu: %.1500s\n", (unsigned long)n,
                    (unsigned long)arc_seg_list.count, t.UTF8String);
        }
        // A failed save leaves the archive without what it held: the adds since the last good save go
        // again into a new segment, to be saved at the next save.
        arc_run_done += arc_size;
        if (arc_new_segment() && arc_pending.count) {
            for (id d in arc_pending) {
                if ([d isKindOfClass:[MTLComputePipelineDescriptor class]]) [binary_archive addComputePipelineFunctionsWithDescriptor:d error:nil];
                else if ([d isKindOfClass:[MTLRenderPipelineDescriptor class]]) [binary_archive addRenderPipelineFunctionsWithDescriptor:d error:nil];
                else [binary_archive addMeshRenderPipelineFunctionsWithDescriptor:d error:nil];
                arc_seg_draws |= ![d isKindOfClass:[MTLComputePipelineDescriptor class]];
            }
            atomic_fetch_add(&archive_dirty_count, arc_pending.count);
            arc_seg_adds = (int)arc_pending.count;
            [arc_seg_list addObjectsFromArray:arc_pending];
        }
    }
    pthread_rwlock_unlock(&archive_lock);
    arc_note(ok ? 4 : 5, err);
    arc_say(1);
}
// At exit: what is not saved yet (an add less than 8 s before, or fewer than 128 since the last save); twice,
// for the adds a failed save moved to a new segment.
static void save_archive_at_exit(void)
{
    arc_exiting = 1;
    save_archive_now();
    save_archive_now();
    arc_say(1);
}
// After an add, under the archive's lock (`ok` its result, `e` its error, `d` its descriptor): counted, kept
// until the next good save, and the archive to be saved.
static void mark_archive_dirty(void);
static void arc_added(BOOL ok, NSError *e, id d)
{
    arc_note(ok ? 2 : 3, e);
    if (!ok) return;
    [arc_pending addObject:d];
    [arc_seg_list addObject:d];
    arc_seg_adds++;
    arc_seg_draws |= ![d isKindOfClass:[MTLComputePipelineDescriptor class]];
    mark_archive_dirty();
}

static void mark_archive_dirty(void)
{
    u64 n = atomic_fetch_add(&archive_dirty_count, 1) + 1;
    if (!archive_save_queue) return;
    // 128 adds since the last save: one now, even while the one 8 s after an add waits (it held 2422 adds back,
    // 538 MB in one save, 15 December); the queue runs them one after the other.
    if (n >= 128 && atomic_exchange(&archive_save_soon, 1) == 0) {
        dispatch_async(archive_save_queue, ^{
            save_archive_now();
            atomic_store(&archive_save_soon, 0);
        });
    } else if (atomic_exchange(&archive_save_scheduled, 1) == 0) {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 8LL * NSEC_PER_SEC), archive_save_queue, ^{
            save_archive_now();
            atomic_store(&archive_save_scheduled, 0);
        });
    }
}
// Serials are taken and committed under this lock, so they rise in the
// queue's order.
static pthread_mutex_t submit_lock = PTHREAD_MUTEX_INITIALIZER;
static u64 last_serial;
// VICTORY_METAL_ERROR_DETAIL=1 (off by default): a submission's command buffer is made with the encoder execution
// status kept (still without retained references), its encoders are labelled (kind, number in the buffer, why a
// compute encoder was opened, a pass's size) and get a signpost at each pipeline they set, and a failed buffer's
// report names the encoders that faulted or were affected (`report_error`). For finding what a GPU address fault
// came from in one run; the labels and signposts cost a string each, so only with the switch.
static int error_detail(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_ERROR_DETAIL");
        on = v && strcmp(v, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_ERROR_DETAIL=1: a failed command buffer names its faulted and affected encoders\n");
    }
    return on;
}
// VICTORY_METAL_LABELS=1 (off by default): names for a GPU trace (Instruments, xctrace), which otherwise shows
// "main" for every shader and "Compute Command N" for every encoder. A compute pipeline is labelled "c <fnv>" (its
// container's FNV-1a, as VICTORY_METAL_GPU_TIMES logs it) and a compute encoder "e <fnv>" after the first title
// pipeline it sets. A string per encoder, so only with the switch.
static int metal_labels(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_LABELS");
        on = v && strcmp(v, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_LABELS=1: compute pipelines labelled \"c <fnv>\", compute encoders \"e <fnv>\" of their first title pipeline\n");
    }
    return on;
}
// A queue the system has stopped taking submissions from (code 4, "Ignored (for causing prior/excessive GPU
// errors)": after four address faults in one frame every later buffer came back so until the run ended). A
// completed handler notes it (`note_revoked`), only for a buffer of the live queue: `queue_raw` is that queue's
// address, compared and never retained or released, so a handler's thread touches no reference of `queue`
// itself (buffers of a queue already replaced still come back ignored, and must not ask again). The next
// command buffer made under the submit lock makes a new queue and new fences first (`recover_queue_locked`).
static _Atomic int queue_dead;
static _Atomic(void *) queue_raw;
static void recover_queue_locked(void);
static void note_revoked(id<MTLCommandBuffer> done)
{
    if (done.error.code != MTLCommandBufferErrorAccessRevoked) return;
    void *live = atomic_load(&queue_raw);
    if (live && (__bridge void *)done.commandQueue == live) atomic_store(&queue_dead, 1);
}
// PE memory: the last serial the GPU finished, and how many command buffers
// ended in an error.
static _Atomic u64 *completion_word;
// VICTORY_METAL_CPU_TIMES=1: GPU busy time and the idle gaps between one command buffer's end and the next one's start.
static os_unfair_lock gap_lock = OS_UNFAIR_LOCK_INIT;
static double gap_last_end;
static _Atomic u64 gap_busy_ns, gap_idle_ns, gap_big_ns, gap_big_n, gap_cbs;
// The present command buffers' GPU time (not in the PE side's gpu_ns, which sums the title's command buffers).
static _Atomic u64 present_gpu_ns;
// VICTORY_METAL_GPU_BY_PASS (with its table, further on): presents since its last lines, and a command buffer's note.
static _Atomic u64 bp_presents;
static void bp_cb_note(id<MTLCommandBuffer> done);
// What a hole of the GPU, over 1 ms with nothing of ours to run, was spent on: until the title's call that the next
// command buffer is of; from there until it was handed on (its heaps synced, its textures uploaded); until the thread
// that encodes took it; until a present had its drawable (no other has one to wait for); until it was committed; until
// the GPU began. (Where the first two are not known, for work that
// waited for a value or is our own: with the title's.) Every 5 s a line, "gpu holes" (VICTORY_METAL_CPU_TIMES, log only;
// G2 of the 17 December gap review).
enum { HOLE_TITLE, HOLE_PREPARED, HOLE_QUEUED, HOLE_DRAWABLE, HOLE_ENCODED, HOLE_DRIVER, HOLE_PARTS };
static const char *const hole_name[HOLE_PARTS] = {"nothing sent by the title", "preparing the submission", "waiting to be encoded",
                                                  "a present waiting for its drawable", "encoding", "committed, not begun"};
static double hole_ms[HOLE_PARTS], hole_all_ms, hole_longest[1 + HOLE_PARTS], hole_said;
static u64 hole_n, hole_most[HOLE_PARTS];
static double tl_now(void);
// The hole from `from` to `to` (s), before a command buffer of those times (`prepared` 0: not known); under gap_lock.
// Writes the line if it is due.
// `shown`: when a present had its drawable, else 0.
static int hole_note(double from, double to, double prepared, double queued, double encoded, double shown, double committed, char *line, size_t size)
{
    if (queued <= 0 || queued > encoded) queued = encoded;
    if (prepared <= 0 || prepared > queued) prepared = queued;
    const double ends[HOLE_PARTS] = {prepared, queued, encoded, shown > encoded ? shown : encoded, committed, to};
    double at = from, part[HOLE_PARTS];
    int most = 0;
    for (int k = 0; k < HOLE_PARTS; k++) {
        const double end = ends[k] < to ? ends[k] : to;
        part[k] = end > at ? (end - at) * 1e3 : 0;
        if (end > at) at = end;
        if (part[k] > part[most]) most = k;
        hole_ms[k] += part[k];
    }
    hole_most[most]++;
    hole_n++;
    hole_all_ms += (to - from) * 1e3;
    if ((to - from) * 1e3 > hole_longest[0]) {
        hole_longest[0] = (to - from) * 1e3;
        memcpy(hole_longest + 1, part, sizeof part);
    }
    if (hole_said <= 0) hole_said = to;
    if (to - hole_said < 5.0) return 0;
    int n = snprintf(line, size, "victory_metal: gpu holes over 1 ms (%.1f s): %llu, %.1f ms; by what it waited for (ms, the holes it was most of):",
                     to - hole_said, hole_n, hole_all_ms);
    for (int k = 0; k < HOLE_PARTS; k++)
        n += snprintf(line + n, size - (size_t)n, "%s %s %.1f/%llu", k ? "," : "", hole_name[k], hole_ms[k], hole_most[k]);
    n += snprintf(line + n, size - (size_t)n, "; the longest %.1f ms (", hole_longest[0]);
    for (int k = 0; k < HOLE_PARTS; k++) n += snprintf(line + n, size - (size_t)n, "%s%.1f", k ? " + " : "", hole_longest[1 + k]);
    snprintf(line + n, size - (size_t)n, ")\n");
    memset(hole_ms, 0, sizeof hole_ms); memset(hole_most, 0, sizeof hole_most); memset(hole_longest, 0, sizeof hole_longest);
    hole_n = 0; hole_all_ms = 0; hole_said = to;
    return 1;
}
static _Atomic u64 cp_idle_ns[2], cp_hole_ns[2]; // by half of a VICTORY_METAL_AB by frames: the idle before its command buffers, that in holes
// Notes command buffer `done` in the busy and idle sums above (VICTORY_METAL_CPU_TIMES=1); `half` 1 or 2, or 0.
static void gap_note(id<MTLCommandBuffer> done, double prepared, double queued, double encoded, double shown, double committed, int half)
{
    if (done.status != MTLCommandBufferStatusCompleted || done.GPUEndTime <= done.GPUStartTime) return;
    os_unfair_lock_lock(&gap_lock);
    double gap = gap_last_end > 0 ? done.GPUStartTime - gap_last_end : 0;
    char line[900];
    const int due = gap > 0.001 && gap < 1.0 && encoded > 0
        && hole_note(gap_last_end, done.GPUStartTime, prepared, queued, encoded, shown, committed, line, sizeof line);
    if (done.GPUEndTime > gap_last_end) gap_last_end = done.GPUEndTime;
    os_unfair_lock_unlock(&gap_lock);
    if (due) fputs(line, stderr);
    atomic_fetch_add(&gap_busy_ns, (u64)((done.GPUEndTime - done.GPUStartTime) * 1e9));
    atomic_fetch_add(&gap_cbs, 1);
    if (gap > 0 && gap < 1.0) {
        atomic_fetch_add(&gap_idle_ns, (u64)(gap * 1e9));
        if (half == 1 || half == 2) {
            atomic_fetch_add(&cp_idle_ns[half - 1], (u64)(gap * 1e9));
            if (gap > 0.001) atomic_fetch_add(&cp_hole_ns[half - 1], (u64)(gap * 1e9));
        }
        if (gap > 0.001) { atomic_fetch_add(&gap_big_ns, (u64)(gap * 1e9)); atomic_fetch_add(&gap_big_n, 1); }
    }
}
// VICTORY_HOLE_LISTS=1 (off by default, log only; ABI 48, the pair of halves ABI 49): each pause of the GPU over 1 ms by what stands behind it. The
// layer says of a command buffer (hole_lists.rs) which ExecuteCommandLists of the frame sent it; of the lists of that call
// written by other threads than the calling one the one closed last (its thread, when it was begun and closed, its
// processor time: the last closed, not known to be the one the title waited for; and that thread's Close before it: up to
// there it wrote its lists before, through us too), and the calling thread's own last one;
// how many there were of each; the calling thread's call before, and how long it was between the two in our functions
// (four of them alone); since when work of it had been held behind another queue, and which piece of the submission it
// is, with the pieces the submit worker joined to it (no segments: the call's texture uploads, gone before its lists on
// their own). The pause is from the latest end of a command buffer before it to its start. Every 5 s a line, "gpu holes by
// list". It needs no other switch.
static int hl_on(void)
{
    static int on = -1;
    if (on < 0) { const char *v = getenv("VICTORY_HOLE_LISTS"); on = v && strcmp(v, "1") == 0; }
    return on;
}
enum { HL_OWN, HL_TITLE, HL_PRESENT };
// (Times in s, as `tl_now` has them; 0: not known.)
struct hl_sent {
    int of, by_value;
    int half; // as the submit worker read it when it took the piece (ab_frames.rs, `half`): 2 AA, 3 AB, 4 BA, 5 BB (VICTORY_METAL_AB's, then VICTORY_METAL_AB2's), 1 the first frames after a turn; 0: no halves
    unsigned number, queue, thread, piece, joined, segments;
    unsigned others, owns, unknown, own_thread; // the call's lists by other threads, by the calling one, with no times; that thread
    double sent, began, closed, cpu, held, queued, encoded, shown; // `began`, `closed`, `cpu`: of the last list of another thread
    double before, own_began, own_closed, own_cpu; // the calling thread's call before; its own last list
    double after; // the Close of that other thread before it began the list
    double in_ours[4]; // how long the calling thread was in each of our functions counted between the two calls
    u64 words;
    int cut; // a later piece whose first pass goes on with the pass before the cut (VICTORY_METAL_MERGE_PASSES then cannot join them)
};
// Of a submission's `hole` words, at `now`.
static struct hl_sent hl_of(const u64 *h, double now, double queued, u64 words)
{
    struct hl_sent s = {.of = h[0] ? HL_TITLE : HL_OWN, .by_value = h[0] >> 40 & 1, .half = h[0] >> 41 & 7, .number = (unsigned)h[0], .queue = h[0] >> 32 & 0xff,
                        .thread = (unsigned)h[2], .piece = h[7] & 0xffff, .joined = h[7] >> 16 & 0xffff, .segments = (unsigned)(h[7] >> 32), .cpu = (double)h[5] * 1e-9,
                        .queued = queued, .encoded = now, .words = words};
    s.sent = h[1] ? now - (double)h[1] * 1e-9 : 0;
    s.began = h[3] ? now - (double)h[3] * 1e-9 : 0;
    s.closed = h[4] ? now - (double)h[4] * 1e-9 : 0;
    s.held = h[6] ? now - (double)h[6] * 1e-9 : 0;
    s.others = h[8] & 0xffff; s.owns = h[8] >> 16 & 0xffff; s.unknown = h[8] >> 32 & 0xffff;
    s.before = h[9] ? now - (double)h[9] * 1e-9 : 0;
    for (int k = 0; k < 4; k++) s.in_ours[k] = (double)(h[10] >> 16 * k & 0xffff) * 1e-5;
    s.own_thread = (unsigned)h[11];
    s.own_began = h[12] ? now - (double)h[12] * 1e-9 : 0;
    s.own_closed = h[13] ? now - (double)h[13] * 1e-9 : 0;
    s.own_cpu = (double)h[14] * 1e-9;
    s.after = h[15] ? now - (double)h[15] * 1e-9 : 0;
    return s;
}
// Whether it is a piece of the lists of a call.
static int hl_is_piece(const struct hl_sent *s) { return s->of == HL_TITLE && s->segments; }
enum { HL_LATE, HL_WRITING, HL_CLOSED, HL_NONE, HL_UNKNOWN, HL_OURS, HL_QUEUED, HL_DRAWABLE, HL_ENCODING, HL_DRIVER, HL_PARTS };
static const char *const hl_name[HL_PARTS] = {"the list not begun", "the list being written", "closed and not sent", "no list of another thread", "before that, its list not known",
                                              "in our call (one let go by a value: since its call)", "waiting to be encoded", "a present's drawable", "encoding", "committed, not begun"};
// `ours`: of the pause's time in HL_CLOSED and HL_NONE, when the calling thread alone was late, at most this in our
// Close, PresentX, the queue's Signal and Wait and the patched fence waits (`hole_lists::Ours`; no others are counted)
// (the time in them between the two calls, which may lie before the pause), in all and in each. `between`, `earlier`: of
// HL_LATE, the time from the writer's Close before to the list's Reset, and the time up to that Close, when it wrote
// its lists before (or was between those); neither: that Close is not known.
struct hl_hole { double ms, part[HL_PARTS], core, held, ours, in[4], between, earlier; struct hl_sent s; };
struct hl_row { u64 n, first, uploads, by_value; double ms, part[HL_PARTS], core; };
enum { HL_NUMBERS = 64, HL_ROWS = HL_NUMBERS + 2, HL_THREADS = 32, HL_LONGEST = 8, HL_TEXT = 14000 };
static os_unfair_lock hl_lock = OS_UNFAIR_LOCK_INIT;
static double hl_last_end, hl_said;
static struct hl_row hl_row[HL_ROWS], hl_piece[2]; // by the call's number (0 presents, the last our own work); first pieces and later ones
static u64 hl_up_n, hl_joined_n; // pauses before uploads, and before pieces with others joined to them
static double hl_up_ms, hl_up_encoding;
static u64 hl_piece_words[2], hl_piece_segments[2], hl_held_n;
static double hl_held_ms, hl_cut_ms;
static u64 hl_cut_n; // pauses before such pieces
static u64 hl_before_n; // pauses whose list (of another thread) was closed before the calling thread's call before
static double hl_before_ms, hl_ours_ms, hl_in_ms[4], hl_between_ms, hl_earlier_ms;
// By `half` (index 0 and 1 are not said): its pauses, their time and that of it in our call, and the presents whose last command
// buffer before was of it.
static int hl_half;
static u64 hl_half_n[8], hl_half_frames[8];
static double hl_half_ms[8], hl_half_call[8];
static _Atomic u64 hl_sent_n[5]; // command buffers, pause or not: from a first piece, a later one, of those the ones with `cut`; uploads; pieces joined
static struct { unsigned id; u64 n; double ms, writing, core; } hl_thread[HL_THREADS];
static struct hl_hole hl_long[HL_LONGEST];
// The pause from `from` to `to` before a command buffer sent as `s` says and committed at `committed`, in parts.
static struct hl_hole hl_split(double from, double to, const struct hl_sent *s, double committed)
{
    struct hl_hole h = {.ms = (to - from) * 1e3, .s = *s};
    const double encoded = s->encoded, queued = s->queued > 0 && s->queued < encoded ? s->queued : encoded;
    const double sent = s->sent > 0 && s->sent < queued ? s->sent : queued;
    const int known = s->began > 0 && s->closed >= s->began, none = s->of == HL_TITLE && !s->others && !s->unknown;
    const double ends[HL_PARTS] = {known ? s->began : from, known ? s->closed : from, known ? sent : from, none ? sent : from, sent, queued, encoded,
                                   s->shown > encoded ? s->shown : encoded, committed, to};
    double at = from;
    for (int k = 0; k < HL_PARTS; k++) {
        // (A list is behind the pause only up to its call.)
        double end = ends[k] < to ? ends[k] : to;
        if (k < HL_CLOSED && end > sent) end = sent;
        if (end > at) { h.part[k] = (end - at) * 1e3; at = end; }
    }
    const double on = known && s->closed > s->began ? s->cpu / (s->closed - s->began) : 0;
    h.core = h.part[HL_WRITING] * (on < 1 ? on : 1);
    const double alone = h.part[HL_CLOSED] + h.part[HL_NONE];
    for (int k = 0; k < 4; k++) { h.in[k] = s->in_ours[k] * 1e3 < alone ? s->in_ours[k] * 1e3 : alone; h.ours += h.in[k]; }
    if (h.ours > alone) h.ours = alone;
    if (s->after > 0) {
        const double late = h.part[HL_LATE], since = from + late * 1e-3 - s->after; // (the part begins the pause)
        h.between = since <= 0 ? 0 : since * 1e3 < late ? since * 1e3 : late;
        h.earlier = late - h.between;
    }
    if (s->held > 0) {
        const double a = s->held > from ? s->held : from, b = queued < to ? queued : to;
        if (b > a) h.held = (b - a) * 1e3;
    }
    return h;
}
static void hl_add(struct hl_row *r, const struct hl_hole *h)
{
    r->n++; r->ms += h->ms; r->core += h->core;
    r->first += hl_is_piece(&h->s) && h->s.piece == 0; r->uploads += h->s.of == HL_TITLE && !h->s.segments; r->by_value += h->s.by_value != 0;
    for (int k = 0; k < HL_PARTS; k++) r->part[k] += h->part[k];
}
static int hl_parts(char *line, size_t size, const double *part)
{
    int n = 0;
    for (int k = 0; k < HL_PARTS; k++) n += snprintf(line + n, size - (size_t)n, "%s%.1f", k ? " " : "", part[k]);
    return n;
}
// The window's line, and the sums begin anew; under hl_lock. `line` holds HL_TEXT bytes: every part below is bounded.
static void hl_say(char *line, double now)
{
    const size_t size = HL_TEXT;
    struct hl_row all = {0};
    for (int k = 0; k < HL_ROWS; k++) {
        all.n += hl_row[k].n; all.ms += hl_row[k].ms; all.core += hl_row[k].core; all.by_value += hl_row[k].by_value;
        for (int q = 0; q < HL_PARTS; q++) all.part[q] += hl_row[k].part[q];
    }
    int n = snprintf(line, size, "victory_metal: gpu holes by list (%.1f s): %llu over 1 ms, %.1f ms; parts (ms):", now - hl_said, all.n, all.ms);
    for (int k = 0; k < HL_PARTS; k++) n += snprintf(line + n, size - (size_t)n, "%s %s %.1f", k ? "," : "", hl_name[k], all.part[k]);
    n += snprintf(line + n, size - (size_t)n, "; the writer had a processor for %.1f of the writing; held behind another queue %llu, %.1f ms; let go by a value %llu",
                  all.core, hl_held_n, hl_held_ms, all.by_value);
    n += snprintf(line + n, size - (size_t)n, "; of the list not begun its writer was between two lists %.1f, before its Close before (its earlier lists, through us too, and what was between them) %.1f, not known %.1f"
                  "; the other thread's list closed before the calling thread's call before %llu (whole pauses %.1f ms)",
                  hl_between_ms, hl_earlier_ms, all.part[HL_LATE] - hl_between_ms - hl_earlier_ms, hl_before_n, hl_before_ms);
    n += snprintf(line + n, size - (size_t)n, "; of closed and not sent and no list of another thread (%.1f) the calling thread was at most %.1f in ours: Close %.1f, PresentX %.1f, the queue's Signal and Wait %.1f, "
                  "the patched fence waits %.1f; not counted there: the call before itself, Reset and recording of its own lists, the frame's wait, waits for Windows' events, DirectStorage",
                  all.part[HL_CLOSED] + all.part[HL_NONE], hl_ours_ms, hl_in_ms[0], hl_in_ms[1], hl_in_ms[2], hl_in_ms[3]);
    if (hl_half) {
        // (Without VICTORY_METAL_AB2 there are only its half A's: "AA" is A and "BA" B.)
        const char *ab = getenv("VICTORY_METAL_AB"), *ab2 = getenv("VICTORY_METAL_AB2");
        n += snprintf(line + n, size - (size_t)n, "; by half of %.20s, then of %.20s (the first 3 frames after a turn and pauses before presents left out; in brackets in our call):",
                      ab ? ab : "none", ab2 ? ab2 : "none");
        for (int k = 2; k < 6; k++)
            n += snprintf(line + n, size - (size_t)n, "%s %c%c %llu frames, %llu pauses, %.1f ms (%.1f)", k > 2 ? ";" : "", "AB"[(k - 2) >> 1], "AB"[k & 1],
                          hl_half_frames[k], hl_half_n[k], hl_half_ms[k], hl_half_call[k]);
    }
    for (int k = 0; k < 2; k++) {
        const double each = hl_piece[k].n ? 1.0 / (double)hl_piece[k].n : 0;
        n += snprintf(line + n, size - (size_t)n, "; before %s pieces %llu, %.1f ms (encoding %.1f; %.0f words, %.0f segments each)", k ? "later" : "first",
                      hl_piece[k].n, hl_piece[k].ms, hl_piece[k].part[HL_ENCODING], (double)hl_piece_words[k] * each, (double)hl_piece_segments[k] * each);
    }
    {
        const u64 first = atomic_exchange(&hl_sent_n[0], 0), later = atomic_exchange(&hl_sent_n[1], 0), cut = atomic_exchange(&hl_sent_n[2], 0),
                  uploads = atomic_exchange(&hl_sent_n[3], 0), joined = atomic_exchange(&hl_sent_n[4], 0);
        n += snprintf(line + n, size - (size_t)n, "; before uploads %llu, %.1f ms (encoding %.1f); command buffers sent: from a first piece %llu, from a later one %llu, of these begun with a pass that goes on "
                      "with the one before the cut %llu (pauses before them %llu, %.1f ms), uploads alone %llu; pieces joined to the one before by the submit worker %llu (pauses before such %llu)",
                      hl_up_n, hl_up_ms, hl_up_encoding, first, later, cut, hl_cut_n, hl_cut_ms, uploads, joined, hl_joined_n);
    }
    n += snprintf(line + n, size - (size_t)n, "; by the call of the frame, most first (number ms/holes, of them first pieces + uploads: the parts in that order, processor):");
    for (int t = 0; t < 12; t++) {
        int most = -1;
        for (int k = 0; k < HL_ROWS; k++) if (hl_row[k].n && (most < 0 || hl_row[k].ms > hl_row[most].ms)) most = k;
        if (most < 0) break;
        const struct hl_row *r = &hl_row[most];
        char name[24];
        if (most == 0) snprintf(name, sizeof name, "present");
        else if (most == HL_ROWS - 1) snprintf(name, sizeof name, "ours");
        else snprintf(name, sizeof name, "#%d%s", most, most == HL_NUMBERS ? "+" : "");
        n += snprintf(line + n, size - (size_t)n, "%s %s %.1f/%llu, %llu + %llu: ", t ? ";" : "", name, r->ms, r->n, r->first, r->uploads);
        n += hl_parts(line + n, size - (size_t)n, r->part);
        n += snprintf(line + n, size - (size_t)n, ", %.1f", r->core);
        hl_row[most].n = 0;
    }
    n += snprintf(line + n, size - (size_t)n, "; by the thread of the last list of another thread (ms/holes, writing, processor):");
    for (int t = 0; t < 8; t++) {
        int most = -1;
        for (int k = 0; k < HL_THREADS; k++) if (hl_thread[k].n && (most < 0 || hl_thread[k].ms > hl_thread[most].ms)) most = k;
        if (most < 0) break;
        n += snprintf(line + n, size - (size_t)n, "%s %u %.1f/%llu %.1f %.1f", t ? "," : "", hl_thread[most].id, hl_thread[most].ms, hl_thread[most].n,
                      hl_thread[most].writing, hl_thread[most].core);
        hl_thread[most].n = 0;
    }
    n += snprintf(line + n, size - (size_t)n, "; the longest:");
    for (int t = 0; t < HL_LONGEST && hl_long[t].ms > 0; t++) {
        const struct hl_hole *h = &hl_long[t];
        const struct hl_sent *s = &h->s;
        n += snprintf(line + n, size - (size_t)n, "%s %.1f ms ", t ? ";" : "", h->ms);
        if (hl_is_piece(s)) n += snprintf(line + n, size - (size_t)n, "#%u queue %u piece %u and %u joined (%u segments, %llu words)", s->number, s->queue, s->piece, s->joined, s->segments, s->words);
        else if (s->of == HL_TITLE) n += snprintf(line + n, size - (size_t)n, "#%u queue %u uploads (%llu words)", s->number, s->queue, s->words);
        else n += snprintf(line + n, size - (size_t)n, "%s", s->of == HL_PRESENT ? "present" : "ours");
        n += snprintf(line + n, size - (size_t)n, " (");
        n += hl_parts(line + n, size - (size_t)n, h->part);
        n += snprintf(line + n, size - (size_t)n, ")");
        if (s->began > 0)
            n += snprintf(line + n, size - (size_t)n, " thread %u wrote %.1f ms, on a processor %.1f, closed %.1f before the call", s->thread,
                          (s->closed - s->began) * 1e3, s->cpu * 1e3, (s->sent - s->closed) * 1e3);
        if (s->began > 0 && s->before > 0)
            n += snprintf(line + n, size - (size_t)n, " and %.1f %s the call before", fabs(s->before - s->closed) * 1e3, s->closed < s->before ? "before" : "after");
        if (s->own_began > 0)
            n += snprintf(line + n, size - (size_t)n, ", own last (%u) wrote %.1f, on a processor %.1f, closed %.1f before the call", s->own_thread,
                          (s->own_closed - s->own_began) * 1e3, s->own_cpu * 1e3, (s->sent - s->own_closed) * 1e3);
        if (s->of == HL_TITLE) n += snprintf(line + n, size - (size_t)n, ", lists %u of others %u own %u not known", s->others, s->owns, s->unknown);
        if (h->between + h->earlier > 0) n += snprintf(line + n, size - (size_t)n, ", not begun: between two lists %.1f, before %.1f", h->between, h->earlier);
        if (h->ours > 0) n += snprintf(line + n, size - (size_t)n, ", at most %.1f in ours (%.1f %.1f %.1f %.1f)", h->ours, h->in[0], h->in[1], h->in[2], h->in[3]);
        if (h->held > 0) n += snprintf(line + n, size - (size_t)n, ", held %.1f", h->held);
        if (s->cut) n += snprintf(line + n, size - (size_t)n, ", its first pass goes on with the one before the cut");
    }
    snprintf(line + n, size - (size_t)n, "\n");
    memset(hl_row, 0, sizeof hl_row); memset(hl_piece, 0, sizeof hl_piece); memset(hl_thread, 0, sizeof hl_thread); memset(hl_long, 0, sizeof hl_long);
    memset(hl_piece_words, 0, sizeof hl_piece_words); memset(hl_piece_segments, 0, sizeof hl_piece_segments);
    hl_held_n = 0; hl_held_ms = 0; hl_cut_n = 0; hl_cut_ms = 0; hl_up_n = 0; hl_up_ms = 0; hl_up_encoding = 0; hl_joined_n = 0; hl_said = now;
    hl_before_n = 0; hl_before_ms = 0; hl_ours_ms = 0; memset(hl_in_ms, 0, sizeof hl_in_ms); hl_between_ms = 0; hl_earlier_ms = 0;
    memset(hl_half_n, 0, sizeof hl_half_n); memset(hl_half_ms, 0, sizeof hl_half_ms); memset(hl_half_call, 0, sizeof hl_half_call); memset(hl_half_frames, 0, sizeof hl_half_frames);
}
// Notes a pause from `from` to `to`; whether `line` was written. Under hl_lock.
static int hl_hole(double from, double to, const struct hl_sent *s, double committed, char *line)
{
    const struct hl_hole h = hl_split(from, to, s, committed);
    hl_add(&hl_row[s->of == HL_PRESENT ? 0 : s->of == HL_OWN ? HL_ROWS - 1 : s->number < HL_NUMBERS ? s->number : HL_NUMBERS], &h);
    if (s->of == HL_TITLE && !s->segments) { hl_up_n++; hl_up_ms += h.ms; hl_up_encoding += h.part[HL_ENCODING]; }
    if (hl_is_piece(s)) {
        const int later = s->piece > 0;
        hl_joined_n += s->joined > 0;
        hl_add(&hl_piece[later], &h);
        if (s->cut) { hl_cut_n++; hl_cut_ms += h.ms; }
        hl_piece_words[later] += s->words; hl_piece_segments[later] += s->segments;
    }
    if (h.held > 0) { hl_held_n++; hl_held_ms += h.held; }
    if (s->began > 0 && s->closed < s->before) { hl_before_n++; hl_before_ms += h.ms; }
    hl_half_n[s->half]++; hl_half_ms[s->half] += h.ms; hl_half_call[s->half] += h.part[HL_OURS];
    hl_ours_ms += h.ours; hl_between_ms += h.between; hl_earlier_ms += h.earlier;
    for (int k = 0; k < 4; k++) hl_in_ms[k] += h.in[k];
    if (s->began > 0) {
        for (int k = 0; k < HL_THREADS; k++) {
            if (hl_thread[k].n && hl_thread[k].id != s->thread) continue;
            hl_thread[k].id = s->thread; hl_thread[k].n++; hl_thread[k].ms += h.ms;
            hl_thread[k].writing += h.part[HL_WRITING]; hl_thread[k].core += h.core;
            break;
        }
    }
    int t = HL_LONGEST;
    while (t > 0 && h.ms > hl_long[t - 1].ms) t--;
    if (t < HL_LONGEST) { memmove(hl_long + t + 1, hl_long + t, sizeof *hl_long * (size_t)(HL_LONGEST - 1 - t)); hl_long[t] = h; }
    if (hl_said <= 0) hl_said = to;
    if (to - hl_said < 5.0) return 0;
    hl_say(line, to);
    return 1;
}
static void hl_note(id<MTLCommandBuffer> done, const struct hl_sent *s, double committed)
{
    if (done.status != MTLCommandBufferStatusCompleted || done.GPUEndTime <= done.GPUStartTime) return;
    static char line[HL_TEXT];
    os_unfair_lock_lock(&hl_lock);
    if (s->half) hl_half = s->half;
    if (s->of == HL_PRESENT) hl_half_frames[hl_half]++;
    const double gap = hl_last_end > 0 ? done.GPUStartTime - hl_last_end : 0;
    char *said = gap > 0.001 && gap < 1.0 && hl_hole(hl_last_end, done.GPUStartTime, s, committed, line) ? strdup(line) : NULL;
    if (done.GPUEndTime > hl_last_end) hl_last_end = done.GPUEndTime;
    os_unfair_lock_unlock(&hl_lock);
    if (said) { fputs(said, stderr); free(said); }
}
// Barriers the title asked for inside compute encoders: sent / left out (VICTORY_METAL_SERIAL_NO_BARRIER), and dispatches.
static _Atomic u64 bar_sent, bar_skipped, disp_n;
// Log only (the statistics line): barriers met in a compute encoder with writes not yet behind one, by the next
// command that is no barrier: the buffer's end, a blit, a render pass (each ends the encoder anyway: where
// macbox-gdk 34b7ff1's fence runs would end it at the barrier and send no memory barrier), or more compute.
static _Atomic u64 fr_end, fr_blit, fr_pass, fr_compute;
// And of the barriers with hints (K_BARRIER_*, which the PE side sets for the title's barrier groups): compute barriers of
// one scope, for resources, left out (none in compute, or nothing unsynced in their scope); render barriers left out.
static _Atomic u64 bar_narrow, bar_res, bar_no_compute, bar_no_render;
// Indirect dispatches (K_INDIRECT of kind 2), for the VICTORY_METAL_CPU_TIMES line: runs of them clamped by one
// dispatch of ours (IC_RUNS) and the records clamped in those (IC_JOBS are the commands); the memory barriers put
// before a clamp (work since the last barrier) and after it (VICTORY_METAL_CLAMP_NO_SPLIT=1), and the encoders ended
// and begun anew after it instead (without that switch); commands and records run from the clamped copy, and
// commands and records run straight from the title's buffer (VICTORY_METAL_INDIRECT_NO_CLAMP=1).
enum { IC_RUNS, IC_JOBS, IC_BAR_BEFORE, IC_BAR_AFTER, IC_SPLITS, IC_CLAMPED, IC_CLAMPED_RECORDS, IC_DIRECT, IC_DIRECT_RECORDS, IC_COUNTERS };
static _Atomic u64 ic_n[IC_COUNTERS];
// VICTORY_METAL_INDIRECT_NO_CLAMP=1 (a measurement, off by default): an indirect dispatch with no count buffer,
// whose records lie at multiples of 4 bytes, reads its groups straight from the title's buffer (x, y, z first in
// each record, as Metal reads them): no clamp dispatch of ours and no barrier or encoder split after it. Nothing
// bounds the groups then: arguments a dropped or wrong pass left can run the GPU until the system ends the
// command buffer, and a list's budget is not kept. One with a count buffer is clamped as before (only the clamp
// reads the count).
static int indirect_no_clamp(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_INDIRECT_NO_CLAMP");
        on = v && strcmp(v, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_INDIRECT_NO_CLAMP=1: indirect dispatches without a count buffer read the title's arguments unclamped (a measurement)\n");
    }
    return on;
}
// Whether the K_INDIRECT command with operands `c` (kind 2) runs straight from the title's buffer.
static inline int indirect_direct(const u64 *c)
{
    return indirect_no_clamp() && c[1] && !c[5] && ((c[2] | c[3]) & 3) == 0;
}
// VICTORY_METAL_RR_FRAG_WAIT=1: render passes that waited for the fence only before their fragment stage.
static _Atomic u64 rr_frag_waits;
// VICTORY_METAL_RR_FRAG_WAIT as a level: unset or 0 off; 1 a pass right after a pass with no barrier since the one
// before began waits for the fence only before its fragment stage; 2 also with barriers between; 3 also a pass whose
// pass prep encoder came right after a render pass (that encoder waits and updates `gfence` only, the pass waits for
// `gfence` before its object, mesh and vertex stages and for `fence` before its fragment stage). A value that is not
// a number (but not "0") is 1, as before.
static int rr_frag_level(void)
{
    static int level = -1;
    if (level < 0) {
        const char *e = getenv("VICTORY_METAL_RR_FRAG_WAIT");
        level = 0;
        if (e && strcmp(e, "0") != 0) { level = atoi(e); if (level < 1) level = 1; if (level > 3) level = 3; }
        if (level >= 3 && !gfence) level = 2;
    }
    return level;
}
// Render passes that follow one another with nothing between: all / same targets / same targets and no clear (one pass would do).
static _Atomic u64 bp_pairs, bp_same, bp_merge, bp_bar, bp_passes;
// The same question past what the stream holds between two passes (the census above sees only passes with
// nothing between, and every list's passes are parted from the next list's by a barrier at least): each pass
// against the one before it, by what lay between them: nothing, barriers only, compute work (dispatches, depth
// syncs, UAV clears, the ambient passes), copies only, or several of these. Per kind: pairs, pairs with the same
// targets, and of those the ones with no clear (one pass would do, were the encoder kept). `bpx_one`: passes that
// continue the one before (same targets, no clear, nothing or barriers between); of them with pass prep jobs
// (their indirect clamps and merged runs would have to run before the pass they continue), and of 0.3 megapixels
// or more. `bpx_aba`: passes with other targets than the one before but those of the pass before that (two
// target sets taking turns). The state is kept across submissions (all under the submit lock); a present starts
// it anew. Log only: the VICTORY_METAL_CPU_TIMES line, and with VICTORY_METAL_GPU_TIMES the continuing passes'
// GPU time and the gaps before them.
enum { BPB_NONE, BPB_BARRIER, BPB_COMPUTE, BPB_BLIT, BPB_MIXED, BPB_KINDS };
static const char *const bpb_name[BPB_KINDS] = {"nothing", "barriers", "compute", "copies", "mixed"};
static _Atomic u64 bpx_pairs[BPB_KINDS], bpx_same[BPB_KINDS], bpx_merge[BPB_KINDS];
static _Atomic u64 bpx_one, bpx_one_prep, bpx_one_big, bpx_aba;
static u64 bpx_prev[52], bpx_prev2[52];
static int bpx_have, bpx_have2, bpx_open;
static unsigned bpx_between;
// Mesh draws by how they reach Metal, with VICTORY_METAL_GPU_TIMES set and nothing else (the read-back below adds
// a blit encoder and a buffer to each command buffer with mesh draws, which a run that measures frame rate with
// VICTORY_METAL_CPU_TIMES or VICTORY_METAL_QUEUE_STATS alone must not pay). Log only, a line every 5 s:
// commands, their mesh thread groups (x * y * z of the
// arguments Metal runs), the commands with no group at all (draws the title's culling emptied still cost a
// command), and threads (groups times the threads of a group: the vertex and primitive slots a group's mesh
// function has, which the translation fills to the declared maximum, `victory-shader`'s `mesh_prologue`).
// MQ_INDIRECT: a record of an indirect mesh draw, its clamped arguments; MQ_MERGED: a merged run's one draw
// (VICTORY_MERGE_DRAWS), its summed arguments; MQ_GEOMETRY: a record through the geometry emulation; MQ_DIRECT:
// draws whose groups the stream gives (counted as encoded). The first three are written by the GPU into the
// command buffer's scratch: the scratch is copied once after the buffer's work (it may be reused before the
// completed handler runs) and read there, as VICTORY_METAL_SPLIT_FNV reads its dispatches' groups.
enum { MQ_INDIRECT, MQ_MERGED, MQ_GEOMETRY, MQ_DIRECT, MQ_KINDS };
static const char *const mq_name[MQ_KINDS] = {"indirect", "merged runs", "geometry emulation", "direct"};
static _Atomic u64 mq_cmds[MQ_KINDS], mq_groups[MQ_KINDS], mq_none[MQ_KINDS], mq_threads[MQ_KINDS], mq_most, mq_presents, mq_said_ns;
static _Atomic u64 pull_presents; // VICTORY_METAL_MESH_PULL: presents since its last line (`pull_say`)
// VICTORY_METAL_GPU_TIMES, log only: what the passes' attachments load and store (a tile GPU reads a loaded attachment
// from memory before the pass and writes a stored one after it), by whether Apple GPUs may keep the texture compressed
// without loss: a colour texture not with pixel format views or shader write in its usage (its root's: a view has its
// texture's). Depth is compressed with format views too (measured on an M1 Max, depthview3.m, 17 Dec 2026: the same
// time a pass and the same allocated size with the flag and without, where a texture with allowGPUOptimizedContents off
// takes twice the time and has no room for the metadata; a colour texture loses that room with either flag). Bytes
// are those of the pass's size as if not compressed; a pass merged into the one before loads and stores nothing. PA_*:
// depth and stencil; colour that may be compressed, that may not for format views alone, and that may not for shader
// write.
enum { PA_DEPTH, PA_COLOUR, PA_COLOUR_VIEWS, PA_COLOUR_WRITE, PA_KINDS };
static const char *const pa_name[PA_KINDS] = {"depth", "colour compressible",
                                              "colour with format views", "colour with shader write"};
// The kinds not compressible, by size, format and usage (under pa_lock; what does not fit is in the sums alone).
enum { PA_SHAPES = 64 };
static struct pa_shape { uint32_t w, h, format, usage; u64 bytes, times; } pa_shapes[PA_SHAPES];
static int pa_shape_n;
static u64 pa_load[PA_KINDS], pa_store[PA_KINDS], pa_loads[PA_KINDS], pa_stores[PA_KINDS];
static os_unfair_lock pa_lock = OS_UNFAIR_LOCK_INIT;
static _Atomic u64 pa_presents, pa_said_ns;
// VICTORY_METAL_AB=clearpass (`ab_clearpass`): the half of the last command buffer submitted with a pass (1 A, 2 B;
// 0 none yet), and the presents after one of each.
static _Atomic int cp_last;
static _Atomic int ab_b; // VICTORY_METAL_AB: this window is B (the switch on)
enum { AB_FRAMES = 64 }; // presents a half lasts at a time (`ab_by_frames`)
// VICTORY_METAL_AB2=pull_title (off by default; a measure): a second switch with halves of its own in the same run, on in
// every other AB2_FRAMES presents; the first's last twice that then, not AB_FRAMES. Both are counted from the same
// present: the four pairs of halves follow one another, each as long as the others, and make a circle of 64. At the end
// of a circle, 5 s or more after the last time, "ab pairs" says each pair's frames and GPU time (`ap_say`), without
// the first AB2_SKIP frames after a turn. (VICTORY_METAL_AB2=once is the runtime's own.)
enum { AB2_FRAMES = 16, AB2_SKIP = 3 };
static _Atomic int ab2_b, ab2_in; // the half now, and the presents since it began
static int ab2_on(void)
{
    static int on = -1;
    if (on < 0) { const char *v = getenv("VICTORY_METAL_AB2"); on = v && strcmp(v, "pull_title") == 0; }
    return on;
}
static int ab_by_frames(void);
static void present_half(void);
static u64 sm_commit(int present, u64 frame);
static void sm_bare(u64 frame);
static void sm_done(u64 of, int present, id<MTLCommandBuffer> done);
static _Atomic u64 present_no; // presents asked for so far, with a window or without (VICTORY_METAL_LIGHT_EVERY)
static _Atomic u64 cp_presents[2];
// Bytes a texel of the formats attachments have (MTLPixelFormat's numbers); `stencil`: the stencil plane alone.
static u64 pa_texel(MTLPixelFormat f, int stencil)
{
    if (stencil) return 1;
    if (f == MTLPixelFormatDepth16Unorm) return 2;
    if (f >= 250 && f < 270) return 4; // the depth plane
    return f < 20 ? 1 : f < 50 ? 2 : f < 100 ? 4 : f < 120 ? 8 : f < 130 ? 16 : 4;
}
static void pa_note(id<MTLTexture> t, MTLLoadAction load, MTLStoreAction store, u64 w, u64 h, u64 layers, int depth, int stencil)
{
    int loads = load == MTLLoadActionLoad, stores = store == MTLStoreActionStore;
    if (!t || (!loads && !stores)) return;
    __unsafe_unretained id<MTLTexture> root = t.parentTexture ? t.parentTexture : t;
    MTLTextureUsage usage = root.usage;
    int write = usage == MTLTextureUsageUnknown || (usage & (MTLTextureUsageShaderWrite | 0x20)) != 0; // (0x20: shader atomics)
    int views = (usage & MTLTextureUsagePixelFormatView) != 0;
    int kind = depth ? PA_DEPTH : write ? PA_COLOUR_WRITE : views ? PA_COLOUR_VIEWS : PA_COLOUR;
    u64 bytes = w * h * (layers ? layers : 1) * (root.sampleCount ? root.sampleCount : 1) * pa_texel(root.pixelFormat, stencil);
    os_unfair_lock_lock(&pa_lock);
    if (loads) { pa_load[kind] += bytes; pa_loads[kind]++; }
    if (stores) { pa_store[kind] += bytes; pa_stores[kind]++; }
    if (kind != PA_DEPTH && kind != PA_COLOUR) {
        uint32_t f = (uint32_t)root.pixelFormat, u = (uint32_t)usage;
        int i = 0;
        while (i < pa_shape_n && !(pa_shapes[i].w == w && pa_shapes[i].h == h && pa_shapes[i].format == f && pa_shapes[i].usage == u)) i++;
        if (i == pa_shape_n && i < PA_SHAPES)
            pa_shapes[pa_shape_n++] = (struct pa_shape){(uint32_t)w, (uint32_t)h, f, u, 0, 0};
        if (i < pa_shape_n) { pa_shapes[i].bytes += bytes * (u64)(loads + stores); pa_shapes[i].times++; }
    }
    os_unfair_lock_unlock(&pa_lock);
}
static u64 now_ns(void);
// Every 5 s, from a completed handler: MiB a present loaded and stored of each kind, and the six shapes with the most.
static void pa_say(void)
{
    u64 now = now_ns(), last = atomic_load(&pa_said_ns);
    if (now - last < 5000000000ull || !atomic_compare_exchange_strong(&pa_said_ns, &last, now)) return;
    u64 presents = atomic_exchange(&pa_presents, 0);
    u64 load[PA_KINDS], store[PA_KINDS], loads[PA_KINDS], stores[PA_KINDS];
    struct pa_shape top[PA_SHAPES];
    os_unfair_lock_lock(&pa_lock);
    memcpy(load, pa_load, sizeof load); memcpy(store, pa_store, sizeof store);
    memcpy(loads, pa_loads, sizeof loads); memcpy(stores, pa_stores, sizeof stores);
    memset(pa_load, 0, sizeof pa_load); memset(pa_store, 0, sizeof pa_store);
    memset(pa_loads, 0, sizeof pa_loads); memset(pa_stores, 0, sizeof pa_stores);
    int n = pa_shape_n;
    memcpy(top, pa_shapes, sizeof top[0] * (size_t)n);
    pa_shape_n = 0;
    os_unfair_lock_unlock(&pa_lock);
    u64 any = 0;
    for (int k = 0; k < PA_KINDS; k++) any += loads[k] + stores[k];
    if (!last || !any) return; // the first window starts here
    double per = 1.0 / (double)(presents ? presents : 1), mib = per / 1048576.0;
    char line[1800];
    int at = snprintf(line, sizeof line, "victory_metal: pass attachments (5 s, %llu presents), MiB (passes) a present loaded + stored:", presents);
    for (int k = 0; k < PA_KINDS && at < (int)sizeof line; k++)
        at += snprintf(line + at, sizeof line - (size_t)at, "%s %s %.1f (%.1f) + %.1f (%.1f)", k ? "," : "", pa_name[k],
                       (double)load[k] * mib, (double)loads[k] * per, (double)store[k] * mib, (double)stores[k] * per);
    if (n && at < (int)sizeof line) at += snprintf(line + at, sizeof line - (size_t)at, "; not compressible, the most:");
    for (int i = 0; i < 6 && i < n; i++) {
        int m = i;
        for (int j = i + 1; j < n; j++) if (top[j].bytes > top[m].bytes) m = j;
        struct pa_shape s = top[m]; top[m] = top[i]; top[i] = s;
        if (at < (int)sizeof line)
            at += snprintf(line + at, sizeof line - (size_t)at, "%s %ux%u format %u usage %#x %.1f (%.1f)", i ? "," : "", s.w, s.h, s.format, s.usage,
                           (double)s.bytes * mib, (double)s.times * per);
    }
    fprintf(stderr, "%s\n", line);
}
struct mq_job { u64 off; uint32_t kind, threads; };
static int mesh_count_on(void)
{
    static int on = -1;
    if (on < 0) on = getenv("VICTORY_METAL_GPU_TIMES") != NULL;
    return on;
}
// The GPU's time in a slow frame (the plan of series 4 2, part B; log only, with VICTORY_METAL_GPU_TIMES): a ring of
// 64 frames by the number of presents before them; a command buffer's GPU time is added, when it is done, to the
// frame it was submitted in, and three presents after a frame that took 100 ms or more from the present before, the
// line "slow present N" says the frame's time and what the GPU ran of it. (The number is the present's, counted
// here: victory-gpu's "slow frame N parts" counts frames its own way; the two are matched by time and length.)
enum { SP_RING = 64 };
static struct { u64 no, took_ns; _Atomic u64 gpu_ns, buffers, longest_ns; } sp_ring[SP_RING];
static u64 sp_no; // presents so far: the frame command buffers are submitted in now (under the submit lock)
static void sp_done(u64 frame, u64 gpu_ns)
{
    if (!mesh_count_on()) return;
    typeof(sp_ring[0]) *c = &sp_ring[frame % SP_RING];
    if (c->no != frame) return; // (done 64 presents late: its frame's place is another's)
    atomic_fetch_add(&c->gpu_ns, gpu_ns);
    atomic_fetch_add(&c->buffers, 1);
    if (gpu_ns > atomic_load(&c->longest_ns)) atomic_store(&c->longest_ns, gpu_ns);
}
// A present `took_ns` after the one before (under the submit lock).
static void sp_present(u64 took_ns)
{
    if (!mesh_count_on()) return;
    sp_ring[sp_no % SP_RING].took_ns = took_ns;
    sp_no++;
    typeof(sp_ring[0]) *next = &sp_ring[sp_no % SP_RING];
    next->no = sp_no; next->took_ns = 0;
    atomic_store(&next->gpu_ns, 0); atomic_store(&next->buffers, 0); atomic_store(&next->longest_ns, 0);
    if (sp_no < 4) return;
    typeof(sp_ring[0]) *c = &sp_ring[(sp_no - 4) % SP_RING];
    if (c->no == sp_no - 4 && c->took_ns >= 100000000ull)
        fprintf(stderr, "victory_metal: slow present %llu: %.1f ms since the one before; gpu %.1f ms in %llu command buffers, the longest %.1f ms\n",
                c->no + 1, (double)c->took_ns * 1e-6, (double)atomic_load(&c->gpu_ns) * 1e-6, atomic_load(&c->buffers),
                (double)atomic_load(&c->longest_ns) * 1e-6);
}
static void mq_note(int kind, u64 groups, u64 threads)
{
    atomic_fetch_add(&mq_cmds[kind], 1);
    atomic_fetch_add(&mq_groups[kind], groups);
    atomic_fetch_add(&mq_threads[kind], groups * threads);
    if (!groups) atomic_fetch_add(&mq_none[kind], 1);
    u64 most = atomic_load(&mq_most);
    while (groups > most && !atomic_compare_exchange_weak(&mq_most, &most, groups)) {}
}
// Every 5 s, from a completed handler.
static u64 now_ns(void);
static void mq_say(void)
{
    u64 now = now_ns(), last = atomic_load(&mq_said_ns);
    if (now - last < 5000000000ull || !atomic_compare_exchange_strong(&mq_said_ns, &last, now)) return;
    if (!last) return; // the first window starts here
    char line[700];
    int n = snprintf(line, sizeof line, "victory_metal: mesh draws (5 s, %llu presents; commands/groups/commands with no group/threads):",
                     atomic_exchange(&mq_presents, 0));
    for (int k = 0; k < MQ_KINDS; k++)
        n += snprintf(line + n, sizeof line - n, " %s %llu/%llu/%llu/%llu%s", mq_name[k], atomic_exchange(&mq_cmds[k], 0),
                      atomic_exchange(&mq_groups[k], 0), atomic_exchange(&mq_none[k], 0), atomic_exchange(&mq_threads[k], 0),
                      k + 1 < MQ_KINDS ? "," : "");
    snprintf(line + n, sizeof line - n, "; most groups in one command %llu", atomic_exchange(&mq_most, 0));
    fprintf(stderr, "%s\n", line);
}
// Whether pass `o` has the targets of pass `p` (K_PASS operands); `clear`: whether `o` clears any of them.
static int bpx_same_targets(const u64 *o, const u64 *p, int *clear)
{
    int same = 1;
    *clear = 0;
    for (int q = 0; q < 8; q++) {
        if (o[5 * q] != p[5 * q] || o[5 * q + 1] != p[5 * q + 1]) same = 0;
        if (o[5 * q] && (o[5 * q + 2] & 0xff) % 3 == 1) *clear = 1;
    }
    if (o[40] != p[40] || o[41] != p[41] || o[44] != p[44] || o[45] != p[45]) same = 0;
    if (o[48] != p[48] || o[49] != p[49] || o[50] != p[50] || o[51] != p[51]) same = 0;
    if (o[40] && (o[42] & 0xff) % 3 == 1) *clear = 1;
    if (o[44] && (o[46] & 0xff) % 3 == 1) *clear = 1;
    return same;
}
// VICTORY_MERGE_DRAWS=1: a run of indirect mesh draws of one pipeline with only their user data changing between
// them runs as one indirect draw of the merged pipeline (victory-shader `Options::merged_draws`), which finds each
// thread group's draw in a draw table: dwords 0 the draws, 1 and 2 the mesh stage's user-data stride and first row,
// 3 and 4 the pixel stage's, from 8 each draw's first group in the merged grid and then the grid's end. A compute
// pass before the render pass sums the draws' groups (`merge_runs`). Counters per 5 s with
// VICTORY_METAL_GPU_TIMES (`merge_n`).
static int merge_draws_on(void)
{
    static int on = -1;
    if (on < 0) {
        const char *e = getenv("VICTORY_MERGE_DRAWS");
        on = e && !strcmp(e, "1");
        if (on) fprintf(stderr, "victory_metal: VICTORY_MERGE_DRAWS=1: runs of indirect mesh draws run as one draw each\n");
    }
    return on;
}
enum { MERGE_IN, MERGE_OUT, MERGE_RUNS, MERGE_MERGED, MERGE_NOT_ARGS_ONLY, MERGE_OUTSIDE, MERGE_COUNTED,
       MERGE_NO_VARIANT, MERGE_SPLIT, MERGE_NO_SPACE, MERGE_COUNTERS };
static _Atomic u64 merge_n[MERGE_COUNTERS];
// MERGE_NOT_ARGS_ONLY by the kind (K_*, 31 for any above) of the first command other than arguments after
// the run's last draw: what breaks runs (VICTORY_METAL_GPU_TIMES prints it with the merge line).
static _Atomic u64 merge_break[32];
static const char *const k_name[32] = {
    "?", "dispatch", "barrier", "copy", "fill", "pass", "end pass", "render pipeline", "raster", "viewports",
    "scissors", "blend color", "stencil ref", "args", "draw", "draw indexed", "draw mesh", "upload", "download",
    "draw geometry", "copy texture", "indirect", "vertex buffers", "sync depth", "ambient", "clear uav",
    "expand rects indirect", "margs", "pargs", "?", "?", "other"};
// At most 128 draws a run (the merged program's search takes seven steps), 512 runs a pass.
#define MERGE_MAX_RUN 128
struct merge_run {
    u64 pipeline;         // the merged pipeline
    u64 table_off;        // the draw table, in scratch
    u64 args_off;         // the merged draw's arguments {groups, 1, 1}, in scratch
    const u64 *margs[4];  // the run's first draw's K_MARGS operands by stage (fragment 1, mesh 2)
    u64 groups;           // a run of direct draws (K_DRAW_MESH): its groups in all, known here (`args_off` unused)
};
// A run of direct mesh draws (K_DRAW_MESH, each with its K_MARGS, `victory-gpu`'s VICTORY_MERGE_DIRECT) of one
// pipeline, with only their arguments between them and groups in x alone, runs as one draw of the merged pipeline
// too: their groups are in the stream, so the draw table is written here and no compute pass sums anything.
// `dmm_*`: such runs and the draws they took, per 5 s with VICTORY_METAL_GPU_TIMES.
static _Atomic u64 dmm_runs, dmm_draws;
struct merge_job {
    uint32_t table_off, addrs_off, args_off, n;
};
// VICTORY_METAL_MESH_N00=1 (off by default until it is measured; from the WinMac port's WINMAC_METAL_MESH_N00, GPL-3.0):
// an indirect mesh draw's record whose first count is not zero runs as (n, 1, 1). The title writes such records as
// (n, 0, 0), which the clamp of the other two counts to at most 1 leaves at no group at all (in the WinMac port the
// sand next to the camera drew black). (0, y, z) stays empty. In the three kernels that work out a record's groups:
// the clamp (CLAMP_SOURCE), the draw merge's sums (MERGE_SOURCE) and the mesh pull's prep (PULL_SOURCE), by the
// macro MESH_N00; a direct draw's groups are the stream's as before. With it VICTORY_METAL_N00_COUNT counts the same
// records of the mesh pull as without it (x above 0 and y or z 0), which now have groups: the records it gave life.
static int mesh_n00(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_MESH_N00");
        on = v && strcmp(v, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_MESH_N00=1: indirect mesh records (n, 0, 0) run as (n, 1, 1)\n");
    }
    return on;
}
// The compile options of those kernels' libraries: nil without the switch, as before it.
static MTLCompileOptions *mesh_n00_options(void)
{
    if (!mesh_n00()) return nil;
    MTLCompileOptions *co = [MTLCompileOptions new];
    co.preprocessorMacros = @{@"MESH_N00": @1};
    return co;
}
static const char *MERGE_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct MergeJob { uint table_off, addrs_off, args_off, n; };\n"
    "kernel void merge_runs(device const MergeJob *jobs [[buffer(0)]], device uchar *base [[buffer(1)]],\n"
    "                       uint tg [[threadgroup_position_in_grid]], uint lane [[thread_index_in_threadgroup]]) {\n"
    "    threadgroup uint sums[128];\n"
    "    MergeJob j = jobs[tg];\n"
    "    device uint *table = (device uint *)(base + j.table_off);\n"
    "    device const ulong *addrs = (device const ulong *)(base + j.addrs_off);\n"
    "    uint groups = 0;\n"
    "    if (lane < j.n) {\n"
    "        device const uint *a = (device const uint *)addrs[lane];\n"
    "#ifdef MESH_N00\n"
    "        groups = min(a[0], 65535u);\n"
    "#else\n"
    "        groups = min(a[0], 65535u) * min(a[1], 1u) * min(a[2], 1u);\n"
    "#endif\n"
    "    }\n"
    "    sums[lane] = groups;\n"
    "    threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "    for (uint step = 1; step < 128; step <<= 1) {\n"
    "        uint add = lane >= step ? sums[lane - step] : 0u;\n"
    "        threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "        sums[lane] += add;\n"
    "        threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "    }\n"
    "    if (lane < j.n) table[8 + lane] = sums[lane] - groups;\n"
    "    if (lane == 0) {\n"
    "        uint end = sums[j.n - 1];\n"
    "        table[8 + j.n] = end;\n"
    "        uint total = min(end, 65535u);\n"
    "        device uint *g = (device uint *)(base + j.args_off);\n"
    "        g[0] = total; g[1] = total ? 1u : 0u; g[2] = total ? 1u : 0u;\n"
    "    }\n"
    "}\n";
static id<MTLComputePipelineState> merge_runs_pipeline(void)
{
    static id<MTLComputePipelineState> made;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:MERGE_SOURCE] options:mesh_n00_options() error:&e];
        id<MTLFunction> f = [l newFunctionWithName:@"merge_runs"];
        made = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
        if (!made) fprintf(stderr, "victory_metal: the draw merge's compute did not build: %s\n", e.localizedDescription.UTF8String ?: "?");
    });
    return made;
}
// Whether two draws' K_MARGS operands (`a`, `b`, either may be NULL) agree everywhere but in their user data and the
// draw-table address: one merged draw can take both.
static int margs_alike(const u64 *a, const u64 *b)
{
    if (!a || !b) return a == b;
    for (int i = 0; i < 9; i++) if (i != 1 && a[i] != b[i]) return 0;
    const uint8_t *x = (const uint8_t *)(uintptr_t)a[1], *y = (const uint8_t *)(uintptr_t)b[1];
    u64 len = a[2], u0 = a[5], u1 = a[5] + 4 * a[6], t0 = a[7], t1 = a[7] == ~0ull ? a[7] : a[7] + 8;
    if (!x || !y) return 0;
    for (u64 at = 0; at < len;) {
        if (at >= u0 && at < u1) { at = u1; continue; }
        if (t0 != ~0ull && at >= t0 && at < t1) { at = t1; continue; }
        u64 end = len;
        if (u0 > at && u0 < end) end = u0;
        if (t0 != ~0ull && t0 > at && t0 < end) end = t0;
        if (memcmp(x + at, y + at, end - at)) return 0;
        at = end;
    }
    return 1;
}
// (OBJ is defined further down the file.)
#define MERGE_OBJ(handle) ((__bridge id)(void *)(uintptr_t)(handle))
// One stage's root arguments `bytes` (with a GPU address written at `patch` if not ~0) at buffer 2 and its heaps at
// 0 and 1, as K_ARGS binds them; through the argument ring when it has room.
static void merge_bind(id<MTLRenderCommandEncoder> render, int stage, id<MTLBuffer> tlab, uint8_t *tlab_ptr, u64 *tlab_used,
                       u64 tlab_cap, int *cur_rtlab, u64 (*cur_rh)[2], const void *bytes, u64 len, u64 h0, u64 h1,
                       u64 patch, u64 value)
{
    uint8_t local[4096];
    const void *src = bytes;
    int use_tlab = tlab_ptr && len && *tlab_used + len <= tlab_cap;
    u64 toff = 0;
    if (use_tlab) {
        toff = *tlab_used;
        memcpy(tlab_ptr + toff, bytes, len);
        if (patch != ~0ull && patch + 8 <= len) memcpy(tlab_ptr + toff + patch, &value, 8);
        *tlab_used += (len + 15) & ~15ull;
    } else if (patch != ~0ull && len <= sizeof local && patch + 8 <= len) {
        memcpy(local, bytes, len);
        memcpy(local + patch, &value, 8);
        src = local;
    }
    if (stage == 1) {
        if (h0 && cur_rh[1][0] != h0) { [render setFragmentBuffer:MERGE_OBJ(h0) offset:0 atIndex:0]; cur_rh[1][0] = h0; }
        if (h1 && cur_rh[1][1] != h1) { [render setFragmentBuffer:MERGE_OBJ(h1) offset:0 atIndex:1]; cur_rh[1][1] = h1; }
        if (use_tlab) {
            if (!cur_rtlab[1]) { [render setFragmentBuffer:tlab offset:toff atIndex:2]; cur_rtlab[1] = 1; }
            else [render setFragmentBufferOffset:toff atIndex:2];
        } else if (len) { [render setFragmentBytes:src length:len atIndex:2]; cur_rtlab[1] = 0; }
    } else if (stage == 2) {
        if (h0 && cur_rh[2][0] != h0) { [render setMeshBuffer:MERGE_OBJ(h0) offset:0 atIndex:0]; cur_rh[2][0] = h0; }
        if (h1 && cur_rh[2][1] != h1) { [render setMeshBuffer:MERGE_OBJ(h1) offset:0 atIndex:1]; cur_rh[2][1] = h1; }
        if (use_tlab) {
            if (!cur_rtlab[2]) { [render setMeshBuffer:tlab offset:toff atIndex:2]; cur_rtlab[2] = 1; }
            else [render setMeshBufferOffset:toff atIndex:2];
        } else if (len) { [render setMeshBytes:src length:len atIndex:2]; cur_rtlab[2] = 0; }
    }
}
// Encoders made, and the blit-type commands behind the blit ones.
static _Atomic u64 enc_compute, enc_blit, cmd_copy, cmd_fill, cmd_upload, cmd_copytex, cmd_download, cmd_clearuav;
// VICTORY_METAL_CPU_TIMES=1: compute encoders by why they were opened (ENC_*), and depth twin syncs by mode
// (K_SYNC_DEPTH: 0 u16->d, 1 d->u16, 2 u32->d, 3 d->u32, 4 u8->s, 5 s->u8) with the texels' bytes they move.
enum { ENC_TITLE, ENC_PASS_PREP, ENC_INDIRECT_SPLIT, ENC_DEPTH_SYNC, ENC_CLEAR_UAV, ENC_MESH_PULL, ENC_CAUSES };
static _Atomic u64 enc_cause[ENC_CAUSES], sync_depth_n[6], sync_depth_bytes;
// VICTORY_METAL_TIMELINE=1: every 20 s the last 40 command buffers (commit, GPU start and end, completed handler) and the
// presents between them, in ms from the first commit: where a frame waits.
struct tl_ev { u64 serial; double commit, gs, ge, hdl; unsigned ne_c, nd, ne_r, ndraw; };
static struct tl_ev tl_ring[64];
static unsigned tl_head;
static double tl_pres[32];
static unsigned tl_phead;
static os_unfair_lock tl_lock = OS_UNFAIR_LOCK_INIT;
static double tl_last_dump;
static int tl_slow;      // a present came more than tl_limit ms after the one before: dump at the next completed buffer
static double tl_slow_at, tl_slow_gap, tl_slow_before[3];
static double tl_now(void)
{
    static mach_timebase_info_data_t base;
    if (!base.denom) mach_timebase_info(&base);
    return (double)mach_absolute_time() * base.numer / base.denom / 1e9;
}
static int tl_on(void)
{
    static int on = -1;
    if (on < 0) on = getenv("VICTORY_METAL_TIMELINE") != NULL;
    return on;
}
// VICTORY_METAL_TIMELINE=<ms>[,<s>] (ms 10 or more): a slow frame is a present more than <ms> after the one before
// (else 45 ms), a dump comes at most once in <s> seconds (else 6), and only for slow frames (no dump every 60 s).
static double tl_limit_s = 0.045, tl_space_s = 6.0;
static int tl_slow_only;
static void tl_setup(void)
{
    static int done;
    if (done) return;
    done = 1;
    const char *v = getenv("VICTORY_METAL_TIMELINE");
    double ms = v ? atof(v) : 0;
    if (ms < 10) return;
    tl_limit_s = ms / 1e3; tl_slow_only = 1;
    const char *c = strchr(v, ',');
    if (c && atof(c + 1) > 0) tl_space_s = atof(c + 1);
    fprintf(stderr, "victory_metal: VICTORY_METAL_TIMELINE=%s: the command buffers around a present more than %.0f ms after the one before, at most once in %.1f s\n", v, ms, tl_space_s);
}
static void tl_dump(void)
{
    unsigned n = tl_head < 40 ? tl_head : 40, first = tl_head - n;
    double t0 = tl_ring[first % 64].commit;
    for (unsigned i = 0; i < n; i++) {
        struct tl_ev *e = &tl_ring[(first + i) % 64];
        double prev = i ? tl_ring[(first + i - 1) % 64].commit : t0 - 1;
        for (unsigned k = 0; k < 32 && k < tl_phead; k++) {
            double pt = tl_pres[k];
            if (pt > prev && pt <= e->commit) fprintf(stderr, "victory_metal: timeline PRESENT +%.2f\n", (pt - t0) * 1e3);
        }
        fprintf(stderr, "victory_metal: timeline s%llu commit +%.2f gpu +%.2f..+%.2f (%.2f ms) handler +%.2f | %u compute enc %u dispatches, %u passes %u draws\n", e->serial,
                (e->commit - t0) * 1e3, (e->gs - t0) * 1e3, (e->ge - t0) * 1e3, (e->ge - e->gs) * 1e3, (e->hdl - t0) * 1e3, e->ne_c, e->nd, e->ne_r, e->ndraw);
    }
}
static _Atomic u64 *error_word;
// Nanoseconds the GPU spent running command buffers, summed.
static _Atomic u64 *gpu_word;

static u64 now_ns(void)
{
    static mach_timebase_info_data_t base;
    if (!base.denom) mach_timebase_info(&base);
    return mach_absolute_time() * base.numer / base.denom;
}

#define SAY(field, ...) snprintf(field, sizeof(field), __VA_ARGS__)
#define OBJ(handle) ((__bridge id)(void *)(uintptr_t)(handle))

// Log only: the Metal objects handed out and not yet let go, by kind, for say_memory's "live objects" line (a few
// protocol checks and an atomic add where an object is made and where it goes). What the device holds beyond the
// wraps, buffers and heaps of the "by kind" line is looked for among these: textures outside heaps are counted there
// in bytes (allocatedSize), here in number, as are views, which have no bytes of their own, and the states.
enum { LO_TEX, LO_TEX_HEAP, LO_TEX_VIEW, LO_BUF, LO_BUF_HEAP, LO_HEAP, LO_RENDER, LO_COMPUTE, LO_DEPTH, LO_SAMPLER, LO_OTHER, LO_N };
static _Atomic long long lo_v[LO_N];
static int lo_kind(id object)
{
    if ([object conformsToProtocol:@protocol(MTLTexture)]) {
        id<MTLTexture> t = object;
        return (t.parentTexture != nil || t.buffer != nil) ? LO_TEX_VIEW : t.heap != nil ? LO_TEX_HEAP : LO_TEX;
    }
    if ([object conformsToProtocol:@protocol(MTLBuffer)]) return ((id<MTLBuffer>)object).heap != nil ? LO_BUF_HEAP : LO_BUF;
    if ([object conformsToProtocol:@protocol(MTLHeap)]) return LO_HEAP;
    if ([object conformsToProtocol:@protocol(MTLRenderPipelineState)]) return LO_RENDER;
    if ([object conformsToProtocol:@protocol(MTLComputePipelineState)]) return LO_COMPUTE;
    if ([object conformsToProtocol:@protocol(MTLDepthStencilState)]) return LO_DEPTH;
    if ([object conformsToProtocol:@protocol(MTLSamplerState)]) return LO_SAMPLER;
    return LO_OTHER;
}
static u64 hand_out(id object)
{
    if (object) atomic_fetch_add_explicit(&lo_v[lo_kind(object)], 1, memory_order_relaxed);
    return (u64)(uintptr_t)(__bridge_retained void *)object;
}

// Textures promoted to one with more usage (`promote_texture`): the old texture's handle and each of its
// views' handles name the new texture or its view of the same place wherever a stream or a present names
// them, so that commands recorded before the promotion and submitted after it use the new one. Each entry
// holds its new object and goes when release_handle lets go of its old handle (VIctory releases a handle
// only once no recorded or in-flight stream names it), never earlier, and never later: a released handle's
// address may come back as another object's.
static os_unfair_lock remap_lock = OS_UNFAIR_LOCK_INIT;
static NSMutableDictionary<NSNumber *, id> *remap_map;
static _Atomic u64 remap_n;
static u64 remap_slow(u64 handle)
{
    os_unfair_lock_lock(&remap_lock);
    id to = remap_map[@(handle)];
    os_unfair_lock_unlock(&remap_lock);
    return to ? (u64)(uintptr_t)(__bridge void *)to : handle;
}
static inline u64 remap(u64 handle)
{
    return handle && atomic_load_explicit(&remap_n, memory_order_acquire) ? remap_slow(handle) : handle;
}
// A texture a stream or a present names: its promoted twin, if it has one.
#define TOBJ(handle) OBJ(remap(handle))
static void remap_drop(u64 handle)
{
    if (!atomic_load_explicit(&remap_n, memory_order_acquire)) return;
    @autoreleasepool {
        id gone = nil;
        os_unfair_lock_lock(&remap_lock);
        NSNumber *k = @(handle);
        gone = remap_map[k];
        if (gone) { [remap_map removeObjectForKey:k]; atomic_fetch_sub(&remap_n, 1); }
        os_unfair_lock_unlock(&remap_lock);
        gone = nil;
    }
}

// Bytes held outside the heap pools, by kind: wrapped title memory, standalone
// buffers and standalone textures. Printed by say_memory.
static _Atomic long long mem_wrap, mem_buf, mem_tex;
// make_buffer's buffers (the title's physical-page sections, mostly): made in the buffer heaps and let go from them
// (count, bytes), and made standalone; with the released objects still held for the GPU (VICTORY_METAL_HOLD_RELEASE),
// printed by say_memory as a "section buffers" line: whether the "buf heaps" use that grows in play is sections the
// title keeps or ones that never come back. Counting only, always on (a few atomic adds a section).
static _Atomic u64 sb_made_n, sb_made_b, sb_solo_n, sb_solo_b, sb_gone_n, sb_gone_b;
static unsigned long held_count(void);
static NSMutableArray<id<MTLHeap>> *tex_heaps, *rt_heaps, *buf_heaps;
// Guard the pools: tex_heap_lock for tex_heaps and rt_heaps, buf_heap_lock for buf_heaps.
static os_unfair_lock tex_heap_lock = OS_UNFAIR_LOCK_INIT;
static os_unfair_lock buf_heap_lock = OS_UNFAIR_LOCK_INIT;
static double pool_used;
static double pool_gib(NSMutableArray<id<MTLHeap>> *pool, int *n)
{
    double t = 0, u = 0;
    *n = (int)pool.count;
    for (id<MTLHeap> h in pool) { t += h.size; u += h.usedSize; }
    pool_used = u / 1073741824.0;
    return t / 1073741824.0;
}

// GPU memory and residency summary, reported on GPU errors and refused wraps.
// The render targets' pool's placement heaps alive now and their bytes (entry 30; VICTORY_METAL_ALIAS_SHARE).
static _Atomic long long placed_heaps, placed_heap_bytes;
static void say_memory(const char *when)
{
    int nt = 0, nr = 0, nb = 0;
    if (atomic_load(&placed_heaps))
        fprintf(stderr, "victory_metal: render targets' pool heaps %lld (%.2f GiB)\n", atomic_load(&placed_heaps), atomic_load(&placed_heap_bytes) / 1073741824.0);
    // Other threads add and prune heaps meanwhile: enumerating a pool unlocked threw NSGenericException.
    os_unfair_lock_lock(&tex_heap_lock);
    double gt = pool_gib(tex_heaps, &nt), ut = pool_used, gr = pool_gib(rt_heaps, &nr), ur = pool_used;
    os_unfair_lock_unlock(&tex_heap_lock);
    os_unfair_lock_lock(&buf_heap_lock);
    double gb = pool_gib(buf_heaps, &nb), ub = pool_used;
    os_unfair_lock_unlock(&buf_heap_lock);
    fprintf(stderr, "victory_metal: by kind: wraps %.2f GiB, buffers %.2f GiB, textures %.2f GiB, tex heaps %d (%.2f GiB, %.2f used), rt heaps %d (%.2f GiB, %.2f used), buf heaps %d (%.2f GiB, %.2f used)\n",
            mem_wrap / 1073741824.0, mem_buf / 1073741824.0, mem_tex / 1073741824.0, nt, gt, ut, nr, gr, ur, nb, gb, ub);
    // Log only: what is handed out and not let go yet (those held for the GPU after their release are among them
    // until they go). "textures outside heaps" are the ones whose bytes the line above gives as "textures".
    fprintf(stderr, "victory_metal: live objects: textures outside heaps %lld, in heaps %lld, views %lld; buffers and wraps %lld, buffers in heaps %lld; "
            "heaps handed out %lld; render pipelines %lld, compute pipelines %lld, depth states %lld, samplers %lld; other %lld\n",
            atomic_load(&lo_v[LO_TEX]), atomic_load(&lo_v[LO_TEX_HEAP]), atomic_load(&lo_v[LO_TEX_VIEW]), atomic_load(&lo_v[LO_BUF]),
            atomic_load(&lo_v[LO_BUF_HEAP]), atomic_load(&lo_v[LO_HEAP]), atomic_load(&lo_v[LO_RENDER]), atomic_load(&lo_v[LO_COMPUTE]),
            atomic_load(&lo_v[LO_DEPTH]), atomic_load(&lo_v[LO_SAMPLER]), atomic_load(&lo_v[LO_OTHER]));
    os_unfair_lock_lock(&residency_lock);
    u64 resident = residency.allocatedSize, count = residency.allocationCount;
    os_unfair_lock_unlock(&residency_lock);
    fprintf(stderr, "victory_metal: memory at %s: device %.1f GiB allocated of %.1f GiB working set; residency set %.1f GiB in %llu allocations\n",
            when, device.currentAllocatedSize / 1073741824.0, device.recommendedMaxWorkingSetSize / 1073741824.0,
            resident / 1073741824.0, count);
    {
        static u64 p_made_n, p_made_b, p_gone_n, p_gone_b;
        const u64 mn = atomic_load(&sb_made_n), mb = atomic_load(&sb_made_b), gn = atomic_load(&sb_gone_n), gb2 = atomic_load(&sb_gone_b);
        fprintf(stderr, "victory_metal: section buffers: in heaps made %llu (%.1f MiB) and let go %llu (%.1f MiB) since the line before; "
                "live %lld (%.1f MiB); made %llu (%.1f MiB) and let go %llu (%.1f MiB) in all; standalone made %llu (%.1f MiB); "
                "released objects held for the GPU %lu\n",
                mn - p_made_n, (mb - p_made_b) / 1048576.0, gn - p_gone_n, (gb2 - p_gone_b) / 1048576.0,
                (long long)(mn - gn), ((double)mb - (double)gb2) / 1048576.0, mn, mb / 1048576.0, gn, gb2 / 1048576.0,
                atomic_load(&sb_solo_n), atomic_load(&sb_solo_b) / 1048576.0, held_count());
        p_made_n = mn; p_made_b = mb; p_gone_n = gn; p_gone_b = gb2;
    }
}

// VICTORY_METAL_CPU_TIMES=1: time spent waiting for the residency lock and adding in make_resident, and committing the set in submit.
static _Atomic u64 rs_ns[4], rs_n[4];
static void keep_resident(void);
static int rs_on(void)
{
    static int on = -1;
    if (on < 0) on = getenv("VICTORY_METAL_CPU_TIMES") != NULL;
    return on;
}
// VICTORY_METAL_ASYNC_RESIDENCY=1: new allocations are committed to the residency set by a background thread about 2 ms after
// they were added (several adds share one commit), so submit usually finds the set committed. A commit costs per added
// allocation (about 0.35 ms for wrapped memory in the 160-185 s scene change of the boat run) and ran on the submit
// thread with the residency lock held. Off by default.
static dispatch_semaphore_t res_sem;
static _Atomic int res_pending, res_ready;
static void *res_worker(void *arg)
{
    (void)arg;
    pthread_setname_np("victory-residency");
    for (;;) {
        dispatch_semaphore_wait(res_sem, DISPATCH_TIME_FOREVER);
        usleep(2000);
        atomic_store(&res_pending, 0);
        @autoreleasepool {
            os_unfair_lock_lock(&residency_lock);
            if (residency_dirty) {
                u64 rc0 = rs_on() ? now_ns() : 0;
                [residency commit];
                residency_dirty = 0;
                // As submit's own commit does: asked for at once, not left to the GPU's first use.
                if (detach_on()) { keep_resident(); residency_unrequested = 0; }
                else if (res_batch() && residency_unrequested) { keep_resident(); residency_unrequested = 0; }
                if (rc0) { atomic_fetch_add(&rs_ns[3], now_ns() - rc0); atomic_fetch_add(&rs_n[3], 1); }
            }
            os_unfair_lock_unlock(&residency_lock);
        }
    }
    return NULL;
}
static void res_kick(void)
{
    static int async = -1;
    if (async < 0) { const char *e = getenv("VICTORY_METAL_ASYNC_RESIDENCY"); async = e && strcmp(e, "0") != 0; }
    if (!async) return;
    if (atomic_exchange(&res_pending, 1)) return;
    static _Atomic int started;
    if (!atomic_exchange(&started, 1)) {
        res_sem = dispatch_semaphore_create(0);
        atomic_store(&res_ready, 1);
        pthread_t th;
        pthread_create(&th, NULL, res_worker, NULL);
        pthread_detach(th);
    }
    while (!atomic_load(&res_ready)) sched_yield();
    dispatch_semaphore_signal(res_sem);
}
static void make_resident(id<MTLAllocation> allocation)
{
    u64 t0 = rs_on() ? now_ns() : 0;
    os_unfair_lock_lock(&residency_lock);
    u64 t1 = t0 ? now_ns() : 0;
    [residency addAllocation:allocation];
    residency_dirty = 1;
    residency_unrequested = 1;
    os_unfair_lock_unlock(&residency_lock);
    if (t0) {
        atomic_fetch_add(&rs_ns[0], t1 - t0); atomic_fetch_add(&rs_n[0], 1);
        atomic_fetch_add(&rs_ns[1], now_ns() - t1); atomic_fetch_add(&rs_n[1], 1);
    }
    res_kick();
}
// A new buffer heap: added, committed and asked for at once, on the calling thread, before any buffer of it is
// handed out. Its buffers back title memory (physical-page sections, named in the page tables as soon as they
// are mapped) and upload staging, so the GPU can reach one within the same frame, from a command buffer being
// encoded or one already in flight; left to the background commit, a 256 MiB heap took 93 ms to commit in the
// run of 2026-12-09 (1080p), and the one GPU address fault of that run fell in those seconds, with the new heap
// in the memory snapshot of the error. Whatever the residency switches: a heap is made a few times a run.
static void make_resident_now(id<MTLAllocation> allocation)
{
    os_unfair_lock_lock(&residency_lock);
    u64 rc0 = now_ns();
    [residency addAllocation:allocation];
    [residency commit];
    keep_resident();
    residency_dirty = 0;
    residency_unrequested = 0;
    atomic_fetch_add(&res_commits, 1);
    atomic_fetch_add(&res_commit_ns, now_ns() - rc0);
    if (rs_on()) { atomic_fetch_add(&rs_ns[2], now_ns() - rc0); atomic_fetch_add(&rs_n[2], 1); }
    os_unfair_lock_unlock(&residency_lock);
}

// VICTORY_METAL_RESIDENCY_DETACH=1 (after winmac's switch of that name, GPL-3.0, tools/macos/metal-bridge.sh): the
// residency set is not attached to the queue, here or to a queue made after a dead one; it is asked to be resident
// after each of its commits instead (whatever VICTORY_METAL_RESIDENCY_BATCH says) and every
// VICTORY_METAL_RESIDENCY_KEEP ms (250 unless set) by a thread of its own. Attached, every submission requires the
// whole set to be wired, and the GPU driver's collector of wired memory, above its low water mark, unwires 8 to 12
// GiB that the next submission wires again for 100 to 240 ms (winmac's finding, docs/macos.md). Without the
// thread's asking winmac saw the picture black for seconds: with DETACH the thread is on whatever KEEP says but 0.
// Off by default.
static int detach_on(void)
{
    static int on = -1;
    if (on < 0) { const char *e = getenv("VICTORY_METAL_RESIDENCY_DETACH"); on = e && strcmp(e, "0") != 0; }
    return on;
}
// The keeping thread's period in ms (0: none): VICTORY_METAL_RESIDENCY_KEEP, by default 250 with DETACH and 0
// without; with DETACH at least 1.
static int keep_ms(void)
{
    static int ms = -1;
    if (ms < 0) {
        const char *e = getenv("VICTORY_METAL_RESIDENCY_KEEP");
        ms = e ? atoi(e) : (detach_on() ? 250 : 0);
        if (ms < 0) ms = 0;
        if (detach_on() && ms == 0) ms = 250;
    }
    return ms;
}
// Whether a commit of the set asks for its residency at once.
static int ask_after_commit(void) { return res_batch() || detach_on(); }
static _Atomic u64 keep_ns, keep_n, keep_worst;
// Asks for the set's residency, timed for the "residency requests" line: every request after the first (a new
// heap's, a commit's, the keeping thread's). Timed only where the line is said: with the keeping thread, or with
// VICTORY_METAL_CPU_TIMES=1 (no instrument is on without its switch). Called with residency_lock held.
static void keep_resident(void)
{
    if (!rs_on() && keep_ms() == 0) { [residency requestResidency]; return; }
    u64 t = now_ns();
    [residency requestResidency];
    u64 d = now_ns() - t;
    atomic_fetch_add(&keep_ns, d);
    atomic_fetch_add(&keep_n, 1);
    u64 w = atomic_load(&keep_worst);
    while (d > w && !atomic_compare_exchange_weak(&keep_worst, &w, d)) {}
}
// The requests' line, every 5 s (log only): how many, their time in all and the longest. Said by the keeping
// thread where there is one (VICTORY_METAL_RESIDENCY_DETACH, _KEEP); without it at a submission, with
// VICTORY_METAL_CPU_TIMES=1 only: whether any request is long without DETACH too.
static void residency_say(u64 now)
{
    static _Atomic u64 said;
    u64 last = atomic_load(&said);
    if (!last) { atomic_compare_exchange_strong(&said, &last, now); return; }
    if (now - last < 5000000000ull || !atomic_compare_exchange_strong(&said, &last, now)) return;
    u64 n = atomic_exchange(&keep_n, 0), ns = atomic_exchange(&keep_ns, 0), w = atomic_exchange(&keep_worst, 0);
    fprintf(stderr, "victory_metal: residency requests (5 s, detached %d, keep %d ms): %llu, %.1f ms in all, longest %.1f ms\n",
            detach_on(), keep_ms(), n, ns / 1e6, w / 1e6);
}
// VICTORY_METAL_WIRED_WATCH=1 (log only; on with the keeping thread too): the host's wired memory read every 250 ms
// (host_statistics64), and a line whenever it has fallen more than 0.5 GiB below its high since the line before:
// the driver's collector at work. vm_stat every 5 s catches a fall that is back within 240 ms one time in 20.
static int wired_watch_on(void)
{
    static int on = -1;
    if (on < 0) { const char *e = getenv("VICTORY_METAL_WIRED_WATCH"); on = (e && strcmp(e, "0") != 0) || keep_ms() > 0; }
    return on;
}
static u64 wired_bytes(void)
{
    vm_statistics64_data_t vs;
    mach_msg_type_number_t n = HOST_VM_INFO64_COUNT;
    static mach_port_t host;
    if (!host) host = mach_host_self();
    if (host_statistics64(host, HOST_VM_INFO64, (host_info64_t)&vs, &n) != KERN_SUCCESS) return 0;
    return (u64)vs.wire_count * vm_kernel_page_size;
}
static void *keep_worker(void *arg)
{
    (void)arg;
    pthread_setname_np("victory-keep");
    const int ms = keep_ms();
    const u64 step_us = ms > 0 ? (u64)ms * 1000 : 250000, watch_ns = 250000000ull;
    u64 watched = 0, high = 0, high_at = 0, falls = 0;
    for (;;) {
        usleep((useconds_t)(step_us < 250000 ? step_us : 250000));
        u64 now = now_ns();
        static u64 asked;
        if (ms > 0 && now - asked >= (u64)ms * 1000000ull) {
            asked = now;
            @autoreleasepool {
                os_unfair_lock_lock(&residency_lock);
                keep_resident();
                os_unfair_lock_unlock(&residency_lock);
            }
        }
        if (now - watched >= watch_ns) {
            watched = now;
            u64 w = wired_bytes();
            if (w >= high) { high = w; high_at = now; }
            else if (high - w > (512ull << 20)) {
                falls++;
                fprintf(stderr, "victory_metal: wired fell %.2f GiB (%.2f to %.2f GiB) in %.0f ms since its high, at %.1f s; falls %llu\n",
                        (high - w) / 1073741824.0, high / 1073741824.0, w / 1073741824.0, (now - high_at) / 1e6, tl_now(), falls);
                high = w; high_at = now;
            }
        }
        if (ms > 0) residency_say(now);
    }
    return NULL;
}

// 27: makes a buffer made without residency (make_buffer with `ok` 2 on entry) resident, and is back only when it
// is: added, committed and asked for here, under the residency lock, as make_resident_now does, not left to the
// background commit or the next submission (after winmac's call 17, GPL-3.0: one of its submissions failed with
// "Invalid Resource" when the buffer was only on the pending list). The caller asks once a buffer. Out: what it
// took, and (for tests) whether the buffer was in the set already and whether it lies in a heap.
struct resident_args { u64 handle, ns, was, in_heap; };
static NTSTATUS resident(void *p)
{
    struct resident_args *a = p;
    @autoreleasepool {
        if (!a->handle) return 0;
        id<MTLAllocation> b = (id<MTLAllocation>)OBJ(a->handle);
        u64 t = now_ns();
        os_unfair_lock_lock(&residency_lock);
        a->was = [residency containsAllocation:b];
        os_unfair_lock_unlock(&residency_lock);
        make_resident_now(b);
        a->ns = now_ns() - t;
        // (A heap itself may be asked about, by tests: it lies in none and has no such method.)
        a->in_heap = [(id)b respondsToSelector:@selector(heap)] && [(id<MTLResource>)b heap] != nil;
    }
    return 0;
}

// fault priority: begin (tools/macos/tests/fault-priority.sh compiles what is between these two lines)
// VICTORY_FAULT_PRIORITY=1 (off by default; from WinMac's #625, mattvicemusic, GPL-3.0): under Rosetta macOS hands
// every page fault of the process to one thread of Apple's runtime, com.apple.rosetta.exceptionserver, and only then
// does Wine's handler run in the thread that made it. That thread has macOS's ordinary priority, 31, below the title's
// recording threads (40) and its frame thread (63): while those fill the cores, a write to a page we guard
// (crates/victory-gpu/src/watch.rs) waits for one of them to give its core up. With the switch it runs at 63, the
// highest that is not real-time, and fixed; it sleeps between faults. `log`: only says what priority it has.
// The priority of that thread (0: there is none, no Rosetta), and with `raise` the one it had before; `now`: after it.
static int fault_thread_priority(int raise, int *now)
{
    thread_act_array_t list = NULL;
    mach_msg_type_number_t n = 0;
    int was = 0;
    if (task_threads(mach_task_self(), &list, &n) != KERN_SUCCESS) return 0;
    for (mach_msg_type_number_t i = 0; i < n; i++) {
        thread_extended_info_data_t who;
        mach_msg_type_number_t size = THREAD_EXTENDED_INFO_COUNT;
        if (thread_info(list[i], THREAD_EXTENDED_INFO, (thread_info_t)&who, &size) == KERN_SUCCESS
            && !strncmp(who.pth_name, "com.apple.rosetta.exceptionserver", sizeof who.pth_name)) {
            was = *now = who.pth_priority;
            if (raise) {
                thread_extended_policy_data_t fixed = { .timeshare = 0 };
                thread_precedence_policy_data_t ahead = { .importance = 63 }; // from 31: macOS stops at 63
                thread_policy_set(list[i], THREAD_EXTENDED_POLICY, (thread_policy_t)&fixed, THREAD_EXTENDED_POLICY_COUNT);
                thread_policy_set(list[i], THREAD_PRECEDENCE_POLICY, (thread_policy_t)&ahead, THREAD_PRECEDENCE_POLICY_COUNT);
                // (What macOS made of it, not what was asked for.)
                size = THREAD_EXTENDED_INFO_COUNT;
                if (thread_info(list[i], THREAD_EXTENDED_INFO, (thread_info_t)&who, &size) == KERN_SUCCESS) *now = who.pth_priority;
            }
        }
        mach_port_deallocate(mach_task_self(), list[i]);
    }
    vm_deallocate(mach_task_self(), (vm_address_t)list, n * sizeof *list);
    return was;
}

static void fault_priority(void)
{
    const char *asked = getenv("VICTORY_FAULT_PRIORITY");
    if (!asked || !*asked || !strcmp(asked, "0")) return;
    const int raise = !strcmp(asked, "1");
    if (!raise && strcmp(asked, "log")) {
        fprintf(stderr, "victory_metal: VICTORY_FAULT_PRIORITY=%s: neither 1 nor log: off\n", asked);
        return;
    }
    int now = 0;
    const int was = fault_thread_priority(raise, &now);
    if (!was) fprintf(stderr, "victory_metal: VICTORY_FAULT_PRIORITY=%s: no thread of Rosetta's for page faults found: nothing changed\n", asked);
    else fprintf(stderr, "victory_metal: VICTORY_FAULT_PRIORITY=%s: Rosetta's page-fault thread had priority %d, has %d\n", asked, was, now);
}
// fault priority: end

// 0: the device, its queue, the completion event and the residency set,
// made once. `completion` and `errors` are PE words this library writes.
struct init_args { u64 abi, ok, completion, errors, gpu_ns, max_buffer, working_set, unified, max_samplers; char name[64]; char err[128]; };
static NTSTATUS init(void *p)
{
    struct init_args *a = p;
    @autoreleasepool {
        if (a->abi != ABI) {
            SAY(a->err, "the library has ABI %d and the caller %llu: rebuild both", ABI, a->abi);
            a->abi = ABI;
            return 0;
        }
        if (!device) {
            device = MTLCreateSystemDefaultDevice();
            if (lg_on()) lg_snap(lg_at_device);
            fault_priority();
            queue = [device newCommandQueueWithMaxCommandBufferCount:256];
            atomic_store(&queue_raw, (__bridge void *)queue);
            event = [device newSharedEvent];
            fence = [device newFence];
            gfence = [device newFence];
            MTLResidencySetDescriptor *rd = [MTLResidencySetDescriptor new];
            rd.label = @"victory";
            rd.initialCapacity = 4096;
            NSError *e = nil;
            residency = [device newResidencySetWithDescriptor:rd error:&e];
            if (residency) {
                [residency requestResidency];
                if (!detach_on()) [queue addResidencySet:residency];
            }
            if (residency && wired_watch_on()) {
                pthread_t th;
                pthread_create(&th, NULL, keep_worker, NULL);
                pthread_detach(th);
            }
            init_cache();
        }
        if (!device || !queue || !event || !fence || !residency) {
            SAY(a->err, "no Metal device, queue, event or residency set");
            return 0;
        }
        completion_word = (_Atomic u64 *)(uintptr_t)a->completion;
        error_word = (_Atomic u64 *)(uintptr_t)a->errors;
        gpu_word = (_Atomic u64 *)(uintptr_t)a->gpu_ns;
        a->max_buffer = device.maxBufferLength;
        a->working_set = device.recommendedMaxWorkingSetSize;
        a->unified = device.hasUnifiedMemory;
        a->max_samplers = device.maxArgumentBufferSamplerCount;
        strncpy(a->name, device.name.UTF8String, sizeof(a->name) - 1);
        a->ok = 1;
    }
    return 0;
}

// 1: nothing; the cost of a call.
static NTSTATUS nop(void *p)
{
    (void)p;
    return 0;
}

// winemac's table for D3DMetal (winemac.drv/d3dmetal.c): its first ten
// entries. client_cocoa_view is at offset 24 of the window data.
struct macdrv_functions {
    void (*init_display_devices)(int);
    void *(*get_win_data)(void *hwnd);
    void (*release_win_data)(void *data);
    void *(*get_cocoa_window)(void *hwnd, int require_on_screen);
    void *(*create_metal_device)(void);
    void (*release_metal_device)(void *device);
    void *(*view_create_metal_view)(void *view, void *device);
    void *(*view_get_metal_layer)(void *metal_view);
    void (*view_release_metal_view)(void *metal_view);
    void (*on_main_thread)(dispatch_block_t block);
};
static struct macdrv_functions *macdrv;
static CAMetalLayer *layer;
static void *metal_view;

// VICTORY_PRESENT_SCALE=screen (off by default): the layer is given the screen's scale (the pixels of the main
// display's mode over its points: 2 on a Retina panel at its default mode), so the drawable is in the screen's
// pixels. Without it the layer has the scale winemac gave it, 1: the drawable is the window's size in points
// (1720x938 for the fitted 1080p window), the picture is scaled down to that by our filter, and the system then
// doubles it to the panel, so of the 2.07 Mpx the title put out 1.61 reach the screen, enlarged. With it the picture
// is scaled once, to the panel's own pixels (3440x1876 there). The present pass then fills four times the pixels;
// its price is not measured. The main display's scale: a window on another display gets that one's.
static double present_scale(void)
{
    static double scale = -1.0;
    if (scale < 0.0) {
        const char *v = getenv("VICTORY_PRESENT_SCALE");
        double s = 0.0;
        if (v && strcmp(v, "screen") == 0) {
            CGDisplayModeRef mode = CGDisplayCopyDisplayMode(CGMainDisplayID());
            const size_t points = mode ? CGDisplayModeGetWidth(mode) : 0, pixels = mode ? CGDisplayModeGetPixelWidth(mode) : 0;
            if (mode) CGDisplayModeRelease(mode);
            s = points ? (double)pixels / (double)points : 0.0;
            if (!(s >= 1.0 && s <= 4.0)) s = 0.0;
            fprintf(stderr, s > 0.0 ? "victory_metal: VICTORY_PRESENT_SCALE=screen: the layer's scale is the main display's, %.2f (%zu pixels over %zu points); the drawable is in the screen's pixels\n"
                                    : "victory_metal: VICTORY_PRESENT_SCALE=screen: the main display's mode gives no scale (%.2f, %zu pixels over %zu points); the layer keeps its own\n",
                    s > 0.0 ? s : (points ? (double)pixels / (double)points : 0.0), pixels, points);
        } else if (v && *v && strcmp(v, "0") != 0) {
            fprintf(stderr, "victory_metal: VICTORY_PRESENT_SCALE=%s: expected screen; the layer keeps its own scale\n", v);
        }
        scale = s;
    }
    return scale;
}
// The layer's size in pixels from its bounds, on the main thread; set as
// its drawable size when it differs (the window was resized).
static CGSize fit_layer(void)
{
    __block CGSize size;
    const double asked = present_scale();
    macdrv->on_main_thread(^{
        // (Set again whenever it is not what was asked: winemac may give the layer its own scale back.)
        if (asked > 0.0 && fabs(layer.contentsScale - asked) > 0.01) layer.contentsScale = asked;
        CGSize points = layer.bounds.size;
        CGFloat scale = layer.contentsScale;
        CGSize pixels = CGSizeMake(points.width * scale, points.height * scale);
        if (pixels.width >= 1 && pixels.height >= 1 && !CGSizeEqualToSize(pixels, layer.drawableSize))
            layer.drawableSize = pixels;
        size = layer.drawableSize;
    });
    return size;
}

// VICTORY_HDR=1 (off by default): HDR10 output (`victory_gpu::hdr`). What the display can show above SDR white, for the
// title's question about HDR mode, and what the layer and the present passes take. From Florida Driving Sim ab50149
// (scripts/build/metal-bridge-hdr.sh and metal-bridge.sh; GPL-3.0-or-later; there FDS_HDR), and looked over against
// WinMac 54821e1 (tools/metal/bridge/hdr.h, GPL-3.0-or-later).
//
// The screen is asked of NSScreen once, on the main thread. The nits are the most room it can have times 100, as in
// BareMetalVI #965 (AnastasisKon, 83ae7a08, crates/baremetal-core/src/display.rs; GPL-3.0): an XDR panel says 16x and
// has 1,600 at its brightest. No more than 1,000 (ours): with 1,000 the light on concrete was seen to flicker, and
// whether a brighter peak makes it worse is not known. The room in effect is only said in the log: it is 1.0 until a
// layer with extended range is on the screen, and moves with the brightness, and the title is told once a run. The nits
// are an estimate: the system gives a ratio, not a luminance.
//
// Ours: the screen asked is the one the title's window opens on, not the best of all: the first (the one with the menu
// bar: `fit_to_client` in victory-hle takes the primary monitor's area), or the one VICTORY_WINDOW_SECONDARY names. And
// "more than 1.0" is not taken for HDR: by Apple (WWDC21, "Explore HDR rendering with EDR") an ordinary backlit screen
// has up to 2x, an external HDR10 display about 5x, an XDR panel 16x. The 2x is brightness kept back under a dimmed
// white, and a PQ picture on it loses its highlights. So 2.5 and more is HDR, here and in ZverDVD (`HDRScreen`).
// NSScreen is reached by its name and by key: this library does not link AppKit; the process does, through Wine's
// driver. Without the switch nothing is asked.
#define HDR_REFERENCE_WHITE 203.0
#define HDR_LEAST_ROOM 2.5
static float hdr_paper_white(void)
{
    const char *e = getenv("VICTORY_HDR_PAPER_WHITE");
    float nits = e ? strtof(e, NULL) : 0.0f;
    return nits > 0.0f && isfinite(nits) ? fminf(fmaxf(nits, 80.0f), 500.0f) : (float)HDR_REFERENCE_WHITE;
}
// A screen's room above SDR white: at most, and now (main thread).
static void hdr_room(id screen, double *most, double *now)
{
    *most = [[screen valueForKey:@"maximumPotentialExtendedDynamicRangeColorComponentValue"] doubleValue];
    *now = [[screen valueForKey:@"maximumExtendedDynamicRangeColorComponentValue"] doubleValue];
}
// Which of `n` screens (their frames, in the system's points: up from the first one's lower left corner) the title's
// window opens on: 0, or the one `secondary` (VICTORY_WINDOW_SECONDARY) names: "1" the only other one, "x,y" the one
// that holds this point of the Windows desktop (down from the first one's upper left corner). -1: none does.
static int hdr_screen_of(const CGRect *frames, int n, const char *secondary)
{
    double x, y; char end;
    if (n < 1) return -1;
    if (secondary && !strcmp(secondary, "1")) return n == 2 ? 1 : -1;
    if (!secondary || sscanf(secondary, " %lf , %lf %c", &x, &y, &end) != 2) return 0;
    for (int i = 0; i < n; i++) {
        const double top = frames[0].size.height - (frames[i].origin.y + frames[i].size.height);
        if (x >= frames[i].origin.x && x < frames[i].origin.x + frames[i].size.width && y >= top && y < top + frames[i].size.height) return i;
    }
    return -1;
}
// The peak the title is told of, in nits, from the most room a screen can have; 0: not an HDR screen.
static double hdr_told(double most) { return most >= HDR_LEAST_ROOM ? fmin(most * 100.0, 1000.0) : 0.0; }
static double hdr_peak(void)
{
    static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
    static double found = -1.0;
    pthread_mutex_lock(&lock);
    if (found < 0.0) {
        __block double most = 0.0;
        const char *e = getenv("VICTORY_HDR");
        if (e && *e && strcmp(e, "0")) { // (as `crate::switch::on` reads it)
            dispatch_block_t look = ^{
                // (By key: a system that answers to none of these names throws, and the title then gets SDR.)
                @try {
                    Class kind = NSClassFromString(@"NSScreen");
                    NSArray *screens = kind ? [kind valueForKey:@"screens"] : nil;
                    if (!screens.count) fprintf(stderr, "victory_metal: HDR: no screen to ask (%s)\n", kind ? "the system names none" : "AppKit is not in the process yet");
                    CGRect frames[16];
                    const int n = (int)MIN(screens.count, (NSUInteger)16);
                    for (int i = 0; i < n; i++) frames[i] = [[screens[i] valueForKey:@"frame"] rectValue];
                    const int at = hdr_screen_of(frames, n, getenv("VICTORY_WINDOW_SECONDARY"));
                    for (int i = 0; i < n; i++) {
                        double h, r;
                        hdr_room(screens[i], &h, &r);
                        fprintf(stderr, "victory_metal: HDR: screen %d of %d%s: room above SDR white %.2fx now, %.2fx at most (HDR from %.1fx)\n",
                                i + 1, n, i == at ? ", the title's" : "", r, h, HDR_LEAST_ROOM);
                        if (i == at) most = h;
                    }
                } @catch (NSException *x) {
                    fprintf(stderr, "victory_metal: HDR: the screens could not be asked: %s\n", x.reason.UTF8String ?: "?");
                    most = 0.0;
                }
            };
            if (!macdrv) macdrv = dlsym(RTLD_DEFAULT, "macdrv_functions");
            if (macdrv) macdrv->on_main_thread(look);
            else look();
        }
        found = hdr_told(most);
        if (found > 0.0) fprintf(stderr, "victory_metal: HDR: the screen is taken for one of %.0f nits (an estimate: %.2fx of 100)\n", found, most);
    }
    double h = found;
    pthread_mutex_unlock(&lock);
    return h;
}
// 37: on (0 or 1), the most in nits, the nits SDR white is shown at.
struct hdr_display_args { uint32_t on; float max_nits; float paper_white; };
static NTSTATUS hdr_display(void *p)
{
    struct hdr_display_args *a = p;
    @autoreleasepool {
        a->max_nits = (float)hdr_peak();
        a->on = a->max_nits > 0.0f;
        a->paper_white = hdr_paper_white();
    }
    return 0;
}
// The layer is in PQ: said with the layer (`make_layer`) by the layer of the title's own answer, so that the two agree.
static int hdr_layer;
// HDR10 on the layer (main thread): BT.2020 in PQ, ten bits, with extended range. The system is told that the picture
// goes up to `nits`, what the title was told (or to the interface's white, where that is set brighter), so that it fits it to what the screen has at this brightness; without
// that it may cut off what is over. As BareMetalVI #965 does (AnastasisKon, 83ae7a08, crates/baremetal-metal/src/present.rs;
// GPL-3.0), its numbers too: 0.005 nits for black, and a scale of 100, which by Apple's header a layer of ten bits
// does not use.
static void hdr_tag_layer(CAMetalLayer *l, float nits)
{
    nits = fmaxf(nits, hdr_paper_white());
    l.pixelFormat = MTLPixelFormatBGR10A2Unorm;
    CGColorSpaceRef pq = CGColorSpaceCreateWithName(kCGColorSpaceITUR_2100_PQ);
    l.colorspace = pq;
    if (pq) CGColorSpaceRelease(pq);
    l.wantsExtendedDynamicRangeContent = YES;
    if (CAEDRMetadata.available) l.EDRMetadata = [CAEDRMetadata HDR10MetadataWithMinLuminance:0.005f maxLuminance:nits opticalOutputScale:100.0f];
    // (The screen the window is really on, for the log: elsewhere than on the one asked the system brings the picture
    // down to what that one has.)
    @try {
        id screen = [[(__bridge id)metal_view valueForKey:@"window"] valueForKey:@"screen"];
        double most = 0.0, now = 0.0;
        if (screen) hdr_room(screen, &most, &now);
        fprintf(stderr, "victory_metal: HDR: the layer is BT.2020 PQ, ten bits, up to %.0f nits%s; its window's screen has %.2fx at most%s\n", nits,
                l.EDRMetadata ? "" : " (the system could not be told)", most, screen && most < HDR_LEAST_ROOM ? ": NOT an HDR screen, the system will darken the highlights" : "");
    } @catch (NSException *x) {
        fprintf(stderr, "victory_metal: HDR: the layer is BT.2020 PQ, ten bits (its window's screen is not known: %s)\n", x.reason.UTF8String ?: "?");
    }
}
// Put before PRESENT_SOURCE for a PQ layer. `out_ui` makes an SDR colour (the title's interface, the counter) BT.2020 PQ
// with white at PAPER_WHITE nits; `out_plane` does the same to an SDR picture (SCENE_PQ 0) and leaves the title's
// HDR10 one as it is (1). For an SDR layer PRESENT_SOURCE makes both the colour itself, so its passes are as ever.
static NSString *const HDR_SOURCE = @
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "#define HDR_OUT 1\n"
    "static float3 hdr_pow(float3 v, float e) {\n"
    "    return select(float3(0.0), pow(max(v, float3(1e-12)), e), v > float3(0.0));\n" // (light goes through it: 1e-7 is 0.001 nits, code 6)
    "}\n"
    "static float3 out_ui(float3 c) {\n"
    "    float3 s = saturate(c), l = select(hdr_pow((s + 0.055) / 1.055, 2.4), s / 12.92, s <= 0.04045);\n" // (sRGB's own curve)
    "    float3 w = float3(dot(l, float3(0.6274039, 0.3292830, 0.0433131)),\n"
    "                      dot(l, float3(0.0690973, 0.9195404, 0.0113623)),\n"
    "                      dot(l, float3(0.0163914, 0.0880133, 0.8955953)));\n"
    "    float3 p = hdr_pow(w * (PAPER_WHITE / 10000.0), 0.1593017578125);\n"
    "    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);\n"
    "}\n"
    // The interface over what is below it, both in PQ, mixed as light: PQ's codes are no measure of light, and a mix of
    // them is too dark or too bright where the interface is half transparent. Where it is not there, or is all there,
    // nothing is worked out and no code changes.
    "static float3 pq_light(float3 e) {\n"
    "    float3 p = hdr_pow(saturate(e), 1.0 / 78.84375);\n"
    "    return hdr_pow(max(p - 0.8359375, float3(0.0)) / (18.8515625 - 18.6875 * p), 1.0 / 0.1593017578125);\n"
    "}\n"
    "static float3 over_plane(float3 below, float4 o) {\n"
    "    if (o.a <= 0.0) return below;\n"
    "    float3 ui = out_ui(o.rgb);\n"
    "    if (o.a >= 1.0) return ui;\n"
    "    float3 p = hdr_pow(mix(pq_light(below), pq_light(ui), o.a), 0.1593017578125);\n"
    "    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);\n"
    "}\n"
    "#if SCENE_PQ\n"
    "#define out_plane(c) (c)\n"
    "#else\n"
    "#define out_plane(c) out_ui(c)\n"
    "#endif\n";

// 2: a Metal layer on window `hwnd`'s client area, through winemac. `hdr`: in PQ, the peak the title was told, in nits (0: SDR).
struct layer_args { u64 hwnd, ok, width, height, hdr; char err[128]; };
static NTSTATUS make_layer(void *p)
{
    struct layer_args *a = p;
    @autoreleasepool {
        if (!device) {
            SAY(a->err, "no device yet");
            return 0;
        }
        if (!macdrv) macdrv = dlsym(RTLD_DEFAULT, "macdrv_functions");
        if (!macdrv) {
            SAY(a->err, "winemac's macdrv_functions not found");
            return 0;
        }
        if (!layer) {
            void *data = macdrv->get_win_data((void *)a->hwnd);
            if (!data) {
                SAY(a->err, "no winemac data for the window");
                return 0;
            }
            void *view = *(void **)((char *)data + 24);
            metal_view = view ? macdrv->view_create_metal_view(view, (__bridge void *)device) : NULL;
            layer = metal_view ? (__bridge CAMetalLayer *)macdrv->view_get_metal_layer(metal_view) : nil;
            macdrv->release_win_data(data);
            if (!layer) {
                SAY(a->err, view ? "no Metal layer on the window's view" : "the window has no view yet");
                return 0;
            }
            hdr_layer = a->hdr != 0;
            macdrv->on_main_thread(^{
                layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
                if (hdr_layer) hdr_tag_layer(layer, (float)a->hdr);
                // VICTORY_LAYER_SRGB=1 (off by default; from Florida Driving Sim ab50149, scripts/build/metal-bridge.sh,
                // GPL-3.0-or-later): the SDR layer is said to be sRGB, which the title's picture is, so that a P3 screen
                // does not stretch its colours. The line says what the layer had: a layer newly made has sRGB by the
                // system already (macOS 27.3), Wine's was not looked at.
                const char *srgb = getenv("VICTORY_LAYER_SRGB");
                if (!hdr_layer && srgb && !strcmp(srgb, "1")) {
                    CFStringRef had = layer.colorspace ? CGColorSpaceCopyName(layer.colorspace) : NULL;
                    fprintf(stderr, "victory_metal: VICTORY_LAYER_SRGB=1: the layer is said to be sRGB (it had: %s)\n",
                            had ? ((__bridge NSString *)had).UTF8String : layer.colorspace ? "a colour space without a name" : "none");
                    if (had) CFRelease(had);
                    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
                    layer.colorspace = space;
                    if (space) CGColorSpaceRelease(space);
                }
                // VICTORY_METAL_SHOT reads the drawable back.
                if (getenv("VICTORY_METAL_SHOT")) layer.framebufferOnly = NO;
                // `VICTORY_METAL_DISPLAY_SYNC=0` presents without waiting for the display's refresh,
                // lifting the cap at the display rate (tearing possible). Default: on, as before.
                const char *ds = getenv("VICTORY_METAL_DISPLAY_SYNC");
                if (ds && strcmp(ds, "0") == 0) layer.displaySyncEnabled = NO;
            });
        }
        CGSize size = fit_layer();
        a->width = size.width;
        a->height = size.height;
        a->ok = 1;
    }
    return 0;
}

// The present pass: a full-screen triangle that samples the plane at the
// nearest texel centre for each drawable pixel (composite.rs's rule), plus
// an optional live FPS HUD pill (disable with VICTORY_METAL_FPS_OVERLAY=0).
static id<MTLRenderPipelineState> present_pipeline, overlay_pipeline, fps_hud_pipeline, blend_pipeline;
// VICTORY_METAL_PRESENT_ONE_PASS=1: the picture with the overlay in one pass (one), that for a drawable of the
// picture's size (one_exact), and the picture alone for such a drawable (sharp_exact). nil without the switch, and
// with VICTORY_METAL_PRESENT_SHARP=0, whose picture is read already.
static id<MTLRenderPipelineState> one_pipeline, one_exact_pipeline, sharp_exact_pipeline;
static int present_one_pass(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_PRESENT_ONE_PASS");
        on = v && strcmp(v, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_PRESENT_ONE_PASS=1: the picture and the overlay over it are drawn in one pass, "
                        "and a drawable of the picture's size reads its texels (with VICTORY_METAL_PRESENT_SHARP on)\n");
    }
    return on;
}
// The pipeline that shows `shown` on `target`, with the overlay in the same pass (*with_overlay 1) when there is one
// and the switch is on; `plain` (the usual one) otherwise.
struct present_four { id<MTLRenderPipelineState> plain, one, one_exact, sharp_exact; };
static id<MTLRenderPipelineState> present_pick_of(const struct present_four *of, id<MTLTexture> shown, id<MTLTexture> target, int overlay, int *with_overlay)
{
    *with_overlay = 0;
    if (!of->one || !shown) return of->plain;
    const int exact = shown.width == target.width && shown.height == target.height;
    if (overlay) { *with_overlay = 1; return exact ? of->one_exact : of->one; }
    return exact ? of->sharp_exact : of->plain;
}
static id<MTLRenderPipelineState> present_pick(id<MTLRenderPipelineState> plain, id<MTLTexture> shown, id<MTLTexture> target, int overlay, int *with_overlay)
{
    const struct present_four of = { plain, one_pipeline, one_exact_pipeline, sharp_exact_pipeline };
    return present_pick_of(&of, shown, target, overlay, with_overlay);
}
// VICTORY_PRESENT_FIT=1 (off by default): the picture keeps its shape in a window of another one (full screen on a
// 16:10 panel), in the middle, with black bars beside it. After WinMac 6d9fb03 (sces5504) and 4f233e2 (Farhan Akhtar),
// GPL-3.0; there picture_viewport and set_picture_viewport. Without the switch, and where there is nothing to fill,
// the passes are as before: no viewport is set, nothing is cleared, and a window of the picture's size reads its texels.
// picture fit: begin
struct picture_fit { int bars; double x, y, w, h; };
// A picture of `pw` x `ph` in a window of `tw` x `th`, in whole pixels. `slack`: as many pixels left over in all, or
// fewer, are no bars (a window fitted to the picture is cut to whole points): the picture fills the window.
static struct picture_fit picture_fit(unsigned long tw, unsigned long th, unsigned long pw, unsigned long ph, double slack)
{
    const struct picture_fit whole = { 0, 0.0, 0.0, (double)tw, (double)th };
    if (!tw || !th || !pw || !ph) return whole;
    const double scale = fmin((double)tw / (double)pw, (double)th / (double)ph);
    const double w = fmin(fmax(1.0, floor((double)pw * scale + 0.5)), (double)tw), h = fmin(fmax(1.0, floor((double)ph * scale + 0.5)), (double)th);
    if ((double)tw - w <= slack && (double)th - h <= slack) return whole;
    return (struct picture_fit){ 1, floor(((double)tw - w) / 2.0), floor(((double)th - h) / 2.0), w, h };
}
// picture fit: end
static int present_fit_test; // (a test's: as with the switch)
static int present_fit_on(void)
{
    static int on = -1; // (the title's thread and the frame generator's ask: both find the same)
    if (on < 0) {
        const char *v = getenv("VICTORY_PRESENT_FIT");
        const int is = v && strcmp(v, "1") == 0;
        if (is) fprintf(stderr, "victory_metal: VICTORY_PRESENT_FIT=1: the picture keeps its shape in the window, with black bars beside it\n");
        on = is;
    }
    return on || present_fit_test;
}
// Where `picture` goes on `target`. (Four pixels are no bars: a window cut to whole points is up to a point too low, 1.8
// points of its width, and a point is two pixels on a Retina layer.)
static struct picture_fit present_fit(id<MTLTexture> target, id<MTLTexture> picture)
{
    if (!picture || !present_fit_on()) return (struct picture_fit){ 0, 0.0, 0.0, (double)target.width, (double)target.height };
    const struct picture_fit f = picture_fit(target.width, target.height, picture.width, picture.height, 4.0);
    static _Atomic u64 said; // (said again when the window or the picture has another size)
    const u64 now = (u64)target.width << 48 ^ (u64)target.height << 32 ^ (u64)picture.width << 16 ^ (u64)picture.height;
    if (atomic_exchange(&said, now) != now)
        fprintf(stderr, "victory_metal: VICTORY_PRESENT_FIT: a picture of %lux%lu in a window of %lux%lu pixels: %s, %.0fx%.0f at %.0f,%.0f\n",
                (unsigned long)picture.width, (unsigned long)picture.height, (unsigned long)target.width, (unsigned long)target.height,
                f.bars ? "black bars" : "no bars", f.w, f.h, f.x, f.y);
    return f;
}
// The pass of a window with bars clears it: 0 is black on a PQ layer too.
static void fit_pass(MTLRenderPassDescriptor *pass, const struct picture_fit *f)
{
    if (!f->bars) return;
    pass.colorAttachments[0].loadAction = MTLLoadActionClear;
    pass.colorAttachments[0].clearColor = MTLClearColorMake(0, 0, 0, 1);
}
// Everything drawn after it, the interface and the counter too, goes to the picture's place.
static void fit_draws(id<MTLRenderCommandEncoder> e, const struct picture_fit *f)
{
    if (!f->bars) return;
    [e setViewport:(MTLViewport){ f->x, f->y, f->w, f->h, 0, 1 }];
    [e setScissorRect:(MTLScissorRect){ (NSUInteger)f->x, (NSUInteger)f->y, (NSUInteger)f->w, (NSUInteger)f->h }];
}
struct fps_hud_uniform {
    float rect[4];
    float inv_target[4];
    float color[4];
    uint32_t count, fps_chars, pad0, pad1;
    uint8_t chars[32];
};
static NSString *const PRESENT_SOURCE = @
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    // (What a colour is on the layer: itself, unless HDR_SOURCE comes first.)
    "#ifndef HDR_OUT\n"
    "#define out_plane(c) (c)\n"
    "#define out_ui(c) (c)\n"
    "#define over_plane(below, o) mix(below, out_ui(o.rgb), o.a)\n"
    "#endif\n"
    "struct V { float4 position [[position]]; float2 uv; };\n"
    "vertex V present_vertex(uint id [[vertex_id]]) {\n"
    "    float2 uv = float2((id << 1) & 2, id & 2);\n"
    "    V v; v.position = float4(uv * float2(2, -2) + float2(-1, 1), 0, 1); v.uv = uv; return v;\n"
    "}\n"
    "fragment float4 present_fragment(V v [[stage_in]], texture2d<float> plane [[texture(0)]]) {\n"
    "    uint2 size = uint2(plane.get_width(), plane.get_height());\n"
    "    uint2 at = min(uint2(v.uv * float2(size)), size - 1);\n"
    "    return float4(out_plane(plane.read(at).rgb), 1);\n"
    "}\n"
    // The picture scaled to the drawable with a filter (VICTORY_METAL_PRESENT_SHARP, on unless 0): bilinear,
    // then sharpened against its four neighbours and held within their range so edges do not ring.
    "fragment float4 present_sharp_fragment(V v [[stage_in]], texture2d<float> plane [[texture(0)]]) {\n"
    "    constexpr sampler lin(filter::linear, address::clamp_to_edge);\n"
    "    float2 t = 1.0 / float2(plane.get_width(), plane.get_height());\n"
    "    float3 c = plane.sample(lin, v.uv).rgb;\n"
    "    float3 n = plane.sample(lin, v.uv + float2(0, -t.y)).rgb, s = plane.sample(lin, v.uv + float2(0, t.y)).rgb;\n"
    "    float3 w = plane.sample(lin, v.uv + float2(-t.x, 0)).rgb, e = plane.sample(lin, v.uv + float2(t.x, 0)).rgb;\n"
    "    float3 lo = min(c, min(min(n, s), min(w, e))), hi = max(c, max(max(n, s), max(w, e)));\n"
    "    float3 r = clamp(c + 0.4 * (4.0 * c - n - s - w - e) * 0.25, lo, hi);\n"
    "    return float4(out_plane(r), 1);\n"
    "}\n"
    "fragment float4 overlay_linear_fragment(V v [[stage_in]], texture2d<float> plane [[texture(0)]]) {\n"
    "    constexpr sampler lin(filter::linear, address::clamp_to_edge);\n"
    "    float4 o = plane.sample(lin, v.uv);\n"
    "    return float4(out_ui(o.rgb), o.a);\n"
    "}\n"
    // VICTORY_METAL_PRESENT_ONE_PASS=1 (off by default; a review's finding): present_sharp_fragment's picture and
    // the overlay over it in one pass, lerped by the overlay's alpha as the overlay's blending does (`one`); and
    // for a drawable of the picture's own size the five taps as reads of the texels the samples land on (`exact`:
    // the same values, a sample at a texel's centre being that texel).
    "static inline float3 sharp5(float3 c, float3 n, float3 s, float3 w, float3 e) {\n"
    "    float3 lo = min(c, min(min(n, s), min(w, e))), hi = max(c, max(max(n, s), max(w, e)));\n"
    "    return clamp(c + 0.4 * (4.0 * c - n - s - w - e) * 0.25, lo, hi);\n"
    "}\n"
    "static inline float3 sharp_sampled(texture2d<float> plane, float2 uv) {\n"
    "    constexpr sampler lin(filter::linear, address::clamp_to_edge);\n"
    "    float2 t = 1.0 / float2(plane.get_width(), plane.get_height());\n"
    "    float3 c = plane.sample(lin, uv).rgb;\n"
    "    float3 n = plane.sample(lin, uv + float2(0, -t.y)).rgb, s = plane.sample(lin, uv + float2(0, t.y)).rgb;\n"
    "    float3 w = plane.sample(lin, uv + float2(-t.x, 0)).rgb, e = plane.sample(lin, uv + float2(t.x, 0)).rgb;\n"
    "    return sharp5(c, n, s, w, e);\n"
    "}\n"
    "static inline float3 sharp_read(texture2d<float> plane, float4 position) {\n"
    "    int2 hi = int2(plane.get_width(), plane.get_height()) - 1, p = min(int2(position.xy), hi);\n"
    "    float3 c = plane.read(uint2(p)).rgb;\n"
    "    float3 n = plane.read(uint2(max(p + int2(0, -1), int2(0)))).rgb, s = plane.read(uint2(min(p + int2(0, 1), hi))).rgb;\n"
    "    float3 w = plane.read(uint2(max(p + int2(-1, 0), int2(0)))).rgb, e = plane.read(uint2(min(p + int2(1, 0), hi))).rgb;\n"
    "    return sharp5(c, n, s, w, e);\n"
    "}\n"
    "fragment float4 present_sharp_exact_fragment(V v [[stage_in]], texture2d<float> plane [[texture(0)]]) {\n"
    "    return float4(out_plane(sharp_read(plane, v.position)), 1);\n"
    "}\n"
    "fragment float4 present_one_fragment(V v [[stage_in]], texture2d<float> plane [[texture(0)]], texture2d<float> over [[texture(1)]]) {\n"
    "    constexpr sampler lin(filter::linear, address::clamp_to_edge);\n"
    "    float4 o = over.sample(lin, v.uv);\n"
    "    return float4(over_plane(out_plane(sharp_sampled(plane, v.uv)), o), 1);\n"
    "}\n"
    "fragment float4 present_one_exact_fragment(V v [[stage_in]], texture2d<float> plane [[texture(0)]], texture2d<float> over [[texture(1)]]) {\n"
    "    constexpr sampler lin(filter::linear, address::clamp_to_edge);\n"
    "    float4 o = over.sample(lin, v.uv);\n"
    "    return float4(over_plane(out_plane(sharp_read(plane, v.position)), o), 1);\n"
    "}\n"
    "fragment float4 blend_fragment(V v [[stage_in]], texture2d<float> a [[texture(0)]], texture2d<float> b [[texture(1)]]) {\n"
    "    uint2 size = uint2(a.get_width(), a.get_height());\n"
    "    uint2 at = min(uint2(v.uv * float2(size)), size - 1);\n"
    "    return float4(mix(a.read(at).rgb, b.read(at).rgb, 0.5), 1);\n"
    "}\n"
    "fragment float4 overlay_fragment(V v [[stage_in]], texture2d<float> plane [[texture(0)]]) {\n"
    "    uint2 size = uint2(plane.get_width(), plane.get_height());\n"
    "    uint2 at = min(uint2(v.uv * float2(size)), size - 1);\n"
    "    float4 o = plane.read(at);\n"
    "    return float4(out_ui(o.rgb), o.a);\n"
    "}\n"
    // The same two on a PQ layer: they read what is below from the target (`color(0)`), as fixed blending cannot mix light.
    "#ifdef HDR_OUT\n"
    "fragment float4 overlay_linear_fragment_hdr(V v [[stage_in]], texture2d<float> plane [[texture(0)]], float4 below [[color(0)]]) {\n"
    "    constexpr sampler lin(filter::linear, address::clamp_to_edge);\n"
    "    return float4(over_plane(below.rgb, plane.sample(lin, v.uv)), 1);\n"
    "}\n"
    "fragment float4 overlay_fragment_hdr(V v [[stage_in]], texture2d<float> plane [[texture(0)]], float4 below [[color(0)]]) {\n"
    "    uint2 size = uint2(plane.get_width(), plane.get_height());\n"
    "    return float4(over_plane(below.rgb, plane.read(min(uint2(v.uv * float2(size)), size - 1))), 1);\n"
    "}\n"
    "#endif\n"
    "struct FpsHud {\n"
    "    float4 rect;\n"
    "    float4 inv_target;\n"
    "    float4 color;\n"
    "    uint count, fps_chars, pad0, pad1;\n"
    "    uchar chars[32];\n"
    "};\n"
    "constant uchar kHudGlyphs[20][7] = {\n"
    "    {0x0E,0x11,0x13,0x15,0x19,0x11,0x0E},\n" // 0
    "    {0x04,0x0C,0x04,0x04,0x04,0x04,0x0E},\n" // 1
    "    {0x0E,0x11,0x01,0x06,0x08,0x10,0x1F},\n" // 2
    "    {0x0E,0x11,0x01,0x06,0x01,0x11,0x0E},\n" // 3
    "    {0x02,0x06,0x0A,0x12,0x1F,0x02,0x02},\n" // 4
    "    {0x1F,0x10,0x1E,0x01,0x01,0x11,0x0E},\n" // 5
    "    {0x0E,0x10,0x1E,0x11,0x11,0x11,0x0E},\n" // 6
    "    {0x1F,0x01,0x02,0x04,0x08,0x08,0x08},\n" // 7
    "    {0x0E,0x11,0x11,0x0E,0x11,0x11,0x0E},\n" // 8
    "    {0x0E,0x11,0x11,0x0F,0x01,0x01,0x0E},\n" // 9
    "    {0x00,0x00,0x00,0x00,0x00,0x0C,0x0C},\n" // 10: .
    "    {0x00,0x00,0x00,0x00,0x00,0x00,0x00},\n" // 11: space
    "    {0x1F,0x10,0x10,0x1E,0x10,0x10,0x10},\n" // 12: F
    "    {0x1E,0x11,0x11,0x1E,0x10,0x10,0x10},\n" // 13: P
    "    {0x0F,0x10,0x10,0x0E,0x01,0x01,0x1E},\n" // 14: S
    "    {0x00,0x00,0x1A,0x15,0x15,0x11,0x11},\n" // 15: m
    "    {0x00,0x00,0x0F,0x10,0x0E,0x01,0x1E},\n" // 16: s
    "    {0x00,0x00,0x00,0x1F,0x00,0x00,0x00},\n" // 17: -
    "    {0x00,0x00,0x00,0x04,0x00,0x00,0x00},\n" // 18: dot sep
    "    {0x0E,0x11,0x10,0x17,0x11,0x11,0x0F},\n" // 19: G
    "};\n"
    "static inline bool hud_hit(int2 gp, constant FpsHud &h, thread uint &ci_out) {\n"
    "    if (gp.x < 0 || gp.y < 0 || gp.y >= 7) return false;\n"
    "    uint ci = uint(gp.x) / 6u;\n"
    "    uint gx = uint(gp.x) % 6u;\n"
    "    if (ci >= h.count || gx >= 5u) return false;\n"
    "    uchar g = h.chars[ci];\n"
    "    if (g >= 20u) return false;\n"
    "    ci_out = ci;\n"
    "    return ((kHudGlyphs[g][gp.y] >> (4u - gx)) & 1u) != 0u;\n"
    "}\n"
    "vertex V fps_hud_vertex(uint id [[vertex_id]], constant FpsHud &h [[buffer(0)]]) {\n"
    "    const float2 c[6] = { float2(0,0), float2(1,0), float2(0,1), float2(1,0), float2(1,1), float2(0,1) };\n"
    "    float2 k = c[id];\n"
    "    float2 px = h.rect.xy + k * h.rect.zw;\n"
    "    float2 ndc = float2(px.x * h.inv_target.x * 2.0 - 1.0, 1.0 - px.y * h.inv_target.y * 2.0);\n"
    "    V o; o.position = float4(ndc, 0.0, 1.0); o.uv = k * h.rect.zw; return o;\n"
    "}\n"
    "fragment float4 fps_hud_fragment(V v [[stage_in]], constant FpsHud &h [[buffer(0)]]) {\n"
    "    float sc = h.inv_target.z;\n"
    "    float radius = 3.5 * sc;\n"
    "    float2 half_sz = h.rect.zw * 0.5;\n"
    "    float2 q = abs(v.uv - half_sz) - (half_sz - radius);\n"
    "    float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;\n"
    "    if (d > 0.5) discard_fragment();\n"
    "    float edge_a = clamp(0.5 - d, 0.0, 1.0);\n"
    "    float border = smoothstep(-1.5, -0.5, d);\n"
    "    float4 bg = mix(float4(0.05, 0.07, 0.10, 0.76), float4(1.0, 1.0, 1.0, 0.24), border);\n"
    "    bg.a *= edge_a;\n"
    "    int2 gp = int2(floor((v.uv - float2(5.0 * sc, 3.0 * sc)) / sc));\n"
    "    uint ci = 0;\n"
    "    if (hud_hit(gp, h, ci)) {\n"
    "        float3 fg = (ci < h.fps_chars) ? h.color.rgb : float3(0.86, 0.90, 0.94);\n"
    "        return float4(out_ui(fg), 0.98 * edge_a);\n"
    "    }\n"
    "    uint sci = 0;\n"
    "    if (hud_hit(gp - int2(1, 1), h, sci)) {\n"
    "        return float4(out_ui(float3(0.0)), 0.85 * edge_a);\n"
    "    }\n"
    "    return float4(out_ui(bg.rgb), bg.a);\n"
    "}\n";

static int fps_overlay_enabled(void)
{
    static int on = -1;
    if (on < 0) {
        const char *e = getenv("VICTORY_METAL_FPS_OVERLAY");
        on = (!e || strcmp(e, "0") != 0) ? 1 : 0;
    }
    return on;
}

static uint8_t hud_char_code(char ch)
{
    if (ch >= '0' && ch <= '9') return (uint8_t)(ch - '0');
    switch (ch) {
    case '.': return 10;
    case ' ': return 11;
    case 'F': return 12;
    case 'P': return 13;
    case 'S': return 14;
    case 'm': return 15;
    case 's': return 16;
    case '-': return 17;
    case '|': return 18;
    case 'G': return 19;
    default:  return 11;
    }
}

static int fg_on(void);
static double fg_real_fps(void);
static void fill_fps_hud(struct fps_hud_uniform *hud, float target_w, float target_h)
{
    static u64 ts[64];
    static int head = 0, count = 0;
    static double disp_fps = -1.0, disp_ms = -1.0;
    static u64 last_update = 0;

    u64 now = now_ns();
    ts[head] = now;
    head = (head + 1) & 63;
    if (count < 64) count++;

    if (count >= 2 && (last_update == 0 || now - last_update >= 200000000ull)) {
        // Walk back up to ~500 ms (at least 2 samples) for a smooth live reading.
        int n = 1;
        u64 oldest = now;
        for (int i = 1; i < count; i++) {
            u64 t = ts[(head - 1 - i) & 63];
            if (now - t > 500000000ull && n >= 2) break;
            oldest = t;
            n++;
        }
        if (n >= 2 && now > oldest) {
            double dt = (double)(now - oldest) * 1e-9;
            disp_fps = (double)(n - 1) / dt;
            disp_ms = (disp_fps > 0.01) ? (1000.0 / disp_fps) : 999.9;
            last_update = now;
        }
    }

    char buf[32];
    int fps_len = 8;
    if (disp_fps >= 0.0) {
        double f = disp_fps > 999.9 ? 999.9 : disp_fps;
        double m = disp_ms > 999.9 ? 999.9 : disp_ms;
        if (fg_on()) { snprintf(buf, sizeof(buf), "%4.1f FPS | FG %4.1f FPS", fg_real_fps() > 999.9 ? 999.9 : fg_real_fps(), f); }
        else snprintf(buf, sizeof(buf), "%4.1f FPS | %4.1f ms", f, m);
    } else {
        snprintf(buf, sizeof(buf), "--.- FPS | --.- ms");
    }

    memset(hud, 0, sizeof(*hud));
    uint32_t len = (uint32_t)strlen(buf);
    if (len > 32) len = 32;
    for (uint32_t i = 0; i < len; i++) hud->chars[i] = hud_char_code(buf[i]);
    hud->count = len;
    hud->fps_chars = (uint32_t)fps_len;

    float sc = (target_h >= 1200.0f) ? 4.0f : ((target_h >= 800.0f) ? 3.0f : 2.0f);
    float box_w = ((float)(len * 6u - 1u) + 10.0f) * sc;
    float box_h = (7.0f + 6.0f) * sc;
    float margin = 6.0f * sc;
    hud->rect[0] = margin;
    hud->rect[1] = margin;
    hud->rect[2] = box_w;
    hud->rect[3] = box_h;
    hud->inv_target[0] = target_w > 0.0f ? (1.0f / target_w) : 0.0f;
    hud->inv_target[1] = target_h > 0.0f ? (1.0f / target_h) : 0.0f;
    hud->inv_target[2] = sc;
    hud->inv_target[3] = 0.0f;

    // With FG the colour follows the game's own rate, not the shown one.
    double col = fg_on() && disp_fps >= 0.0 ? fg_real_fps() : disp_fps;
    if (col < 0.0 || col >= 28.0) {
        hud->color[0] = 0.35f; hud->color[1] = 0.96f; hud->color[2] = 0.55f; hud->color[3] = 1.0f;
    } else if (col >= 20.0) {
        hud->color[0] = 1.00f; hud->color[1] = 0.82f; hud->color[2] = 0.25f; hud->color[3] = 1.0f;
    } else {
        hud->color[0] = 1.00f; hud->color[1] = 0.38f; hud->color[2] = 0.35f; hud->color[3] = 1.0f;
    }
}

// Tests (`present_test`): the one-pass pipelines are made whatever the switch says, and kept here.
static int present_test_pipes;
static id<MTLRenderPipelineState> test_one_pipeline, test_one_exact_pipeline, test_sharp_exact_pipeline;
// The library of the present's passes for the layer there is: SDR, or PQ with the picture an SDR one (scene_pq 0) or
// the title's HDR10 one (1).
static id<MTLLibrary> present_library(int scene_pq, NSError **e)
{
    if (!hdr_layer) return [device newLibraryWithSource:PRESENT_SOURCE options:nil error:e];
    MTLCompileOptions *o = [MTLCompileOptions new];
    o.preprocessorMacros = @{ @"SCENE_PQ" : @(scene_pq), @"PAPER_WHITE" : [NSString stringWithFormat:@"%.1ff", hdr_paper_white()] };
    return [device newLibraryWithSource:[HDR_SOURCE stringByAppendingString:PRESENT_SOURCE] options:o error:e];
}
// On a PQ layer the passes that draw the picture are there twice, for an SDR one [0] and for the title's HDR10 one [1]:
// the picture alone, and the three of VICTORY_METAL_PRESENT_ONE_PASS. `present_for` puts the four for this present's
// picture where the present looks for them (presents run one at a time). The overlay's and the counter's are the same.
// Where the pass for the HDR10 one did not build (said once, by `make_present_pipeline`), the SDR one's are taken: its
// colours are wrong then, but there is a picture, and the shaders are not built anew at every present.
static id<MTLRenderPipelineState> hdr_passes[2][4];
static id<MTLRenderPipelineState> present_for(int pq)
{
    if (hdr_layer) {
        id<MTLRenderPipelineState> __strong *of = hdr_passes[pq && hdr_passes[1][0]];
        present_pipeline = of[0]; one_pipeline = of[1]; one_exact_pipeline = of[2]; sharp_exact_pipeline = of[3];
    }
    return present_pipeline;
}
// The four for a picture of the frame generator's: on a PQ layer never those `present_for` puts, which the title's
// thread changes with its own picture while the generator's shows another.
static struct present_four present_four_for(int pq)
{
    if (hdr_layer) {
        id<MTLRenderPipelineState> __strong *of = hdr_passes[pq && hdr_passes[1][0]];
        return (struct present_four){ of[0], of[1], of[2], of[3] };
    }
    return (struct present_four){ present_pipeline, one_pipeline, one_exact_pipeline, sharp_exact_pipeline };
}
// `pq`: the picture is the title's HDR10 plane.
static id<MTLRenderPipelineState> make_present_pipeline(int pq)
{
    if (present_pipeline) return present_for(pq);
    NSError *e = nil;
    id<MTLLibrary> library = present_library(0, &e);
    if (!library) {
        fprintf(stderr, "victory_metal: present shader failed: %s\n", e.localizedDescription.UTF8String ?: "?");
        return nil;
    }
    MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
    d.vertexFunction = [library newFunctionWithName:@"present_vertex"];
    const char *sharp_env = getenv("VICTORY_METAL_PRESENT_SHARP");
    int sharp = !(sharp_env && strcmp(sharp_env, "0") == 0);
    d.fragmentFunction = [library newFunctionWithName:sharp ? @"present_sharp_fragment" : @"present_fragment"];
    d.colorAttachments[0].pixelFormat = hdr_layer ? MTLPixelFormatBGR10A2Unorm : MTLPixelFormatBGRA8Unorm;
    present_pipeline = [device newRenderPipelineStateWithDescriptor:d error:&e];
    // The overlay plane over it: lerp by the overlay's alpha (composite.rs).
    NSString *const over = sharp ? @"overlay_linear_fragment" : @"overlay_fragment";
    d.fragmentFunction = [library newFunctionWithName:hdr_layer ? [over stringByAppendingString:@"_hdr"] : over];
    d.colorAttachments[0].blendingEnabled = hdr_layer ? NO : YES; // (on a PQ layer the pass mixes by itself)
    d.colorAttachments[0].sourceRGBBlendFactor = MTLBlendFactorSourceAlpha;
    d.colorAttachments[0].destinationRGBBlendFactor = MTLBlendFactorOneMinusSourceAlpha;
    d.colorAttachments[0].sourceAlphaBlendFactor = MTLBlendFactorZero;
    d.colorAttachments[0].destinationAlphaBlendFactor = MTLBlendFactorOne;
    overlay_pipeline = [device newRenderPipelineStateWithDescriptor:d error:&e];
    d.fragmentFunction = [library newFunctionWithName:@"blend_fragment"];
    d.colorAttachments[0].blendingEnabled = NO;
    blend_pipeline = [device newRenderPipelineStateWithDescriptor:d error:&e];
    if (sharp && (present_one_pass() || present_test_pipes)) {
        d.fragmentFunction = [library newFunctionWithName:@"present_one_fragment"];
        id<MTLRenderPipelineState> one = [device newRenderPipelineStateWithDescriptor:d error:&e];
        d.fragmentFunction = [library newFunctionWithName:@"present_one_exact_fragment"];
        id<MTLRenderPipelineState> one_exact = [device newRenderPipelineStateWithDescriptor:d error:&e];
        d.fragmentFunction = [library newFunctionWithName:@"present_sharp_exact_fragment"];
        id<MTLRenderPipelineState> sharp_exact = [device newRenderPipelineStateWithDescriptor:d error:&e];
        if (one && one_exact && sharp_exact) {
            test_one_pipeline = one; test_one_exact_pipeline = one_exact; test_sharp_exact_pipeline = sharp_exact;
            if (present_one_pass()) { one_pipeline = one; one_exact_pipeline = one_exact; sharp_exact_pipeline = sharp_exact; }
        } else {
            fprintf(stderr, "victory_metal: VICTORY_METAL_PRESENT_ONE_PASS: its passes did not build (%s); the picture is shown as without it\n", e.localizedDescription.UTF8String ?: "?");
        }
    }
    d.colorAttachments[0].blendingEnabled = YES;
    // Live FPS HUD overlay (drawn on top of game & UI overlay).
    d.vertexFunction = [library newFunctionWithName:@"fps_hud_vertex"];
    d.fragmentFunction = [library newFunctionWithName:@"fps_hud_fragment"];
    fps_hud_pipeline = [device newRenderPipelineStateWithDescriptor:d error:&e];
    if (hdr_layer) {
        hdr_passes[0][0] = present_pipeline; hdr_passes[0][1] = one_pipeline; hdr_passes[0][2] = one_exact_pipeline; hdr_passes[0][3] = sharp_exact_pipeline;
        id<MTLLibrary> scene = present_library(1, &e);
        d.vertexFunction = [library newFunctionWithName:@"present_vertex"];
        d.colorAttachments[0].blendingEnabled = NO;
        NSString *names[4] = { sharp ? @"present_sharp_fragment" : @"present_fragment", @"present_one_fragment", @"present_one_exact_fragment", @"present_sharp_exact_fragment" };
        for (int i = 0; i < 4; i++) {
            hdr_passes[1][i] = nil;
            if (i && !test_one_pipeline) continue; // (the switch is off, or the SDR ones did not build)
            d.fragmentFunction = [scene newFunctionWithName:names[i]];
            hdr_passes[1][i] = d.fragmentFunction ? [device newRenderPipelineStateWithDescriptor:d error:&e] : nil;
            if (!hdr_passes[1][i]) fprintf(stderr, "victory_metal: HDR: the pass %s did not build: %s\n", names[i].UTF8String, e.localizedDescription.UTF8String ?: "?");
        }
        // (Any of the three missing: the overlay goes in its own pass, as without the switch.)
        if (!hdr_passes[1][1] || !hdr_passes[1][2] || !hdr_passes[1][3]) hdr_passes[1][1] = hdr_passes[1][2] = hdr_passes[1][3] = nil;
    }
    return present_for(pq);
}

// 3: presents frame `frame`: texture `texture` scaled to the drawable, or a
// clear to a colour that moves with the frame number when it is 0. The
// present is committed behind everything submitted before it. `cpu_ns` is
// the time in this call, `waited_ns` the part of it spent waiting for a
// drawable. Every `refit` frames the drawable size follows the window.
// `pq`: the texture is the title's HDR10 plane (BT.2020 PQ), on a layer in PQ.
struct present_args { u64 frame, refit, texture, overlay, ok, width, height, cpu_ns, waited_ns, pq; };

// Diagnostics, off unless VICTORY_METAL_SHOT=<macOS folder> is set: when the
// file <folder>/go exists, the next frame's large render targets (in pass
// order), the presented plane, the overlay plane and the window's picture
// are written as PNGs into the folder, each with a log line (size, format,
// RGB min/max/mean, and whether the plane was a render target that frame).
// A `go` that is not empty asks for two frames in a row: the first one's are
// kept and written after the second's, so that nothing comes between them.
static const char *shot_dir(void) { static const char *d; static int once; if (!once) { d = getenv("VICTORY_METAL_SHOT"); once = 1; } return d; }
static _Atomic int shot_state; // 0 idle, 1 recording passes, 2 dump at this present
static NSMutableArray<id<MTLTexture>> *shot_rts;
static os_unfair_lock shot_lock = OS_UNFAIR_LOCK_INIT;
static u64 shot_frame;
static int shot_pair; // one more frame after this one (presents run one at a time)

static void shot_note_pass(MTLRenderPassDescriptor *pass)
{
    if (atomic_load(&shot_state) != 1) return;
    os_unfair_lock_lock(&shot_lock);
    for (int i = 0; i < 8; i++) {
        id<MTLTexture> t = pass.colorAttachments[i].texture;
        if (t && t.width >= 640 && shot_rts.count < 32 && ![shot_rts containsObject:t]) [shot_rts addObject:t];
    }
    os_unfair_lock_unlock(&shot_lock);
}

static float shot_half(uint16_t h)
{
    uint32_t e = h >> 10 & 31, m = h & 1023; float v;
    if (e == 0) v = ldexpf((float)m, -24); else if (e == 31) v = m ? NAN : INFINITY; else v = ldexpf((float)(m | 1024), (int)e - 25);
    return h & 0x8000 ? -v : v;
}
static float shot_f11(uint32_t x, int mb) { uint32_t e = x >> mb & 31, m = x & ((1u << mb) - 1); return e == 0 ? ldexpf((float)m, -14 - mb) : ldexpf((float)(m | (1u << mb)), (int)e - 15 - mb); }

// Bytes per texel of the formats it can write; 0 for the rest.
static int shot_bpp(MTLPixelFormat f)
{
    switch (f) {
    case MTLPixelFormatR8Unorm: return 1;
    case MTLPixelFormatR16Float: return 2;
    case MTLPixelFormatRGBA8Unorm: case MTLPixelFormatRGBA8Unorm_sRGB: case MTLPixelFormatBGRA8Unorm: case MTLPixelFormatBGRA8Unorm_sRGB:
    case MTLPixelFormatRGB10A2Unorm: case MTLPixelFormatBGR10A2Unorm: case MTLPixelFormatRG11B10Float: case MTLPixelFormatR32Float: case MTLPixelFormatRG16Float: return 4;
    case MTLPixelFormatRGBA16Float: return 8;
    case MTLPixelFormatRGBA32Float: return 16;
    default: return 0;
    }
}

static void shot_texel(MTLPixelFormat f, const uint8_t *p, float c[4])
{
    uint32_t w = 0; if (shot_bpp(f) == 4) memcpy(&w, p, 4);
    const uint16_t *h = (const uint16_t *)p; const float *fl = (const float *)p;
    c[0] = c[1] = c[2] = 0; c[3] = 1;
    switch (f) {
    case MTLPixelFormatR8Unorm: c[0] = c[1] = c[2] = p[0] / 255.f; break;
    case MTLPixelFormatR16Float: c[0] = c[1] = c[2] = shot_half(h[0]); break;
    case MTLPixelFormatR32Float: c[0] = c[1] = c[2] = fl[0]; break;
    case MTLPixelFormatRG16Float: c[0] = shot_half(h[0]); c[1] = shot_half(h[1]); break;
    case MTLPixelFormatRGBA8Unorm: case MTLPixelFormatRGBA8Unorm_sRGB: for (int i = 0; i < 4; i++) c[i] = p[i] / 255.f; break;
    case MTLPixelFormatBGRA8Unorm: case MTLPixelFormatBGRA8Unorm_sRGB: c[0] = p[2] / 255.f; c[1] = p[1] / 255.f; c[2] = p[0] / 255.f; c[3] = p[3] / 255.f; break;
    case MTLPixelFormatRGB10A2Unorm: c[0] = (w & 1023) / 1023.f; c[1] = (w >> 10 & 1023) / 1023.f; c[2] = (w >> 20 & 1023) / 1023.f; c[3] = (w >> 30) / 3.f; break;
    case MTLPixelFormatBGR10A2Unorm: c[2] = (w & 1023) / 1023.f; c[1] = (w >> 10 & 1023) / 1023.f; c[0] = (w >> 20 & 1023) / 1023.f; c[3] = (w >> 30) / 3.f; break;
    case MTLPixelFormatRG11B10Float: c[0] = shot_f11(w & 2047, 6); c[1] = shot_f11(w >> 11 & 2047, 6); c[2] = shot_f11(w >> 22, 5); break;
    case MTLPixelFormatRGBA16Float: for (int i = 0; i < 4; i++) c[i] = shot_half(h[i]); break;
    case MTLPixelFormatRGBA32Float: for (int i = 0; i < 4; i++) c[i] = fl[i]; break;
    default: break;
    }
}

struct shot_item { char name[64]; id<MTLTexture> tex; id<MTLBuffer> buf; u64 row; };

// Encodes the copy of level 0, slice 0 of `t` into a shared buffer; NO if its format is not handled.
static BOOL shot_copy(id<MTLBlitCommandEncoder> blit, id<MTLTexture> t, struct shot_item *it)
{
    int bpp = shot_bpp(t.pixelFormat);
    if (!bpp || t.sampleCount > 1 || t.textureType == MTLTextureType3D) {
        fprintf(stderr, "victory_metal: shot %s: %lux%lu format %lu type %lu samples %lu not written\n", it->name,
                (unsigned long)t.width, (unsigned long)t.height, (unsigned long)t.pixelFormat, (unsigned long)t.textureType, (unsigned long)t.sampleCount);
        return NO;
    }
    it->row = (u64)t.width * bpp;
    it->buf = [device newBufferWithLength:it->row * t.height options:MTLResourceStorageModeShared];
    if (!it->buf) return NO;
    it->tex = t;
    [blit copyFromTexture:t sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(t.width, t.height, 1)
                 toBuffer:it->buf destinationOffset:0 destinationBytesPerRow:it->row destinationBytesPerImage:it->row * t.height];
    return YES;
}

static void shot_write(const struct shot_item *it, const char *note)
{
    id<MTLTexture> t = it->tex; size_t w = t.width, h = t.height; int bpp = shot_bpp(t.pixelFormat);
    uint8_t *rgba = malloc(w * h * 4); const uint8_t *src = it->buf.contents;
    float mn[3] = {INFINITY, INFINITY, INFINITY}, mx[3] = {-INFINITY, -INFINITY, -INFINITY}; double sum[3] = {0}, asum = 0;
    for (size_t y = 0; y < h; y++) for (size_t x = 0; x < w; x++) {
        float c[4]; shot_texel(t.pixelFormat, src + y * it->row + x * bpp, c);
        for (int k = 0; k < 3; k++) { if (c[k] < mn[k]) mn[k] = c[k]; if (c[k] > mx[k]) mx[k] = c[k]; sum[k] += c[k]; }
        asum += c[3];
        uint8_t *d = rgba + (y * w + x) * 4;
        for (int k = 0; k < 3; k++) { float v = c[k] != c[k] ? 0 : c[k] < 0 ? 0 : c[k] > 1 ? 1 : c[k]; d[k] = (uint8_t)(v * 255.f + .5f); }
        d[3] = 255; // alpha shown opaque; its mean is logged
    }
    double n = (double)(w * h);
    fprintf(stderr, "victory_metal: shot frame %llu %s: %zux%zu format %lu%s rgb min %.3g %.3g %.3g max %.3g %.3g %.3g mean %.3g %.3g %.3g alpha mean %.3g\n",
            shot_frame, it->name, w, h, (unsigned long)t.pixelFormat, note, mn[0], mn[1], mn[2], mx[0], mx[1], mx[2], sum[0] / n, sum[1] / n, sum[2] / n, asum / n);
    char path[1024]; snprintf(path, sizeof path, "%s/frame%llu-%s.png", shot_dir(), shot_frame, it->name);
    CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef ctx = CGBitmapContextCreate(rgba, w, h, 8, w * 4, cs, kCGImageAlphaNoneSkipLast | kCGBitmapByteOrder32Big);
    CGImageRef img = ctx ? CGBitmapContextCreateImage(ctx) : NULL;
    CFURLRef url = CFURLCreateFromFileSystemRepresentation(NULL, (const UInt8 *)path, (CFIndex)strlen(path), false);
    CGImageDestinationRef dst = url && img ? CGImageDestinationCreateWithURL(url, CFSTR("public.png"), 1, NULL) : NULL;
    if (dst) { CGImageDestinationAddImage(dst, img, NULL); if (!CGImageDestinationFinalize(dst)) fprintf(stderr, "victory_metal: shot: %s not written\n", path); CFRelease(dst); }
    else fprintf(stderr, "victory_metal: shot: cannot write %s\n", path);
    if (url) CFRelease(url); if (img) CGImageRelease(img); if (ctx) CGContextRelease(ctx); CGColorSpaceRelease(cs); free(rgba);
}

// VICTORY_FRAMEGEN=1: a simple frame generator. Between two frames of the title's it
// shows one more, the half-way mix of both, then the newer frame half a frame later.
// Moving things ghost; it adds about half a frame of latency.
// VICTORY_FRAMEGEN=mvfg: the frame shown between is made from the title's motion vectors and depth instead
// (fg_generate below); it needs VICTORY_METAL_UPSCALER=metalfx, whose upscaling command brings both.
// VICTORY_FRAMEGEN=metalfx: the same, the frame made by MetalFX's frame interpolator (fg_interpolate; macOS 26).
static int fg_mode(void) { static int m = -1; if (m < 0) { const char *v = getenv("VICTORY_FRAMEGEN"); m = !v ? 0 : strcmp(v, "1") == 0 ? 1 : strcmp(v, "mvfg") == 0 ? 2 : strcmp(v, "metalfx") == 0 ? 3 : 0; } return m; }
static int fg_on(void) { return fg_mode() != 0; }
static int fg_mvfg(void) { return fg_mode() >= 2; } // a frame made from the title's motion vectors and depth, by either
// The title's thread only copies its frame (and UI plane) into a ring of three and
// goes on; a thread of the FG's own shows the mix, waits half a frame, then the frame,
// so waiting for the display never holds the title up.
// (Of three; of FG_SLOTS with VICTORY_FRAMEGEN_READY, whose slots are taken as they come free: below.)
#define FG_SLOTS 6
static id<MTLTexture> fg_ring[FG_SLOTS], fg_oring[FG_SLOTS];
static int fg_ohas[FG_SLOTS], fg_pq[FG_SLOTS] /* the title's HDR10 plane */, fg_latest = -1, fg_prevslot = -1;
static u64 fg_seq;
static pthread_mutex_t fg_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t fg_cv = PTHREAD_COND_INITIALIZER;
static u64 fg_last;
static double fg_dt = 0.1, fg_fps = -1.0;
// VICTORY_FRAMEGEN_PACE: the title's frame time for the hold alone, which one long frame does not move: each time
// between presents counts as the middle one of itself and the two before it (the same weights as fg_dt after that).
static double fg_dt_pace = 0.1, fg_dt_was[2];
static double fg_mid3(double a, double b, double c) { return a > b ? (b > c ? b : a > c ? c : a) : (a > c ? a : b > c ? c : b); }
static double fg_real_fps(void) { return fg_fps; }
static void fg_tick(void)
{
    u64 now = now_ns();
    if (fg_last) {
        double dt = (double)(now - fg_last) * 1e-9; if (dt > 0.5) dt = 0.5;
        double mid = fg_dt_was[0] > 0.0 && fg_dt_was[1] > 0.0 ? fg_mid3(fg_dt_was[0], fg_dt_was[1], dt) : dt;
        fg_dt_pace = fg_fps < 0 ? mid : fg_dt_pace * 0.85 + mid * 0.15;
        fg_dt_was[0] = fg_dt_was[1]; fg_dt_was[1] = dt;
        fg_dt = fg_fps < 0 ? dt : fg_dt * 0.85 + dt * 0.15; fg_fps = 1.0 / fg_dt;
    }
    fg_last = now;
}
static id<MTLTexture> fg_fit(id<MTLTexture> have, id<MTLTexture> like)
{
    if (have && have.width == like.width && have.height == like.height && have.pixelFormat == like.pixelFormat) return have;
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:like.pixelFormat width:like.width height:like.height mipmapped:NO];
    td.usage = MTLTextureUsageShaderRead; td.storageMode = MTLStorageModePrivate;
    // (`have` goes: the caller puts the new one in its place.)
    lg_sub(LG_FG, have);
    lg_mark();
    id<MTLTexture> t = [device newTextureWithDescriptor:td];
    lg_mark();
    lg_add(LG_FG, t);
    return t;
}
// The gaps between pictures shown (log only, on unless VICTORY_PRESENT_GAPS=0): every drawable given to the
// display, with a generator or without, says when it reached it (its presented time, 0 if never shown), and the gap
// since the picture before counts for the kind of the one that ends it: the title's own frame, a generated one, or a
// mix of two of the title's. Every 5 s a line: pictures by kind and those never shown, and for all, the own and the
// made (generated and mixed) the mean, p95, p99 and longest gap and the gaps over 50 and 100 ms (since the start too).
// Percentiles from bins of 0.5 ms up to 500 ms. One block a picture, run on Metal's thread.
enum { PG_OWN, PG_MADE, PG_ALL, PG_KINDS };
#define PG_BINS 1000
static os_unfair_lock pg_lock = OS_UNFAIR_LOCK_INIT;
static uint32_t pg_bins[PG_KINDS][PG_BINS + 1];
static u64 pg_n[PG_KINDS], pg_50[PG_KINDS], pg_100[PG_KINDS], pg_50_all[PG_KINDS], pg_100_all[PG_KINDS];
static double pg_sum[PG_KINDS], pg_most[PG_KINDS], pg_last_at;
static u64 pg_shown_n[3], pg_never;
static int pg_on(void)
{
    static int on = -1;
    if (on < 0) { const char *e = getenv("VICTORY_PRESENT_GAPS"); on = !(e && strcmp(e, "0") == 0); }
    return on;
}
// `kind` 0 the title's own, 1 generated, 2 a mix; `at` the presented time (s).
static void pg_shown(int kind, double at)
{
    os_unfair_lock_lock(&pg_lock);
    if (at <= 0.0) { pg_never++; os_unfair_lock_unlock(&pg_lock); return; }
    pg_shown_n[kind]++;
    if (pg_last_at > 0.0 && at > pg_last_at) {
        const double ms = (at - pg_last_at) * 1e3;
        const int ks[2] = { kind == 0 ? PG_OWN : PG_MADE, PG_ALL };
        int bin = (int)(ms * 2.0);
        if (bin > PG_BINS) bin = PG_BINS;
        for (int i = 0; i < 2; i++) {
            const int k = ks[i];
            pg_bins[k][bin]++; pg_n[k]++; pg_sum[k] += ms;
            if (ms > pg_most[k]) pg_most[k] = ms;
            if (ms > 50.0) { pg_50[k]++; pg_50_all[k]++; }
            if (ms > 100.0) { pg_100[k]++; pg_100_all[k]++; }
        }
    }
    if (at > pg_last_at) pg_last_at = at;
    os_unfair_lock_unlock(&pg_lock);
}
static void pg_watch(id<CAMetalDrawable> drawable, int kind)
{
    if (!pg_on()) return;
    [drawable addPresentedHandler:^(id<MTLDrawable> shown) { pg_shown(kind, shown.presentedTime); }];
}
// The gap (ms, the bin's upper edge, at most the longest) at or below which `share` of kind `k`'s fall. Under pg_lock.
static double pg_quantile(int k, double share)
{
    if (!pg_n[k]) return 0.0;
    const u64 want = (u64)ceil(share * (double)pg_n[k]);
    u64 seen = 0;
    for (int b = 0; b <= PG_BINS; b++) {
        seen += pg_bins[k][b];
        if (seen >= want) return b == PG_BINS ? pg_most[k] : fmin((b + 1) * 0.5, pg_most[k]);
    }
    return pg_most[k];
}
// 28 (tests): pictures of kinds `kind` shown at `at` (s) go through pg_shown on a clean slate; out, for all, own and
// made: gaps, over 50 and over 100 ms, p95 and p99 and the longest (µs); the slate is clean again after.
struct pg_test_args { u64 n, kind[16]; double at[16]; u64 out[PG_KINDS][6]; };
static void pg_clear(void)
{
    memset(pg_bins, 0, sizeof pg_bins);
    memset(pg_n, 0, sizeof pg_n); memset(pg_50, 0, sizeof pg_50); memset(pg_100, 0, sizeof pg_100);
    memset(pg_sum, 0, sizeof pg_sum); memset(pg_most, 0, sizeof pg_most);
    memset(pg_shown_n, 0, sizeof pg_shown_n); pg_never = 0;
}
static NTSTATUS pg_test(void *p)
{
    struct pg_test_args *a = p;
    os_unfair_lock_lock(&pg_lock);
    pg_clear(); pg_last_at = 0.0;
    os_unfair_lock_unlock(&pg_lock);
    for (u64 i = 0; i < a->n && i < 16; i++) pg_shown((int)a->kind[i], a->at[i]);
    os_unfair_lock_lock(&pg_lock);
    for (int k = 0; k < PG_KINDS; k++) {
        a->out[k][0] = pg_n[k]; a->out[k][1] = pg_50[k]; a->out[k][2] = pg_100[k];
        a->out[k][3] = (u64)(pg_quantile(k, 0.95) * 1e3); a->out[k][4] = (u64)(pg_quantile(k, 0.99) * 1e3);
        a->out[k][5] = (u64)(pg_most[k] * 1e3 + 0.5);
    }
    pg_clear(); pg_last_at = 0.0;
    memset(pg_50_all, 0, sizeof pg_50_all); memset(pg_100_all, 0, sizeof pg_100_all);
    os_unfair_lock_unlock(&pg_lock);
    return 0;
}
// From each present of the title's: the line every 5 s.
static void pg_report(void)
{
    static _Atomic u64 last;
    const u64 now = now_ns(), was = atomic_load(&last);
    if (!pg_on() || now - was < 5000000000ull || !atomic_compare_exchange_strong(&last, &(u64){ was }, now)) return;
    if (!was) return;
    char line[1024];
    os_unfair_lock_lock(&pg_lock);
    int n = snprintf(line, sizeof line, "victory_metal: present gaps (5 s): shown own %llu, generated %llu, mixed %llu, never shown %llu;",
                     pg_shown_n[0], pg_shown_n[1], pg_shown_n[2], pg_never);
    static const char *const names[PG_KINDS] = { "own", "made", "all" };
    const int order[PG_KINDS] = { PG_ALL, PG_OWN, PG_MADE };
    for (int i = 0; i < PG_KINDS && n > 0 && n < (int)sizeof line; i++) {
        const int k = order[i];
        n += snprintf(line + n, sizeof line - n, " %s %llu: mean %.1f ms, p95 %.1f, p99 %.1f, longest %.1f, over 50 ms %llu, over 100 ms %llu (since the start %llu, %llu);",
                      names[k], pg_n[k], pg_n[k] ? pg_sum[k] / (double)pg_n[k] : 0.0, pg_quantile(k, 0.95), pg_quantile(k, 0.99), pg_most[k],
                      pg_50[k], pg_100[k], pg_50_all[k], pg_100_all[k]);
    }
    pg_clear();
    os_unfair_lock_unlock(&pg_lock);
    fprintf(stderr, "%s\n", line);
}
// With a generator: when each picture reached the display (the drawable's presented time), as how far the title's
// frame stood from the middle between the generated frames before and after it; 0 is an even rhythm, half the pair's
// length is the two pictures of a pair shown one right after the other. Counted over whole generated -> title's ->
// generated runs, on the "framegen: shown" line.
static os_unfair_lock fg_pace_lock = OS_UNFAIR_LOCK_INIT;
static double fg_at_gen, fg_at_real, fg_off_sum, fg_off_worst, fg_pair_sum;
static u64 fg_off_n;
static void fg_presented(int generated, double at)
{
    if (at <= 0.0) return; // never shown
    os_unfair_lock_lock(&fg_pace_lock);
    if (!generated) fg_at_real = fg_at_gen > 0.0 && fg_at_real == 0.0 ? at : -1.0;
    else {
        if (fg_at_gen > 0.0 && fg_at_real > fg_at_gen && at > fg_at_real && at - fg_at_gen < 0.5) {
            double off = fabs((fg_at_real - fg_at_gen) - (at - fg_at_real)) * 0.5;
            fg_off_sum += off; fg_pair_sum += at - fg_at_gen; fg_off_n++;
            if (off > fg_off_worst) fg_off_worst = off;
        }
        fg_at_gen = at; fg_at_real = 0.0;
    }
    os_unfair_lock_unlock(&fg_pace_lock);
}
// VICTORY_FRAMEGEN_PACE=<0.1-1>, with a generator. Off without it.
// - The generated picture of a pair is given to the display to hold before the title's frame takes its place
//   (presentDrawable:afterMinimumDuration:), so the two are not shown one right after the other: for a whole number of
//   the display's refreshes, the number nearest to that share of half the title's frame time (fg_hold; the time is
//   fg_dt_pace). (Before the owner's session 6 the most that fit in it: three of 8.33 ms only from a frame of 50.0 ms on, and
//   the title's frames of 48 to 52 ms held two and three by turns, the title's frame 8 ms before the middle of its
//   pair with two: the owner's session 6, run gmp.) The generated picture itself is held back by nothing. (Until 20 December every picture asked for the
//   share of half the frame as it was; the display rounds that up to its refresh, 27.5 ms to 33.3 at 120 Hz, a pair
//   took longer than the title's frame, the pictures queued and four title's frames of five were shown late.)
// - When the title's next frame came before a pair was shown, the frame is shown at once as before, and the picture
//   generated to that next frame is not shown: its frame is, at once, and the pairs go on from the one after
//   (counted, "generated ones not shown" on the "framegen: shown" line).
static double fg_pace(void)
{
    static double share = -1.0;
    if (share < 0.0) { const char *v = getenv("VICTORY_FRAMEGEN_PACE"); double x = v ? atof(v) : 0.0; share = x >= 0.1 && x <= 1.0 ? x : 0.0; }
    return share;
}
// The display's refresh (s): the main display's mode; 1/60 where it names none.
static double fg_refresh(void)
{
    static double step = 0.0;
    if (step <= 0.0) {
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(CGMainDisplayID());
        double hz = mode ? CGDisplayModeGetRefreshRate(mode) : 0.0;
        if (mode) CGDisplayModeRelease(mode);
        step = hz >= 24.0 && hz <= 480.0 ? 1.0 / hz : 1.0 / 60.0;
    }
    return step;
}
// The refreshes a generated picture is held for: the number whose time is nearest to `share` of half of `dt`, the
// title's frame time, on a display refreshed every `step` seconds (none where that is less than half a refresh).
// So the title's frame comes no more than half a refresh off the place asked, before it or after; rounded down it
// came up to a whole one before, and a frame time at a multiple of two refreshes changed the count with every
// small step of it.
static u64 fg_hold_steps(double dt, double step, double share)
{
    if (!(dt > 0.0) || !(step > 0.0) || !(share > 0.0)) return 0;
    double n = floor(dt * 0.5 * share / step + 0.5 + 1e-6);
    return n < 1.0 ? 0 : n > 64.0 ? 64 : (u64)n;
}
// That as the least time (s) asked of the display: half a refresh short of it, since the display takes the picture
// away at the first refresh after the time asked.
static double fg_hold(double dt, double step, double share)
{
    u64 n = fg_hold_steps(dt, step, share);
    return n ? ((double)n - 0.5) * step : 0.0;
}
// The title's frame time (s) at and under which nothing is generated: doubled, the pictures would come nearer to each
// other than the display shows them. 2.4 refreshes: 20 ms at 120 Hz (50 frames a second of the title's), 40 at 60 Hz,
// which was the one number for every display. `most` (VICTORY_FRAMEGEN_MAX): pictures a second to count with in place
// of the display's refreshes, if fewer; 0: the display's.
static double fg_least(double step, double most)
{
    const double shows = step > 0.0 ? 1.0 / step : 60.0;
    return 2.4 / (most > 0.0 && most < shows ? most : shows);
}
// Whether the title's frames are too short for it, `was` the answer for the frame before: once they are, they must be
// a tenth longer than the limit before anything is generated again, so that a frame time at the limit does not turn
// the generator on and off.
static int fg_short(double dt, double least, int was) { return dt <= (was ? least * 1.1 : least); }
static double fg_limit(void)
{
    static double least = 0.0;
    if (least > 0.0) return least;
    if (fg_mode() == 3) return least = 0.04; // (MetalFX's generator: as it was, not tried under it)
    const char *v = getenv("VICTORY_FRAMEGEN_MAX");
    const double most = v ? atof(v) : 0.0;
    const int taken = most >= 24.0 && most <= 480.0;
    if (v && !taken) fprintf(stderr, "victory_metal: VICTORY_FRAMEGEN_MAX=%s is not a number from 24 to 480: not taken\n", v);
    least = fg_least(fg_refresh(), taken ? most : 0.0);
    fprintf(stderr, "victory_metal: framegen: nothing is generated while the title's frames are %.1f ms or shorter (the display's refresh %.2f ms%s)\n",
            least * 1e3, fg_refresh() * 1e3, taken ? ", VICTORY_FRAMEGEN_MAX" : "");
    return least;
}
// Tests: fg_hold_steps and fg_hold of `dt`, `step`, `share`; the middle one of `d`; fg_least of `step` and `most`, and
// fg_short of `dt` under it after `was`.
struct fg_pace_test_args { double dt, step, share, hold; u64 steps; double d[3], mid, most, least; u64 was, brief; };
static NTSTATUS fg_pace_test(void *p)
{
    struct fg_pace_test_args *a = p;
    a->steps = fg_hold_steps(a->dt, a->step, a->share);
    a->hold = fg_hold(a->dt, a->step, a->share);
    a->mid = fg_mid3(a->d[0], a->d[1], a->d[2]);
    a->least = fg_least(a->step, a->most);
    a->brief = (u64)fg_short(a->dt, a->least, a->was != 0);
    return 0;
}
// VICTORY_FRAMEGEN=mvfg. The generator is vodka-macos's (mathiash98/vodka-macos e64c6ae, GPL-3.0-or-later,
// crates/larp-gpu/src/mvfg.hlsl and mvfg.rs; there "adapted from larp-macos c97f36cc", a port of the frame generator
// written for the PS5 version of the same title, ps5-mvfg fork, native/m3b3/mvfg.comp): its passes 9, 2, 3, 7 and 6/8
// in the Metal shading language, the rules and their numbers as they are there. The newer frame's (B's) motion is
// dilated by the nearest depth (mvfg_prep); B's texels are carried to the time being generated and the nearest wins a
// place (mvfg_keys, mvfg_scatter); the gaps take their motion from a pyramid kept in one 64x64 tile's threadgroup
// memory (mvfg_tiled); and each pixel is taken from the older frame (A) and B where both see it, from the one that
// does where one does, and from the same place in both where the motion does not describe what is shown
// (mvfg_resolve; mvfg_resolve_sdr is the same with the flags fixed at "inverted depth" alone). Motion vectors are in
// render pixels after the title's scale and point from B to A; depth is kept as 1 at the near plane, 0 at the far one.
// One rule is ours: where the title drew nothing (the bars of a cutscene) its motion vectors hold -10000 in both, and
// a vector of 5000 pixels or more is taken as none.
//
// A frame's depth and motion vectors are copied where its upscaling command stands (K_UPSCALE: fg_pdepth, fg_pmotion;
// the title may write them again before it presents) and go with the frame into its slot of the ring at the present.
// All of it is touched under submit_lock alone. VICTORY_FRAMEGEN_OFF=<names, comma separated> turns single rules off
// for comparing (nogap, noedge, noshade, nocore, noboth, nofringe; mvflip: the vectors point the other way), and
// nogen takes the copies and generates nothing.
//
// VICTORY_FRAMEGEN_EDGE=1 or 2 (off by default): another rule for the edge of a shadow that goes along with the camera, as
// the car's own does. The road under it moves and the shadow does not, so along the road's vector one frame is lit and
// the other is not. The rule as it is takes the same place of both frames where five places 8 pixels apart agree within
// a fixed number of codes; the grain of a road going by passes that number here and there, and neighbours are decided
// differently. With the switch the two are compared instead: the same place is taken where the frames agree better
// there than along the vector. 2 is the stronger of the two: for fainter shadows, and at a smaller difference.
//
// VICTORY_FRAMEGEN_RIM=1 (off by default): no thin line along the picture's sides and its lower edge on a drive ahead.
// Near the edge, where the newer frame's place comes to it, the rules go over to the same place of both frames, and
// past it they take that too; between the two were a few pixels with neither, the older frame along the vector alone:
// brighter than what is beside them (the picture darkens to its edges) and sharper. With the switch they are as both.
struct fg_k { uint32_t rsz[2], rsz_a[2], osz[2]; float vscale[2], vscale_a[2], t; uint32_t level, flags; float nearp, farp; uint32_t pad; };
struct fg_inputs { int valid, reset; uint32_t rsz[2], inverted; float vscale[2], planes[2], jitter[2], fov; };
static id<MTLTexture> fg_depth[FG_SLOTS], fg_motion[FG_SLOTS], fg_gen[FG_SLOTS], fg_pdepth, fg_pmotion, fg_dil, fg_lvl;
static id<MTLBuffer> fg_pbuf, fg_keys;
static struct fg_inputs fg_in[FG_SLOTS], fg_pin;
static int fg_latest_gen;
static u64 fg_context = ~0ull;
static _Atomic u64 fg_n_real, fg_n_gen, fg_n_reset, fg_n_noin, fg_n_fast, fg_n_wait, fg_n_skipped, fg_n_dropped, fg_gpu_ns, fg_gpu_n;

static const char *MVFG_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct K {\n"
    "    uint2 rsz;\n"
    "    uint2 rszA;\n"
    "    uint2 osz;\n"
    "    float2 vscale;\n"
    "    float2 vscaleA;\n"
    "    float t;\n"
    "    uint level;\n"
    "    uint flags;\n"
    "    float nearp;\n"
    "    float farp;\n"
    "    uint pad0;\n"
    "};\n"
    "#define F_DEPTH_INVERTED 1u\n"
    "#define F_HDR 2u\n"
    "#define F_NOGAP 8u\n"
    "#define F_NOEDGE 16u\n"
    "#define F_NOSHADE 32u\n"
    "#define F_NOCORE 64u\n"
    "#define F_NOBOTH 128u\n"
    "#define F_MVFLIP 256u\n"
    "#define F_PQ 512u\n"
    "#define F_NOPQ 1024u\n"
    "#define F_EDGE 2048u\n"
    "#define F_EDGE_MORE 4096u\n"
    "#define F_RIM 8192u\n"
    "#define F_NOFRINGE 0x80000000u\n"
    "typedef texture2d<float> T;\n"
    "constexpr sampler linearClamp(filter::linear, mip_filter::none, address::clamp_to_edge);\n"
    "static inline float rz_of(const K k, float d) { return (k.flags & F_DEPTH_INVERTED) != 0u ? d : 1.0f - d; }\n"
    "static inline float meters(const K k, float rz)\n"
    "{\n"
    "    const float n = min(k.nearp, k.farp), f = max(k.nearp, k.farp);\n"
    "    const float far_inf = n / max(rz, 1e-9f);\n"
    "    const float finite = n * f / (n + max(rz, 0.0f) * (f - n));\n"
    "    return rz <= 0.0f ? 1e5f : ((f > 1e6f || f <= n) ? far_inf : finite);\n"
    "}\n"
    "static inline float rzT(const K k, T depth, int2 q, uint2 size)\n"
    "{\n"
    "    return rz_of(k, depth.read(uint2(clamp(q, int2(0, 0), int2(size) - 1))).x);\n"
    "}\n"
    "static inline float2 mT(const K k, T mv, int2 q, uint2 size, float2 s)\n"
    "{\n"
    "    const float2 raw = mv.read(uint2(clamp(q, int2(0, 0), int2(size) - 1))).xy;\n"
    "    const float2 m = any(abs(raw) >= float2(5000.0f)) ? float2(0.0f) : raw * s;\n"
    "    return (k.flags & F_MVFLIP) != 0u ? -m : m;\n"
    "}\n"
    "#define rzB(q) rzT(k, depthB, (q), k.rsz)\n"
    "#define rzA(q) rzT(k, depthA, (q), k.rszA)\n"
    "#define mB(q) mT(k, mvB, (q), k.rsz, k.vscale)\n"
    "#define mA(q) mT(k, mvA, (q), k.rszA, k.vscaleA)\n"
    "kernel void mvfg_prep(uint3 id [[thread_position_in_grid]], uint lane [[thread_index_in_threadgroup]],\n"
    "                      constant K &kc [[buffer(0)]], device uint *keys [[buffer(1)]],\n"
    "                      T depthB [[texture(2)]], T mvB [[texture(3)]],\n"
    "                      texture2d<float, access::write> dil [[texture(6)]],\n"
    "                      texture2d<float, access::write> lvl0 [[texture(7)]])\n"
    "{\n"
    "    const K k = kc;\n"
    "    threadgroup float depths[12 * 12];\n"
    "    const int2 o = int2(id.xy);\n"
    "    const int2 origin = (o & ~7) - 2;\n"
    "    for (uint n = 0; n < 3; ++n) {\n"
    "        const uint i = lane + 64 * n;\n"
    "        if (i < 144)\n"
    "            depths[i] = rzB(origin + int2(i % 12, i / 12));\n"
    "    }\n"
    "    threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "#define prepDepth(q) depths[((q) - origin).y * 12 + ((q) - origin).x]\n"
    "    if (o.x >= int(k.rsz.x) || o.y >= int(k.rsz.y))\n"
    "        return;\n"
    "    keys[uint(o.y) * k.rsz.x + uint(o.x)] = 0u;\n"
    "    lvl0.write(float4(0.0f), uint2(o));\n"
    "    float bd = -1.0f;\n"
    "    int2 nearest = o;\n"
    "    for (int dy = -1; dy <= 1; ++dy)\n"
    "        for (int dx = -1; dx <= 1; ++dx) {\n"
    "            const int2 q = o + int2(dx, dy);\n"
    "            const float d = prepDepth(q);\n"
    "            if (d > bd) {\n"
    "                bd = d;\n"
    "                nearest = q;\n"
    "            }\n"
    "        }\n"
    "    float2 bm = bd > -1.0f ? mB(nearest) : float2(0.0f, 0.0f);\n"
    "    if (bd > 0.0f && (k.flags & F_NOEDGE) == 0u) {\n"
    "        const int2 DIRS[8] = { int2(1, 0), int2(1, 1), int2(0, 1), int2(-1, 1), int2(-1, 0), int2(-1, -1), int2(0, -1), int2(1, -1) };\n"
    "        float fd = 1e30f;\n"
    "        int2 farthest = o;\n"
    "        for (int i = 0; i < 16; ++i) {\n"
    "            const int2 q = o + DIRS[i & 7] * (1 + (i >> 3));\n"
    "            const float d = max(prepDepth(q), 0.0f);\n"
    "            if (d < fd) {\n"
    "                fd = d;\n"
    "                farthest = q;\n"
    "            }\n"
    "        }\n"
    "        const float zn = meters(k, bd), zf = meters(k, fd);\n"
    "        if (zf > zn * 1.2f + 0.1f) {\n"
    "            const float2 fm = mB(farthest);\n"
    "            float best = -1.0f;\n"
    "            for (int j = 0; j < 17; ++j) {\n"
    "                const int2 q = o + (j == 0 ? int2(0, 0) : DIRS[(j - 1) & 7] * (1 + ((j - 1) >> 3)));\n"
    "                if (prepDepth(q) > bd * 0.9f) {\n"
    "                    const float2 candidate = mB(q);\n"
    "                    const float e = length(candidate - fm);\n"
    "                    if (e > best) {\n"
    "                        best = e;\n"
    "                        bm = candidate;\n"
    "                    }\n"
    "                }\n"
    "            }\n"
    "        }\n"
    "    }\n"
    "    dil.write(float4(bm, max(bd, 0.0f), 1.0f), uint2(o));\n"
    "#undef prepDepth\n"
    "}\n"
    "static inline uint scatter_key(float4 v)\n"
    "{\n"
    "    uint key = 1u;\n"
    "    if (v.z > 0.0f) {\n"
    "        const int q = max(int(floor((log2(v.z) + 40.0f) * 3.8018f)), 0);\n"
    "        key = ((uint(q) << 8) | uint(255 - min(int(length(v.xy)), 255))) + 1u;\n"
    "    }\n"
    "    return key;\n"
    "}\n"
    "kernel void mvfg_keys(uint3 id [[thread_position_in_grid]], constant K &kc [[buffer(0)]],\n"
    "                      device atomic_uint *keys [[buffer(1)]], T dil [[texture(6)]])\n"
    "{\n"
    "    const K k = kc;\n"
    "    const int2 o = int2(id.xy);\n"
    "    if (o.x >= int(k.rsz.x) || o.y >= int(k.rsz.y))\n"
    "        return;\n"
    "    const float4 v = dil.read(uint2(o));\n"
    "    if (v.w < 0.5f)\n"
    "        return;\n"
    "    const uint key = scatter_key(v);\n"
    "    const float2 pos = float2(o) + (1.0f - k.t) * v.xy;\n"
    "    const int2 f = int2(floor(pos));\n"
    "    for (int j = 0; j < 4; ++j) {\n"
    "        const int2 q = f + int2(j & 1, j >> 1);\n"
    "        if (q.x < 0 || q.y < 0 || q.x >= int(k.rsz.x) || q.y >= int(k.rsz.y))\n"
    "            continue;\n"
    "        atomic_fetch_max_explicit(&keys[uint(q.y) * k.rsz.x + uint(q.x)], key, memory_order_relaxed);\n"
    "    }\n"
    "}\n"
    "kernel void mvfg_scatter(uint3 id [[thread_position_in_grid]], constant K &kc [[buffer(0)]],\n"
    "                         const device uint *keys [[buffer(1)]], T dil [[texture(6)]],\n"
    "                         texture2d<float, access::write> lvl0 [[texture(7)]])\n"
    "{\n"
    "    const K k = kc;\n"
    "    const int2 o = int2(id.xy);\n"
    "    if (o.x >= int(k.rsz.x) || o.y >= int(k.rsz.y))\n"
    "        return;\n"
    "    const float4 v = dil.read(uint2(o));\n"
    "    if (v.w < 0.5f)\n"
    "        return;\n"
    "    const uint key = scatter_key(v);\n"
    "    const float2 pos = float2(o) + (1.0f - k.t) * v.xy;\n"
    "    const int2 f = int2(floor(pos));\n"
    "    for (int j = 0; j < 4; ++j) {\n"
    "        const int2 q = f + int2(j & 1, j >> 1);\n"
    "        if (q.x < 0 || q.y < 0 || q.x >= int(k.rsz.x) || q.y >= int(k.rsz.y))\n"
    "            continue;\n"
    "        if (keys[uint(q.y) * k.rsz.x + uint(q.x)] == key)\n"
    "            lvl0.write(float4(v.xy, v.z, 1.0f), uint2(q));\n"
    "    }\n"
    "}\n"
    "#define EMPTY 0xffffffffu\n"
    "static inline uint farther(uint a, uint b) { return (b >> 12) < (a >> 12) ? b : a; }\n"
    "kernel void mvfg_tiled(uint3 group [[threadgroup_position_in_grid]], uint lane [[thread_index_in_threadgroup]],\n"
    "                       constant K &kc [[buffer(0)]], texture2d<float, access::read_write> lvl0 [[texture(7)]])\n"
    "{\n"
    "    const K k = kc;\n"
    "    threadgroup uint winners[1365];\n"
    "    const uint2 origin = group.xy * 64u;\n"
    "    uint gaps = 0u;\n"
    "    for (uint c = 0u; c < 4u; ++c) {\n"
    "        const uint cell = lane + c * 256u;\n"
    "        const uint2 top = uint2(cell & 31u, cell >> 5) * 2u;\n"
    "        uint best = EMPTY;\n"
    "        for (uint j = 0u; j < 4u; ++j) {\n"
    "            const uint2 q = top + uint2(j & 1u, j >> 1);\n"
    "            if (all(origin + q < k.rsz)) {\n"
    "                const float4 v = lvl0.read(origin + q);\n"
    "                if (v.w < 0.5f)\n"
    "                    gaps |= 1u << (4u * c + j);\n"
    "                else if (v.z < 1e30f)\n"
    "                    best = farther(best, as_type<uint>(max(v.z, 0.0f)) | (q.y << 6) | q.x);\n"
    "            }\n"
    "        }\n"
    "        winners[cell] = best;\n"
    "    }\n"
    "    uint start = 0u;\n"
    "    for (uint side = 32u; side > 1u; side >>= 1) {\n"
    "        threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "        const uint hside = side >> 1;\n"
    "        if (lane < hside * hside) {\n"
    "            const uint child = start + 2u * (lane % hside + (lane / hside) * side);\n"
    "            const uint a = farther(winners[child], winners[child + 1u]);\n"
    "            const uint b = farther(winners[child + side], winners[child + side + 1u]);\n"
    "            winners[start + side * side + lane] = farther(a, b);\n"
    "        }\n"
    "        start += side * side;\n"
    "    }\n"
    "    threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "    if (gaps == 0u) return;\n"
    "    for (uint n = 0u; n < 4u; ++n) {\n"
    "        const uint mask = (gaps >> (4u * n)) & 15u;\n"
    "        if (mask == 0u) continue;\n"
    "        const uint cell = lane + n * 256u;\n"
    "        const uint2 parent = uint2(cell & 31u, cell >> 5);\n"
    "        uint winner = winners[cell];\n"
    "        uint offset = 0u;\n"
    "        uint2 q = parent;\n"
    "        for (uint width = 32u; width > 1u; width >>= 1) {\n"
    "            offset += width * width;\n"
    "            q >>= 1;\n"
    "            if (winner == EMPTY)\n"
    "                winner = winners[offset + q.y * (width >> 1) + q.x];\n"
    "        }\n"
    "        if (winner == EMPTY) continue;\n"
    "        const float4 value = lvl0.read(origin + uint2(winner & 63u, (winner >> 6) & 63u));\n"
    "        for (uint j = 0u; j < 4u; ++j)\n"
    "            if ((mask & (1u << j)) != 0u)\n"
    "                lvl0.write(value, origin + 2u * parent + uint2(j & 1u, j >> 1));\n"
    "    }\n"
    "}\n"
    "static inline float3 pq_encode(float3 lin)\n"
    "{\n"
    "    const float3 y = pow(max(lin * (80.0f / 10000.0f), 0.0f), 0.1593017578f);\n"
    "    return pow((0.8359375f + 18.8515625f * y) / (1.0f + 18.6875f * y), 78.84375f);\n"
    "}\n"
    "static inline float3 pq_decode(float3 e)\n"
    "{\n"
    "    const float3 p = pow(max(e, 0.0f), 1.0f / 78.84375f);\n"
    "    return pow(max(p - 0.8359375f, 0.0f) / (18.8515625f - 18.6875f * p), 1.0f / 0.1593017578f) * (10000.0f / 80.0f);\n"
    "}\n"
    "static inline float4 enc(const K k, float4 c) { return (k.flags & F_HDR) != 0u ? float4(pq_encode(c.rgb) * 255.0f, c.a) : c * 255.0f; }\n"
    "static inline float4 fetch(const K k, T s, int2 q) { return enc(k, s.read(uint2(clamp(q, int2(0, 0), int2(k.osz) - 1)))); }\n"
    "static inline float4 bilinear(const K k, T s, float2 q) { return enc(k, s.sample(linearClamp, q / float2(k.osz), level(0.0f))); }\n"
    "static inline float3 lp5(const K k, T s, float2 q)\n"
    "{\n"
    "    const int2 c = int2(q);\n"
    "    float3 a = float3(0.0f);\n"
    "    for (int i = 0; i < 5; ++i) {\n"
    "        const int2 off = i == 0 ? int2(0, 0) : int2((i & 1) != 0 ? 8 : -8, i > 2 ? 8 : -8);\n"
    "        a += fetch(k, s, c + off).rgb;\n"
    "    }\n"
    "    return a / 5.0f;\n"
    "}\n"
    // How far apart two colours are, for the rules' thresholds, which were chosen in sRGB's codes. In PQ a step of
    // sRGB's is 1.3 codes in the dark and a quarter of one at white; this makes it about one again (within a tenth up to
    // SDR white). The colours themselves are mixed as they are.
    "static inline float3 apart(const K k, float3 a, float3 b)\n"
    "{\n"
    "    const float3 d = abs(a - b);\n"
    "    return (k.flags & (F_PQ | F_NOPQ)) == F_PQ ? d * (0.55f * exp2((a + b) * 0.01f)) : d;\n"
    "}\n"
    // VICTORY_FRAMEGEN_EDGE: how far apart the two frames are about a place of each: there, or on average over it and four
    // places near it, whichever is more (one place alone may agree by chance where the road's grain does).
    "static inline float apart_about(const K k, T frameA, T frameB, float2 qA, float2 qB)\n"
    "{\n"
    "    float sum = 0.0f, here = 0.0f;\n"
    "    for (int i = 0; i < 5; ++i) {\n"
    "        const float2 n = i == 0 ? float2(0.0f) : i == 1 ? float2(1.0f, 2.0f) : i == 2 ? float2(-1.0f, -2.0f) : i == 3 ? float2(-2.0f, 1.0f) : float2(2.0f, -1.0f);\n"
    "        const float3 d = apart(k, bilinear(k, frameA, qA + n).rgb, bilinear(k, frameB, qB + n).rgb);\n"
    "        const float most = max(d.r, max(d.g, d.b));\n"
    "        here = i == 0 ? most : here;\n"
    "        sum += most;\n"
    "    }\n"
    "    return max(here, sum / 5.0f);\n"
    "}\n"
    "static inline float4 out_of(const K k, float3 c, float a)\n"
    "{\n"
    "    if ((k.flags & F_HDR) != 0u)\n"
    "        return float4(pq_decode(c / 255.0f), a);\n"
    "    return float4(saturate(c / 255.0f), a / 255.0f);\n"
    "}\n"
    "static inline bool near_edge(const K k, T depth, uint2 size, int2 q, float zP)\n"
    "{\n"
    "    for (int i = 0; i < 4; ++i) {\n"
    "        const int2 n = q + (i == 0 ? int2(1, 0) : i == 1 ? int2(-1, 0) : i == 2 ? int2(0, 1) : int2(0, -1));\n"
    "        if (meters(k, rzT(k, depth, n, size)) < zP * 0.8f - 0.1f)\n"
    "            return true;\n"
    "    }\n"
    "    return false;\n"
    "}\n"
    "static inline void resolve_body(const K k, uint2 gid, const device uint *keys, T frameA, T frameB, T depthB, T mvB,\n"
    "                                T depthA, T mvA, T lvl0, texture2d<float, access::write> outImg)\n"
    "{\n"
    "    const float t = k.t;\n"
    "    const int2 p = int2(gid);\n"
    "    if (p.x >= int(k.osz.x) || p.y >= int(k.osz.y))\n"
    "        return;\n"
    "    const float2 sc = float2(k.osz) / float2(k.rsz);\n"
    "    const float2 scA = float2(k.osz) / float2(k.rszA);\n"
    "    const int2 r = clamp(int2(float2(p) / sc), int2(0, 0), int2(k.rsz) - 1);\n"
    "    float4 v = lvl0.read(uint2(r));\n"
    "    if (v.w < 0.5f)\n"
    "        v = float4(mB(r), rzB(r), 1.0f);\n"
    "    const bool hole = keys[uint(r.y) * k.rsz.x + uint(r.x)] == 0u;\n"
    "    bool offB = false;\n"
    "    if (hole && (k.flags & F_NOCORE) == 0u) {\n"
    "        float2 M = v.xy;\n"
    "        const float2 pr = (float2(p) + 0.5f) / sc, rlim = float2(k.rsz);\n"
    "        for (int it = 0; it < 4 && !offB; ++it) {\n"
    "            const float2 d = (1.0f - t) * M;\n"
    "            float2 q = pr - d;\n"
    "            const bool out_ = !(all(q >= float2(0.0f, 0.0f)) && all(q < rlim));\n"
    "            if (out_) {\n"
    "                float s = 1.0f;\n"
    "                if (q.x < 0.5f)\n"
    "                    s = min(s, (pr.x - 0.5f) / max(d.x, 1e-3f));\n"
    "                if (q.x > rlim.x - 0.5f)\n"
    "                    s = min(s, (pr.x - (rlim.x - 0.5f)) / min(d.x, -1e-3f));\n"
    "                if (q.y < 0.5f)\n"
    "                    s = min(s, (pr.y - 0.5f) / max(d.y, 1e-3f));\n"
    "                if (q.y > rlim.y - 0.5f)\n"
    "                    s = min(s, (pr.y - (rlim.y - 0.5f)) / min(d.y, -1e-3f));\n"
    "                q = pr - max(s, 0.0f) * d;\n"
    "            }\n"
    "            const int2 iq = clamp(int2(q), int2(0, 0), int2(k.rsz) - 1);\n"
    "            const float2 n = mB(iq);\n"
    "            if (out_ && length(n - M) < 0.25f * length(M) + 2.0f) {\n"
    "                offB = true;\n"
    "                v.xyz = float3(n, rzB(iq));\n"
    "            }\n"
    "            M = n;\n"
    "        }\n"
    "    }\n"
    "    if (hole && !offB && (k.flags & F_NOGAP) == 0u) {\n"
    "        float2 cm = v.xy;\n"
    "        float3 best = v.xyz, near_ = v.xyz;\n"
    "        float best_z = -1.0f, near_r = 1e30f;\n"
    "        for (int it = 0; it < 5; ++it) {\n"
    "            const float2 q = ((float2(p) + 0.5f) / sc + t * cm) * (sc / scA);\n"
    "            const bool in_ = all(q >= float2(0.0f, 0.0f)) && all(q < float2(k.rszA));\n"
    "            const int2 iq = clamp(int2(q), int2(0, 0), int2(k.rszA) - 1);\n"
    "            const float2 am = mA(iq);\n"
    "            const float ad = rzA(iq);\n"
    "            const float rr = length(am - cm);\n"
    "            if (in_ && rr < near_r) {\n"
    "                near_r = rr;\n"
    "                near_ = float3(cm, ad);\n"
    "            }\n"
    "            if (in_ && rr < max(2.0f, 0.25f * length(cm)) && meters(k, ad) > best_z) {\n"
    "                best_z = meters(k, ad);\n"
    "                best = float3(cm, ad);\n"
    "            }\n"
    "            cm = am;\n"
    "        }\n"
    "        v.xyz = best_z >= 0.0f ? best : near_;\n"
    "    }\n"
    "    const float2 m = v.xy * sc;\n"
    "    const float2 c = float2(p) + 0.5f;\n"
    "    const float2 qA = c + t * m;\n"
    "    const float2 qB = c - (1.0f - t) * m;\n"
    "    const float4 cA = bilinear(k, frameA, qA);\n"
    "    const float4 cB = bilinear(k, frameB, qB);\n"
    "    const float2 lim = float2(k.osz);\n"
    "    const bool inA = all(qA >= float2(0.0f, 0.0f)) && all(qA < lim);\n"
    "    const bool inB = all(qB >= float2(0.0f, 0.0f)) && all(qB < lim);\n"
    "    bool visA = inA;\n"
    "    float softA = 1.0f;\n"
    "    float2 mA_land = float2(1e4f, 1e4f);\n"
    "    const bool visB0 = !hole && inB;\n"
    "    if (visA) {\n"
    "        const int2 ra = clamp(int2(qA / scA), int2(0, 0), int2(k.rszA) - 1);\n"
    "        mA_land = mA(ra);\n"
    "        const float zA = meters(k, rzA(ra)), zP = meters(k, v.z);\n"
    "        const float far_k = (k.flags & F_NOCORE) == 0u ? length(m) / 150.0f : 0.0f;\n"
    "        visA = zA > zP * 0.97f - 0.05f && zA < zP * (1.3f + far_k) + 1.0f;\n"
    "        if (visA && visB0) {\n"
    "            const float lim_m = max(4.0f, 0.6f * length(v.xy));\n"
    "            softA = 1.0f - saturate((length(mA_land - v.xy) - lim_m) / (0.5f * lim_m));\n"
    "        }\n"
    "    }\n"
    "    const float dA0 = rzA(int2(float2(p) / scA));\n"
    "    bool visB = visB0;\n"
    "    if (visA && visB && (k.flags & F_NOFRINGE) == 0u) {\n"
    "        const float zE = meters(k, v.z);\n"
    "        const bool eA = near_edge(k, depthA, k.rszA, int2(qA / scA), zE);\n"
    "        const bool eB = near_edge(k, depthB, k.rsz, int2(qB / sc), zE);\n"
    "        if (eA && !eB)\n"
    "            visA = false;\n"
    "        else if (eB && !eA)\n"
    "            visB = false;\n"
    "    }\n"
    "    const float few = (k.flags & F_NOCORE) == 0u ? 200.0f : 48.0f;\n"
    "    const float fA = saturate(min(min(qA.x, lim.x - qA.x), min(qA.y, lim.y - qA.y)) / few);\n"
    "    const float fB = saturate(min(min(qB.x, lim.x - qB.x), min(qB.y, lim.y - qB.y)) / few);\n"
    "    const float shA = visA ? (1.0f - t) * softA * max(fA, 0.02f) : 0.0f;\n"
    "    const float shB = visB ? t * max(fB, 0.02f) : 0.0f;\n"
    "    const float wNone = inA != inB ? (inA ? 1.0f : 0.0f) : 1.0f - t;\n"
    "    const float wA = (shA + shB) > 0.0f ? shA / (shA + shB) : wNone;\n"
    "    float4 o = cA * wA + cB * (1.0f - wA);\n"
    "    const float4 a0 = fetch(k, frameA, p), b0 = fetch(k, frameB, p);\n"
    "    const float3 dd = apart(k, a0.rgb, b0.rgb);\n"
    "    const float du = max(dd.r, max(dd.g, dd.b));\n"
    "    if ((k.flags & F_NOSHADE) == 0u) {\n"
    "        bool want = false;\n"
    "        float kdis = 1.0f, kedge = 0.0f;\n"
    // VICTORY_FRAMEGEN_RIM: `just`, the newer frame's place is a few pixels from its picture's side, so the older one has
    // all the weight, and the rule for both ended there, a few pixels before the one for a place outside begins.
    "        const bool rim = (k.flags & F_RIM) != 0u, just = rim && wA >= 0.95f;\n"
    "        if (visA && visB && ((wA > 0.05f && wA < 0.95f) || just) && (k.flags & (F_NOCORE | F_NOBOTH)) == 0u) {\n"
    "            const float3 dw3 = apart(k, cA.rgb, cB.rgb);\n"
    "            kdis = saturate((max(dw3.r, max(dw3.g, dw3.b)) - 10.0f) / 10.0f);\n"
    "            if ((k.flags & (F_EDGE | F_EDGE_MORE)) != 0u) {\n"
    "                kdis = 0.0f;\n"
    "                if (length(m) > 2.0f) {\n"
    "                    const float along = apart_about(k, frameA, frameB, qA, qB), still = apart_about(k, frameA, frameB, c, c);\n"
    "                    kedge = (k.flags & F_EDGE_MORE) != 0u\n"
    "                        ? saturate((along - 4.0f) / 4.0f) * saturate((along - still) / (0.2f * along + 1e-6f))\n"
    "                        : saturate((along - 10.0f) / 10.0f) * saturate((0.9f * along - still) / (0.4f * along + 1e-6f));\n"
    "                }\n"
    "            }\n"
    "            if (min(fA, fB) < 1.0f)\n"
    "                kdis = max(kdis, saturate((abs(wA - 0.5f) * 2.0f - 0.1f) / 0.8f));\n"
    "            want = kdis > 0.0f;\n"
    "        } else if (wA <= 0.05f && !hole && inA && inB)\n"
    "            want = length(mA_land) * sc.x < 16.0f;\n"
    "        else if (wA >= 0.95f && (hole || (rim && !inB)) && inA) {\n"
    "            want = !inB;\n"
    "            if (inB) {\n"
    "                const float2 mBq = mB(int2(qB / sc));\n"
    "                want = length(mBq - v.xy) < 0.35f * length(v.xy) + 2.0f;\n"
    "                if (!want && (k.flags & F_NOCORE) == 0u) {\n"
    "                    const float2 u = c - (1.0f - t) * mBq * sc;\n"
    "                    want = !(all(u >= float2(0.0f, 0.0f)) && all(u < lim));\n"
    "                }\n"
    "            }\n"
    "        }\n"
    "        if (want) {\n"
    "            const float3 A0 = lp5(k, frameA, float2(p)), B0 = lp5(k, frameB, float2(p));\n"
    "            const float3 d0 = apart(k, A0, B0);\n"
    "            const float kst = kdis * (1.0f - saturate((max(d0.r, max(d0.g, d0.b)) - 6.0f) / 6.0f));\n"
    "            if (kst > 0.0f && (k.flags & F_NOCORE) == 0u)\n"
    "                o.rgb = mix(o.rgb, a0.rgb * (1.0f - t) + b0.rgb * t, kst);\n"
    "            else if (kst > 0.0f) {\n"
    "                const float3 Aw = lp5(k, frameA, qA), Bw = lp5(k, frameB, qB);\n"
    "                o.rgb = clamp(o.rgb + kst * ((A0 * (1.0f - t) + B0 * t) - (Aw * wA + Bw * (1.0f - wA))), 0.0f, 255.0f);\n"
    "            }\n"
    "        }\n"
    "        if (kedge > 0.0f)\n"
    "            o.rgb = mix(o.rgb, a0.rgb * (1.0f - t) + b0.rgb * t, kedge);\n"
    "    }\n"
    "    if (offB && inA && length(mA_land) * sc.x < 24.0f && length(mA_land - v.xy) > 0.6f * length(v.xy))\n"
    "        o = a0 * (1.0f - t) + b0 * t;\n"
    "    const float z0 = min(meters(k, dA0), meters(k, rzB(r)));\n"
    "    const bool thin = visA && visB && z0 > 15.0f && meters(k, v.z) < z0 * 0.9f;\n"
    "    bool text_here = false;\n"
    "    if (du < 2.5f && length(m) > 2.0f && !thin) {\n"
    "        int ns = 0;\n"
    "        for (int i = 0; i < 4; ++i) {\n"
    "            const int2 n = p + (i == 0 ? int2(2, 0) : i == 1 ? int2(-2, 0) : i == 2 ? int2(0, 2) : int2(0, -2));\n"
    "            const float3 dn = apart(k, fetch(k, frameA, n).rgb, fetch(k, frameB, n).rgb);\n"
    "            ns += max(dn.r, max(dn.g, dn.b)) < 2.5f ? 1 : 0;\n"
    "        }\n"
    "        text_here = ns >= 3;\n"
    "    }\n"
    "    if (text_here)\n"
    "        o = (a0 + b0) * 0.5f;\n"
    "    else if (visA && visB && !thin) {\n"
    "        const float3 dwv = apart(k, cA.rgb, cB.rgb);\n"
    "        const float dw = max(dwv.r, max(dwv.g, dwv.b));\n"
    "        if (du < 0.25f * dw && du < 24.0f && dw > 48.0f)\n"
    "            o = a0 * (1.0f - t) + b0 * t;\n"
    "    }\n"
    "    outImg.write(out_of(k, o.rgb, b0.a), uint2(p));\n"
    "}\n"
    "kernel void mvfg_resolve(uint3 id [[thread_position_in_grid]], constant K &kc [[buffer(0)]],\n"
    "                         const device uint *keys [[buffer(1)]], T frameA [[texture(0)]], T frameB [[texture(1)]],\n"
    "                         T depthB [[texture(2)]], T mvB [[texture(3)]], T depthA [[texture(4)]], T mvA [[texture(5)]],\n"
    "                         T lvl0 [[texture(7)]], texture2d<float, access::write> outImg [[texture(8)]])\n"
    "{\n"
    "    resolve_body(kc, id.xy, keys, frameA, frameB, depthB, mvB, depthA, mvA, lvl0, outImg);\n"
    "}\n"
    "kernel void mvfg_resolve_sdr(uint3 id [[thread_position_in_grid]], constant K &kc [[buffer(0)]],\n"
    "                             const device uint *keys [[buffer(1)]], T frameA [[texture(0)]], T frameB [[texture(1)]],\n"
    "                             T depthB [[texture(2)]], T mvB [[texture(3)]], T depthA [[texture(4)]], T mvA [[texture(5)]],\n"
    "                             T lvl0 [[texture(7)]], texture2d<float, access::write> outImg [[texture(8)]])\n"
    "{\n"
    "    K k = kc;\n"
    "    k.flags = F_DEPTH_INVERTED;\n"
    "    resolve_body(k, id.xy, keys, frameA, frameB, depthB, mvB, depthA, mvA, lvl0, outImg);\n"
    "}\n"
    // The same with the flags of VICTORY_FRAMEGEN_EDGE and _RIM let through: the general one costs an SDR picture 0.4 ms more.
    "kernel void mvfg_resolve_sdr_edge(uint3 id [[thread_position_in_grid]], constant K &kc [[buffer(0)]],\n"
    "                                  const device uint *keys [[buffer(1)]], T frameA [[texture(0)]], T frameB [[texture(1)]],\n"
    "                                  T depthB [[texture(2)]], T mvB [[texture(3)]], T depthA [[texture(4)]], T mvA [[texture(5)]],\n"
    "                                  T lvl0 [[texture(7)]], texture2d<float, access::write> outImg [[texture(8)]])\n"
    "{\n"
    "    K k = kc;\n"
    "    k.flags = F_DEPTH_INVERTED | (kc.flags & (F_EDGE | F_EDGE_MORE | F_RIM));\n"
    "    resolve_body(k, id.xy, keys, frameA, frameB, depthB, mvB, depthA, mvA, lvl0, outImg);\n"
    "}\n";

static id<MTLComputePipelineState> fg_pipe[7];
static atomic_int fg_pipe_state; // 0 not asked for, 1 being built, 2 built, 3 not built
// The passes are built on another thread, asked for at the first present with the generator on (the title is loading
// then): built where the first frame was generated, they held the presenting thread, and with it every submission of
// the title's, for seconds. Until they are there nothing is generated.
static BOOL fg_pipelines(void)
{
    int none = 0;
    if (atomic_compare_exchange_strong(&fg_pipe_state, &none, 1))
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
            NSError *e = nil;
            u64 start = now_ns();
            id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:MVFG_SOURCE] options:nil error:&e];
            static NSString *names[7] = {@"mvfg_prep", @"mvfg_keys", @"mvfg_scatter", @"mvfg_tiled", @"mvfg_resolve_sdr", @"mvfg_resolve", @"mvfg_resolve_sdr_edge"};
            BOOL ok = l != nil;
            for (int i = 0; i < 7 && ok; i++) {
                id<MTLFunction> f = [l newFunctionWithName:names[i]];
                fg_pipe[i] = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
                if (!fg_pipe[i]) ok = NO;
            }
            if (ok) fprintf(stderr, "victory_metal: framegen: mvfg, 7 passes built in %.0f ms on another thread\n", (double)(now_ns() - start) * 1e-6);
            else fprintf(stderr, "victory_metal: framegen: mvfg, its passes did not build (%s); the title's frames are shown as they are\n",
                         e.localizedDescription.UTF8String ?: "?");
            atomic_store(&fg_pipe_state, ok ? 2 : 3);
        });
    return atomic_load(&fg_pipe_state) == 2;
}
// VICTORY_FRAMEGEN_OFF=nogen: the copies are taken and counted, nothing is generated (to tell the two apart).
static int fg_nogen(void) { static int on = -1; if (on < 0) { const char *v = getenv("VICTORY_FRAMEGEN_OFF"); on = v && strstr(v, "nogen") != NULL; } return on; }
static uint32_t fg_switches(void)
{
    static int once; static uint32_t flags;
    if (!once) {
        const char *v = getenv("VICTORY_FRAMEGEN_OFF");
        static const struct { const char *name; uint32_t bit; } all[8] = { {"nogap", 8}, {"noedge", 16}, {"noshade", 32}, {"nocore", 64},
                                                                         {"noboth", 128}, {"mvflip", 256}, {"nofringe", 0x80000000u}, {"nopq", 1024} };
        for (int i = 0; v && i < 8; i++) if (strstr(v, all[i].name)) flags |= all[i].bit;
        if (flags) fprintf(stderr, "victory_metal: framegen: rules off by VICTORY_FRAMEGEN_OFF=%s (flags %#x)\n", v, flags);
        const char *edge = getenv("VICTORY_FRAMEGEN_EDGE");
        if (edge && (strcmp(edge, "1") == 0 || strcmp(edge, "2") == 0)) {
            flags |= edge[0] == '2' ? 4096u : 2048u;
            fprintf(stderr, "victory_metal: framegen: at a shadow's edge what agrees better is taken, the vector or the same place (VICTORY_FRAMEGEN_EDGE=%s)\n", edge);
        } else if (edge && strcmp(edge, "0") != 0) fprintf(stderr, "victory_metal: framegen: VICTORY_FRAMEGEN_EDGE=%s is not 0, 1 or 2: not taken\n", edge);
        const char *rim = getenv("VICTORY_FRAMEGEN_RIM");
        if (rim && strcmp(rim, "1") == 0) {
            flags |= 8192u;
            fprintf(stderr, "victory_metal: framegen: no line where a place is just out of the newer picture (VICTORY_FRAMEGEN_RIM=1)\n");
        } else if (rim && strcmp(rim, "0") != 0) fprintf(stderr, "victory_metal: framegen: VICTORY_FRAMEGEN_RIM=%s is not 0 or 1: not taken\n", rim);
        once = 1;
    }
    return flags;
}
// A texture of ours of this kind; one replaced is held until the GPU is past the command buffers that may name it
// (`retire`), since command buffers of the title's work do not retain. (Before, it was kept for good: with every
// change of the render size the textures of the size before stayed; WinMac's #414, item 2, is of this kind.)
static id<MTLTexture> fg_tex(id<MTLTexture> have, MTLPixelFormat f, NSUInteger w, NSUInteger h, MTLTextureUsage u)
{
    if (have && have.width == w && have.height == h && have.pixelFormat == f && (have.usage & u) == u) return have;
    if (have) { lg_sub(LG_FG, have); retire(have); }
    MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:f width:w height:h mipmapped:NO];
    td.usage = u; td.storageMode = MTLStorageModePrivate;
    lg_mark();
    id<MTLTexture> t = [device newTextureWithDescriptor:td];
    lg_mark();
    lg_add(LG_FG, t);
    return t;
}
static id<MTLBuffer> fg_buf(id<MTLBuffer> have, NSUInteger bytes)
{
    if (have && have.length >= bytes) return have;
    if (have) { lg_sub(LG_FG, have); retire(have); }
    return lg_buffer(LG_FG, bytes, MTLResourceStorageModePrivate);
}
// The copies an upscaling's depth and motion vectors go into (render size w x h); NO, said once, where there are none.
static BOOL fg_capture_fit(id<MTLTexture> depth, id<MTLTexture> motion, uint32_t w, uint32_t h, MTLBlitOption *option)
{
    MTLPixelFormat df = depth.pixelFormat, mf = motion.pixelFormat;
    BOOL depth_ok = df == MTLPixelFormatDepth32Float || df == MTLPixelFormatDepth32Float_Stencil8 || df == MTLPixelFormatR32Float;
    BOOL motion_ok = mf == MTLPixelFormatRG16Float || mf == MTLPixelFormatRG32Float || mf == MTLPixelFormatRGBA16Float;
    if (!depth_ok || !motion_ok || !w || !h || w > depth.width || h > depth.height || w > motion.width || h > motion.height) {
        static atomic_int said;
        if (!atomic_exchange(&said, 1))
            fprintf(stderr, "victory_metal: framegen: no copies for depth %lux%lu format %lu and motion vectors %lux%lu format %lu at render %ux%u; "
                    "no frames are generated\n", (unsigned long)depth.width, (unsigned long)depth.height, (unsigned long)df,
                    (unsigned long)motion.width, (unsigned long)motion.height, (unsigned long)mf, w, h);
        return NO;
    }
    *option = df == MTLPixelFormatDepth32Float_Stencil8 ? MTLBlitOptionDepthFromDepthStencil : MTLBlitOptionNone;
    fg_pdepth = fg_tex(fg_pdepth, MTLPixelFormatR32Float, w, h, MTLTextureUsageShaderRead);
    fg_pmotion = fg_tex(fg_pmotion, mf, w, h, MTLTextureUsageShaderRead);
    fg_pbuf = fg_buf(fg_pbuf, (NSUInteger)w * h * 4);
    return fg_pdepth && fg_pmotion && fg_pbuf;
}
// What the copies just recorded are of (c: K_UPSCALE's constants, 20 dwords).
static void fg_capture_note(const uint32_t *c, id<MTLTexture> depth, id<MTLTexture> motion)
{
    union { uint32_t u; float f; } f[20];
    for (int i = 0; i < 20; i++) f[i].u = c[i];
    struct fg_inputs in = { .valid = 1, .reset = (c[8] & 8) != 0 || fg_context != c[11] || (fg_pin.valid && fg_pin.reset),
                            .rsz = { c[0], c[1] }, .inverted = (c[8] & 2) != 0, .vscale = { f[6].f, f[7].f }, .planes = { f[16].f, f[17].f },
                            .jitter = { f[4].f, f[5].f }, .fov = f[18].f };
    fg_context = c[11];
    static u64 last[6]; static int said;
    u64 now[6] = { c[0], c[1], depth.pixelFormat, motion.pixelFormat, ((u64)c[6] << 32) | c[7], c[8] & 2 };
    if (memcmp(now, last, sizeof now) && said < 8) {
        said++; memcpy(last, now, sizeof now);
        fprintf(stderr, "victory_metal: framegen: inputs: render %ux%u, depth %lux%lu format %lu%s, motion vectors %lux%lu format %lu scale %g %g, "
                "planes %g %g, field of view %g, frame %g ms\n", c[0], c[1], (unsigned long)depth.width, (unsigned long)depth.height, (unsigned long)depth.pixelFormat,
                in.inverted ? " inverted" : "", (unsigned long)motion.width, (unsigned long)motion.height, (unsigned long)motion.pixelFormat,
                (double)f[6].f, (double)f[7].f, (double)f[16].f, (double)f[17].f, (double)f[18].f, (double)f[19].f);
    }
    fg_pin = in;
}
// The generation's command buffer is its own, so its GPU time is the generation's alone.
// The frame being given to the generator (fg_submit, under submit_lock): its copy and what is generated to it. The
// last of them the GPU is done with calls fg_sent_done, on Metal's thread; so does letting go of it (fg_sent_less).
struct fg_sent;
static struct fg_sent *fg_sending;
static void fg_sent_more(struct fg_sent *f);
static void fg_sent_less(struct fg_sent *f, double end);
static void fg_grouped(id<MTLCommandBuffer> commands)
{
    struct fg_sent *f = fg_sending;
    if (!f || !commands) return;
    fg_sent_more(f);
    [commands addCompletedHandler:^(id<MTLCommandBuffer> done) { fg_sent_less(f, done.GPUEndTime); }];
}
static void fg_timed(id<MTLCommandBuffer> commands)
{
    fg_grouped(commands);
    [commands addCompletedHandler:^(id<MTLCommandBuffer> done) {
        if (done.status == MTLCommandBufferStatusCompleted && done.GPUEndTime > done.GPUStartTime) {
            atomic_fetch_add(&fg_gpu_ns, (u64)((done.GPUEndTime - done.GPUStartTime) * 1e9));
            atomic_fetch_add(&fg_gpu_n, 1);
        } else if (done.status == MTLCommandBufferStatusError) {
            static _Atomic u64 said;
            if (atomic_fetch_add(&said, 1) < 4)
                fprintf(stderr, "victory_metal: framegen: its command buffer failed: code %ld, %s\n", (long)done.error.code,
                        done.error.localizedDescription.UTF8String ?: "?");
        }
    }];
}
// Records the frame half-way between slots a (the older) and b into fg_gen[b]; NO where it cannot be.
static uint32_t fg_test_flags; // (tests, under submit_lock: rules off besides VICTORY_FRAMEGEN_OFF's)
static BOOL fg_generate(int a, int b)
{
    id<MTLTexture> pa = fg_ring[a], pb = fg_ring[b];
    const struct fg_inputs *ia = &fg_in[a], *ib = &fg_in[b];
    MTLPixelFormat pf = pb.pixelFormat;
    uint32_t flags = fg_switches() | fg_test_flags | (ib->inverted ? 1u : 0u);
    if (fg_pq[b]) flags |= 512u;
    if (pf == MTLPixelFormatRGBA16Float && !fg_pq[b]) flags |= 2u; // (light: made PQ and back; a picture in PQ is not that)
    else if (pf == MTLPixelFormatRGBA16Float || (pf != MTLPixelFormatRGBA8Unorm && pf != MTLPixelFormatBGRA8Unorm && pf != MTLPixelFormatRGB10A2Unorm)) {
        static atomic_int said;
        if (!atomic_exchange(&said, 1))
            fprintf(stderr, "victory_metal: framegen: no generation for a picture of format %lu%s; the title's frames are shown as they are\n", (unsigned long)pf, fg_pq[b] ? " in PQ" : "");
        return NO;
    }
    if (!fg_pipelines()) return NO;
    MTLTextureUsage rw = MTLTextureUsageShaderRead | MTLTextureUsageShaderWrite;
    fg_gen[b] = fg_tex(fg_gen[b], pf, pb.width, pb.height, rw);
    fg_dil = fg_tex(fg_dil, MTLPixelFormatRGBA16Float, ib->rsz[0], ib->rsz[1], rw);
    fg_lvl = fg_tex(fg_lvl, MTLPixelFormatRGBA16Float, ib->rsz[0], ib->rsz[1], rw);
    fg_keys = fg_buf(fg_keys, (NSUInteger)ib->rsz[0] * ib->rsz[1] * 4);
    if (!fg_gen[b] || !fg_dil || !fg_lvl || !fg_keys) return NO;
    struct fg_k k = { { ib->rsz[0], ib->rsz[1] }, { ia->rsz[0], ia->rsz[1] }, { (uint32_t)pb.width, (uint32_t)pb.height },
                      { ib->vscale[0], ib->vscale[1] }, { ia->vscale[0], ia->vscale[1] }, 0.5f, 0, flags, ib->planes[0], ib->planes[1], 0 };
    id<MTLCommandBuffer> commands = [queue commandBuffer];
    id<MTLComputeCommandEncoder> c = [commands computeCommandEncoder];
    [c waitForFence:fence];
    [c setBytes:&k length:sizeof k atIndex:0];
    [c setBuffer:fg_keys offset:0 atIndex:1];
    [c setTexture:pa atIndex:0]; [c setTexture:pb atIndex:1];
    [c setTexture:fg_depth[b] atIndex:2]; [c setTexture:fg_motion[b] atIndex:3];
    [c setTexture:fg_depth[a] atIndex:4]; [c setTexture:fg_motion[a] atIndex:5];
    [c setTexture:fg_dil atIndex:6]; [c setTexture:fg_lvl atIndex:7]; [c setTexture:fg_gen[b] atIndex:8];
    MTLSize g8 = MTLSizeMake(8, 8, 1), rg = MTLSizeMake((k.rsz[0] + 7) / 8, (k.rsz[1] + 7) / 8, 1);
    MTLBarrierScope all = MTLBarrierScopeTextures | MTLBarrierScopeBuffers;
    for (int i = 0; i < 3; i++) {
        [c setComputePipelineState:fg_pipe[i]];
        [c dispatchThreadgroups:rg threadsPerThreadgroup:g8];
        [c memoryBarrierWithScope:all];
    }
    [c setComputePipelineState:fg_pipe[3]];
    [c dispatchThreadgroups:MTLSizeMake((k.rsz[0] + 63) / 64, (k.rsz[1] + 63) / 64, 1) threadsPerThreadgroup:MTLSizeMake(16, 16, 1)];
    [c memoryBarrierWithScope:all];
    [c setComputePipelineState:fg_pipe[flags == 1u ? 4 : (flags & ~14336u) == 1u ? 6 : 5]];
    [c dispatchThreadgroups:MTLSizeMake((k.osz[0] + 7) / 8, (k.osz[1] + 7) / 8, 1) threadsPerThreadgroup:g8];
    [c updateFence:fence];
    if (rr_frag_level() >= 3) [c updateFence:gfence];
    [c endEncoding];
    fg_timed(commands);
    [commands commit];
    return YES;
}
// VICTORY_FRAMEGEN=metalfx: the frame between slots a and b by MetalFX's frame interpolator (MTLFXFrameInterpolator),
// from the same copies, into fg_gen[b]. With `reset` (a scene cut, a first frame, a frame it was not given: a may be
// -1) it is given b alone and its picture is not for showing: the call only starts its history anew. NO where it
// cannot be. The title's vertical field of view is taken as radians where it is under pi.
// The interpolator is in the SDK since macOS 26's: with an older one (macOS 15 with its own Xcode) the rest of the
// bridge builds, and this says so once.
static id fg_mfx;
static u64 fg_mfx_made[6], fg_mfx_token;
static int fg_mfx_last = -1; // the slot of the frame it was last given
static BOOL fg_interpolate(int a, int b, BOOL reset)
{
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 260000
    if (@available(macOS 26.0, *)) {
        id<MTLTexture> pb = fg_ring[b], pa = a >= 0 && !reset ? fg_ring[a] : pb;
        const struct fg_inputs *ib = &fg_in[b];
        u64 want[6] = { pb.width, pb.height, pb.pixelFormat, ib->rsz[0], ib->rsz[1], fg_motion[b].pixelFormat };
        if (!fg_mfx_made[0] || memcmp(want, fg_mfx_made, sizeof want)) {
            memcpy(fg_mfx_made, want, sizeof want);
            retire(fg_mfx);
            fg_mfx = nil;
            u64 token = ++fg_mfx_token;
            if ([MTLFXFrameInterpolatorDescriptor supportsDevice:device]) {
                MTLFXFrameInterpolatorDescriptor *d = [MTLFXFrameInterpolatorDescriptor new];
                d.colorTextureFormat = pb.pixelFormat;
                d.outputTextureFormat = pb.pixelFormat;
                d.depthTextureFormat = MTLPixelFormatR32Float;
                d.motionTextureFormat = fg_motion[b].pixelFormat;
                d.inputWidth = ib->rsz[0]; d.inputHeight = ib->rsz[1];
                d.outputWidth = pb.width; d.outputHeight = pb.height;
                // Made on another thread (half a second and more), as the passes above are; nothing is generated
                // until it is there, and its history starts with the first frame it is given.
                dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                    if (@available(macOS 26.0, *)) {
                        u64 start = now_ns();
                        id made = [d newFrameInterpolatorWithDevice:device];
                        fprintf(stderr, "victory_metal: framegen: metalfx, interpolator %s for a %lux%lu picture of format %lu from %lux%lu inputs, %.0f ms on another thread\n",
                                made ? "made" : "NOT made", (unsigned long)d.outputWidth, (unsigned long)d.outputHeight, (unsigned long)d.colorTextureFormat,
                                (unsigned long)d.inputWidth, (unsigned long)d.inputHeight, (double)(now_ns() - start) * 1e-6);
                        pthread_mutex_lock(&submit_lock);
                        if (token == fg_mfx_token) fg_mfx = made;
                        pthread_mutex_unlock(&submit_lock);
                    }
                });
            } else
                fprintf(stderr, "victory_metal: framegen: metalfx, frame interpolation is not supported on this device; the title's frames are shown as they are\n");
        }
        id<MTLFXFrameInterpolator> fi = fg_mfx;
        if (!fi) return NO;
        fg_gen[b] = fg_tex(fg_gen[b], pb.pixelFormat, pb.width, pb.height, MTLTextureUsageShaderRead | fi.outputTextureUsage);
        if (!fg_gen[b]) return NO;
        fi.colorTexture = pb;
        fi.prevColorTexture = pa;
        fi.depthTexture = fg_depth[b];
        fi.motionTexture = fg_motion[b];
        fi.outputTexture = fg_gen[b];
        fi.motionVectorScaleX = ib->vscale[0];
        fi.motionVectorScaleY = ib->vscale[1];
        fi.deltaTime = (float)fg_dt;
        fi.nearPlane = fminf(ib->planes[0], ib->planes[1]);
        fi.farPlane = fmaxf(ib->planes[0], ib->planes[1]);
        fi.fieldOfView = ib->fov < 3.1416f ? ib->fov * 57.29578f : ib->fov;
        fi.aspectRatio = (float)pb.width / (float)pb.height;
        fi.jitterOffsetX = ib->jitter[0];
        fi.jitterOffsetY = ib->jitter[1];
        fi.depthReversed = ib->inverted != 0;
        fi.shouldResetHistory = reset;
        fi.fence = fence;
        id<MTLCommandBuffer> commands = [queue commandBuffer];
        [fi encodeToCommandBuffer:commands];
        fg_timed(commands);
        [commands commit];
        return YES;
    }
    static atomic_int said;
    if (!atomic_exchange(&said, 1))
        fprintf(stderr, "victory_metal: framegen: metalfx needs macOS 26; the title's frames are shown as they are\n");
    return NO;
#else
    (void)a; (void)b; (void)reset; (void)fg_mfx; (void)fg_mfx_made; (void)fg_mfx_token;
    static atomic_int said;
    if (!atomic_exchange(&said, 1))
        fprintf(stderr, "victory_metal: framegen: metalfx is not in this bridge: it was built with an SDK older than macOS 26's; the title's frames are shown as they are\n");
    return NO;
#endif
}
// Every 300 frames of the title's: what became of them since the start.
// (Log only.) The frame generator's thread asks the layer for a drawable twice a title's frame, and the layer has
// three (the system's limit; maximumDrawableCount is not set): one is held from here until it is shown, which is the
// GPU's lag (the pass waits for the fence) and the hold of VICTORY_FRAMEGEN_PACE. With no drawable free the call
// waits, and nothing said how long: counted in fg_show, with the waits of FG_DW_LONG_MS (a refresh at 120 Hz) or longer,
// for the "framegen: shown" line.
#define FG_DW_LONG_MS 8
// What fg_show draws of a frame: the title's picture, the frame before it (mixing only), the generated one, the UI over
// them, and the passes that draw them (taken with the frame, not at the showing: another thread's).
struct fg_pics { id<MTLTexture> own, before, made, over; struct present_four of; int slot, before_slot; double dt, dt_pace; /* fg_dt and fg_dt_pace at its present */ };
// VICTORY_FRAMEGEN_READY=1 (off by default). A picture is shown when the GPU is done with it, by a queue of its own.
// Without it the showing pass goes into the title's queue and waits for the fence, so for all the title sent before
// it, the next frame's work too; the drawable is held for that long, the layer has three, and with the GPU far enough
// behind they are not enough for two pictures a frame: the thread waits in nextDrawable, the title's next frame comes
// first and the generated picture is dropped (24 December: 30 pictures a second from 20 frames).
// With it the generator's thread is told of a frame by the GPU's end of its copy and its generated picture
// (fg_sent_done), and only then asks for a drawable; the pass has nothing to wait for: no fence, no submit_lock.
// Nothing orders the two queues, so a slot counts who has yet to read it (fg_use, fg_mu): the frame sent, the thread
// that holds it, each picture not yet drawn. The title's thread writes only to a slot with none (and not the latest,
// which the next generation reads); with none free the frame is left out and counted, and from the eighth in a row on
// the frames are shown the usual way, so that the picture never stands still.
static int fg_ready_on(void)
{
    static int on = -1;
    if (on < 0) { const char *v = getenv("VICTORY_FRAMEGEN_READY"); on = v && strcmp(v, "1") == 0; }
    return on;
}
static struct fg_pics fg_done = { .slot = -1, .before_slot = -1 }, fg_held = { .slot = -1, .before_slot = -1 };
static int fg_done_new; // fg_done was not taken by the thread yet
static u64 fg_done_no, fg_sent_no;
static int fg_use[FG_SLOTS];
static _Atomic u64 fg_n_full, fg_n_lost; // frames left out with no slot free; frames done that a newer one replaced before they were shown
static _Atomic int fg_use_most;
static id<MTLCommandQueue> fg_queue;
static _Atomic int fg_queue_dead;
// One reader more (1) or less (-1) of a frame's slots. Under fg_mu.
static void fg_count(int slot, int before_slot, int by)
{
    if (slot >= 0) fg_use[slot] += by;
    if (before_slot >= 0) fg_use[before_slot] += by;
}
// The slot the next frame is written to; -1 with none free.
static int fg_slot(int l, int p)
{
    int w = 0;
    if (!fg_ready_on()) { while (w == l || w == p) w++; return w; }
    pthread_mutex_lock(&fg_mu);
    while (w < FG_SLOTS && (w == l || fg_use[w])) w++;
    int used = w < FG_SLOTS; // (the one given out now)
    for (int i = 0; i < FG_SLOTS; i++) used += i == l || fg_use[i];
    if (used > atomic_load(&fg_use_most)) atomic_store(&fg_use_most, used); // (one thread asks)
    pthread_mutex_unlock(&fg_mu);
    return w < FG_SLOTS ? w : -1;
}
// The GPU is done with a frame (any thread, perhaps out of order): the newest is the thread's to show.
static void fg_ready(const struct fg_pics *pics, u64 no)
{
    pthread_mutex_lock(&fg_mu);
    if (no > fg_done_no) {
        if (fg_done_new) { fg_count(fg_done.slot, fg_done.before_slot, -1); atomic_fetch_add(&fg_n_lost, 1); }
        fg_done_no = no; fg_done = *pics; fg_done_new = 1;
        fg_seq++;
        pthread_cond_signal(&fg_cv);
    } else fg_count(pics->slot, pics->before_slot, -1);
    pthread_mutex_unlock(&fg_mu);
}
// A frame sent: `left` counts its command buffers the GPU is not done with, and fg_submit itself until it is through.
struct fg_sent { _Atomic int left; _Atomic u64 end_ns; double at; u64 no; struct fg_pics pics; };
static void fg_lagged(u64 ns);
static void fg_sent_done(struct fg_sent *f)
{
    const double end = (double)atomic_load(&f->end_ns) * 1e-9;
    if (end > f->at) fg_lagged((u64)((end - f->at) * 1e9));
    if (fg_ready_on()) fg_ready(&f->pics, f->no);
    f->pics = (struct fg_pics){ .slot = -1, .before_slot = -1 }; // (its textures go)
    free(f);
}
static void fg_sent_more(struct fg_sent *f) { atomic_fetch_add(&f->left, 1); }
static void fg_sent_less(struct fg_sent *f, double end)
{
    const u64 ns = end > 0.0 ? (u64)(end * 1e9) : 0;
    u64 was = atomic_load(&f->end_ns);
    while (ns > was && !atomic_compare_exchange_weak(&f->end_ns, &was, ns)) {}
    if (atomic_fetch_sub(&f->left, 1) == 1) fg_sent_done(f);
}
// (The generator's thread, under fg_mu.) The newest frame done becomes the one it shows.
static void fg_take(void)
{
    if (!fg_done_new) return;
    fg_count(fg_held.slot, fg_held.before_slot, -1);
    fg_held = fg_done;
    fg_done_new = 0;
}
// (Log only, with the switch and without.) From a frame's present to the GPU's end of it, for the "framegen: shown" line.
static _Atomic u64 fg_lag_n, fg_lag_ns, fg_lag_worst;
static _Atomic u64 fg_way_n, fg_way_gpu_ns, fg_way_seen_n[2], fg_way_seen_ns[2]; // (fg_way; the title's own pictures, the made ones)
static void fg_lagged(u64 ns)
{
    atomic_fetch_add(&fg_lag_n, 1); atomic_fetch_add(&fg_lag_ns, ns);
    u64 was = atomic_load(&fg_lag_worst);
    while (ns > was && !atomic_compare_exchange_weak(&fg_lag_worst, &was, ns)) {}
}
static _Atomic u64 fg_dw_n, fg_dw_ns, fg_dw_long, fg_dw_worst;
static void fg_report(void)
{
    u64 real = atomic_load(&fg_n_real), n = atomic_load(&fg_gpu_n);
    if (!real || real % 300) return;
    fprintf(stderr, "victory_metal: framegen: %s, %llu frames of the title's, %llu generated to; none at %llu resets or first frames, %llu without "
            "inputs, %llu shorter than %.0f ms, %llu with the generator not there (being made, refused or off); %llu frames of the title's shown late "
            "(the next came first); generation %.2f ms of GPU each\n",
            fg_mode() == 3 ? "metalfx" : "mvfg", real, atomic_load(&fg_n_gen), atomic_load(&fg_n_reset), atomic_load(&fg_n_noin), atomic_load(&fg_n_fast),
            fg_limit() * 1e3, atomic_load(&fg_n_wait), atomic_load(&fg_n_skipped),
            n ? (double)atomic_load(&fg_gpu_ns) * 1e-6 / (double)n : 0.0);
    os_unfair_lock_lock(&fg_pace_lock);
    double off = fg_off_n ? fg_off_sum / (double)fg_off_n : 0.0, worst = fg_off_worst, pair = fg_off_n ? fg_pair_sum / (double)fg_off_n : 0.0;
    u64 pairs = fg_off_n;
    fg_off_sum = fg_off_worst = fg_pair_sum = 0.0; fg_off_n = 0;
    os_unfair_lock_unlock(&fg_pace_lock);
    fprintf(stderr, "victory_metal: framegen: shown (since the line before): %llu pairs of %.1f ms; the title's frame off the middle of its pair by %.1f ms "
            "on average, %.1f at worst (VICTORY_FRAMEGEN_PACE %.2f)", pairs, pair * 1e3, off * 1e3, worst * 1e3, fg_pace());
    if (fg_pace() > 0.0)
        fprintf(stderr, "; a generated picture held %llu refreshes of %.2f ms (the title's frame taken as %.1f ms), %llu generated ones not shown "
                "since the start (the title's next frame was there first)", fg_hold_steps(fg_dt_pace, fg_refresh(), fg_pace()), fg_refresh() * 1e3,
                fg_dt_pace * 1e3, atomic_load(&fg_n_dropped));
    // The waits for a drawable (fg_show): the layer has three, and the fourth asking waits for one to come back.
    const u64 dw_n = atomic_exchange(&fg_dw_n, 0), dw_ns = atomic_exchange(&fg_dw_ns, 0), dw_long = atomic_exchange(&fg_dw_long, 0), dw_worst = atomic_exchange(&fg_dw_worst, 0);
    fprintf(stderr, "; a drawable asked for %llu times, %.2f ms on average, %.1f at worst, %llu of them %d ms or longer", dw_n,
            dw_n ? (double)dw_ns * 1e-6 / (double)dw_n : 0.0, (double)dw_worst * 1e-6, dw_long, FG_DW_LONG_MS);
    const u64 lag_n = atomic_exchange(&fg_lag_n, 0), lag_ns = atomic_exchange(&fg_lag_ns, 0), lag_worst = atomic_exchange(&fg_lag_worst, 0);
    fprintf(stderr, "; the GPU done with a frame %.1f ms after its present on average, %.1f at worst (VICTORY_FRAMEGEN_READY %d; since the start %llu frames left out with no slot free, %llu done and never taken, %d slots in use at most)",
            lag_n ? (double)lag_ns * 1e-6 / (double)lag_n : 0.0, (double)lag_worst * 1e-6, fg_ready_on(), atomic_load(&fg_n_full), atomic_load(&fg_n_lost), atomic_load(&fg_use_most));
    const u64 way_n = atomic_exchange(&fg_way_n, 0), way_gpu = atomic_exchange(&fg_way_gpu_ns, 0);
    double seen[2];
    for (int k = 0; k < 2; k++) { const u64 ns = atomic_exchange(&fg_way_seen_ns[k], 0), of = atomic_exchange(&fg_way_seen_n[k], 0); seen[k] = of ? (double)ns * 1e-6 / (double)of : 0.0; }
    fprintf(stderr, "; a picture sent is drawn after %.1f ms, and on the display after %.1f (made) and %.1f (the title's own, with its hold)",
            way_n ? (double)way_gpu * 1e-6 / (double)way_n : 0.0, seen[1], seen[0]);
    fprintf(stderr, "\n");
}
// (Log only, both ways.) A picture's way after it is sent: to the GPU's end of its pass, and to the display.
static void fg_way(id<MTLCommandBuffer> commands, id<CAMetalDrawable> drawable, int made)
{
    const double sent = CACurrentMediaTime();
    [commands addCompletedHandler:^(id<MTLCommandBuffer> done) {
        if (done.status != MTLCommandBufferStatusCompleted || done.GPUEndTime <= sent) return;
        atomic_fetch_add(&fg_way_n, 1); atomic_fetch_add(&fg_way_gpu_ns, (u64)((done.GPUEndTime - sent) * 1e9));
    }];
    [drawable addPresentedHandler:^(id<MTLDrawable> shown) {
        if (shown.presentedTime <= sent) return; // never shown
        atomic_fetch_add(&fg_way_seen_n[made], 1); atomic_fetch_add(&fg_way_seen_ns[made], (u64)((shown.presentedTime - sent) * 1e9));
    }];
}
// The picture `p` of a frame (-2 the generated one, -1 its own, otherwise the mix with the frame before), the UI over it.
static void fg_draw(id<MTLRenderCommandEncoder> e, id<MTLTexture> target, const struct fg_pics *x, int p)
{
    // VICTORY_METAL_PRESENT_ONE_PASS=1: the overlay in the picture's own pass (not the mix of two pictures').
    int with_overlay = 0;
    id<MTLTexture> shown = p == -2 ? x->made : p >= 0 ? x->before : x->own;
    [e setRenderPipelineState:p >= 0 ? blend_pipeline : present_pick_of(&x->of, shown, target, x->over && overlay_pipeline, &with_overlay)];
    [e setFragmentTexture:shown atIndex:0];
    if (p >= 0) [e setFragmentTexture:x->own atIndex:1];
    if (with_overlay) [e setFragmentTexture:x->over atIndex:1];
    [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    if (!with_overlay && x->over && overlay_pipeline) {
        [e setRenderPipelineState:overlay_pipeline];
        [e setFragmentTexture:x->over atIndex:0];
        [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    }
}
// One picture to the window: the mix of slots `p` and `l` (p >= 0), the frame generated to slot `l` (p == -2) or slot
// `l`, the UI and the pill over it (with VICTORY_FRAMEGEN_READY, of the frame the thread holds: fg_held). `hold` (s,
// VICTORY_FRAMEGEN_PACE): the least time the picture before it stays.
static void fg_show(int p, int l, double hold)
{
    @autoreleasepool {
        const int ready = fg_ready_on();
        const u64 asked = now_ns();
        id<CAMetalDrawable> drawable = [layer nextDrawable];
        const u64 waited = now_ns() - asked;
        atomic_fetch_add(&fg_dw_n, 1); atomic_fetch_add(&fg_dw_ns, waited);
        if (waited >= (u64)FG_DW_LONG_MS * 1000000ull) atomic_fetch_add(&fg_dw_long, 1);
        if (waited > atomic_load(&fg_dw_worst)) atomic_store(&fg_dw_worst, waited); // (one thread shows)
        if (!drawable) return;
        if (ready && (!fg_queue || atomic_load(&fg_queue_dead))) {
            // (After an error, one every two seconds at most.)
            static u64 made_at;
            if (!made_at || asked - made_at > 2000000000ull) {
                made_at = asked;
                atomic_store(&fg_queue_dead, 0);
                fg_queue = [device newCommandQueue];
            }
            if (!fg_queue) return;
        }
        id<MTLTexture> target = drawable.texture;
        MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
        pass.colorAttachments[0].texture = target;
        pass.colorAttachments[0].storeAction = MTLStoreActionStore;
        pass.colorAttachments[0].loadAction = MTLLoadActionDontCare;
        if (!ready) {
            pthread_mutex_lock(&submit_lock);
            recover_queue_locked();
        }
        id<MTLCommandBuffer> commands = [ready ? fg_queue : queue commandBuffer];
        if (ready && !commands) { atomic_store(&fg_queue_dead, 1); return; } // (before anything is counted)
        // (By the title's own picture, whichever is shown: the made one goes to the very same place.)
        const struct picture_fit fit = present_fit(target, ready ? fg_held.own : fg_ring[l]);
        fit_pass(pass, &fit);
        id<MTLRenderCommandEncoder> e = [commands renderCommandEncoderWithDescriptor:pass];
        if (!ready) [e waitForFence:fence beforeStages:MTLRenderStageFragment];
        fit_draws(e, &fit);
        if (ready) fg_draw(e, target, &fg_held, p);
        else {
            const struct fg_pics x = { fg_ring[l], p >= 0 ? fg_ring[p] : nil, fg_gen[l], fg_ohas[l] ? fg_oring[l] : nil,
                                       present_four_for(fg_pq[l]), l, p, 0.0, 0.0 };
            fg_draw(e, target, &x, p);
        }
        if (fps_overlay_enabled() && fps_hud_pipeline) {
            struct fps_hud_uniform hud;
            fill_fps_hud(&hud, (float)fit.w, (float)fit.h);
            [e setRenderPipelineState:fps_hud_pipeline];
            [e setVertexBytes:&hud length:sizeof(hud) atIndex:0];
            [e setFragmentBytes:&hud length:sizeof(hud) atIndex:0];
            [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6];
        }
        if (!ready) [e updateFence:fence afterStages:MTLRenderStageFragment];
        [e endEncoding];
        pg_watch(drawable, p == -2 ? 1 : p >= 0 ? 2 : 0);
        if (fg_mvfg()) {
            int generated = p == -2;
            [drawable addPresentedHandler:^(id<MTLDrawable> shown) { fg_presented(generated, shown.presentedTime); }];
        }
        if (ready) {
            const int slot = fg_held.slot, before_slot = fg_held.before_slot;
            pthread_mutex_lock(&fg_mu);
            fg_count(slot, before_slot, 1);
            pthread_mutex_unlock(&fg_mu);
            [commands addCompletedHandler:^(id<MTLCommandBuffer> done) {
                pthread_mutex_lock(&fg_mu);
                fg_count(slot, before_slot, -1);
                pthread_mutex_unlock(&fg_mu);
                if (done.status != MTLCommandBufferStatusError) return;
                atomic_store(&fg_queue_dead, 1); // the next picture gets a new queue
                static _Atomic u64 said;
                if (atomic_fetch_add(&said, 1) < 4)
                    fprintf(stderr, "victory_metal: framegen: a picture's command buffer failed: code %ld, %s\n", (long)done.error.code,
                            done.error.localizedDescription.UTF8String ?: "?");
            }];
        }
        fg_way(commands, drawable, p != -1);
        if (hold > 0.0) [commands presentDrawable:drawable afterMinimumDuration:hold];
        else [commands presentDrawable:drawable];
        [commands commit];
        if (!ready) pthread_mutex_unlock(&submit_lock);
    }
}
static void *fg_thread(void *unused)
{
    (void)unused;
    // (The GPU's end of a frame wakes it, with the title's threads on every core.)
    if (fg_ready_on()) pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    u64 seen = 0;
    int behind = 0; // VICTORY_FRAMEGEN_PACE: the frame before was shown late, the next one having come first
    for (;;) {
        pthread_mutex_lock(&fg_mu);
        while (fg_seq == seen) pthread_cond_wait(&fg_cv, &fg_mu);
        seen = fg_seq; int l = fg_latest, p = fg_prevslot, g = fg_latest_gen; double dt = fg_dt, dt_pace = fg_dt_pace;
        if (fg_ready_on()) { fg_take(); dt = fg_held.dt; dt_pace = fg_held.dt_pace; l = 0; p = fg_held.before ? 0 : -1; g = fg_held.made != nil; } // (fg_show looks at fg_held)
        pthread_mutex_unlock(&fg_mu);
        const double pace = fg_mvfg() ? fg_pace() : 0.0;
        // VICTORY_FRAMEGEN_PACE: the picture generated to a frame that came before the pair before it was shown is
        // not shown; the frame is, at once.
        if (behind) { behind = 0; if (g) { atomic_fetch_add(&fg_n_dropped, 1); fg_show(-1, l, 0.0); continue; } }
        // Above about 25 frames a second a mix adds judder, not smoothness. (mvfg: fg_submit decided, and generated.)
        if (fg_mvfg() ? g : (p >= 0 && dt > 0.04)) {
            fg_show(fg_mvfg() ? -2 : p, l, 0.0);
            // Half a frame on screen, unless the next frame is already here.
            struct timespec until; clock_gettime(CLOCK_REALTIME, &until);
            // (VICTORY_FRAMEGEN_READY with a hold: as long as the hold alone. Drawn at once, a frame sent after half its
            // time is at the refresh meant or just past it, by turns; half a refresh sooner it waits there for the hold.)
            const double held = fg_ready_on() && pace > 0.0 ? fg_hold(dt_pace, fg_refresh(), pace) : 0.0;
            u64 ns = (u64)until.tv_nsec + (u64)((held > 0.0 ? held : dt * 0.5) * 1e9);
            until.tv_sec += (time_t)(ns / 1000000000ull); until.tv_nsec = (long)(ns % 1000000000ull);
            pthread_mutex_lock(&fg_mu);
            while (fg_seq == seen && pthread_cond_timedwait(&fg_cv, &fg_mu, &until) == 0) {}
            int newer = fg_seq != seen;
            pthread_mutex_unlock(&fg_mu);
            // The next frame came first. With a generator the title's frame is still shown, at once and late (its
            // slot is not written before the frame after the next), and only then the frame generated to the next.
            if (newer) { if (fg_mvfg()) { atomic_fetch_add(&fg_n_skipped, 1); fg_show(-1, l, 0.0); behind = pace > 0.0; } continue; }
            // VICTORY_FRAMEGEN_PACE: the generated picture stays its refreshes before the frame takes its place.
            fg_show(-1, l, pace > 0.0 ? fg_hold(dt_pace, fg_refresh(), pace) : 0.0);
            continue;
        }
        fg_show(-1, l, 0.0);
    }
    return NULL;
}
static void fg_start(void) { pthread_t th; pthread_create(&th, NULL, fg_thread, NULL); pthread_detach(th); }
// The title's present with VICTORY_FRAMEGEN=1: copy, hand over, return.
// NO: the frame is not taken (no slot free for eight in a row): the caller shows it.
static BOOL fg_submit(struct present_args *a)
{
    static pthread_once_t once = PTHREAD_ONCE_INIT;
    pthread_once(&once, fg_start);
    fg_tick();
    id<MTLTexture> cur = TOBJ(a->texture), ov = a->overlay ? TOBJ(a->overlay) : nil;
    pthread_mutex_lock(&fg_mu);
    int l = fg_latest, p = fg_prevslot;
    pthread_mutex_unlock(&fg_mu);
    const int w = fg_slot(l, p);
    static int full; // (one thread presents)
    if (w >= 0) full = 0;
    else {
        // (Nothing is generated from here to the next frame: its motion is from this one, whose own inputs go too.)
        atomic_fetch_add(&fg_n_full, 1);
        pthread_mutex_lock(&submit_lock);
        memset(&fg_pin, 0, sizeof fg_pin);
        pthread_mutex_unlock(&submit_lock);
        pthread_mutex_lock(&fg_mu);
        fg_latest = fg_prevslot = -1;
        pthread_mutex_unlock(&fg_mu);
        if (++full >= 8) {
            static int said;
            if (!said) {
                said = 1;
                fprintf(stderr, "victory_metal: framegen: no slot free for the eighth frame in a row; the title's frames are shown the usual way until one is\n");
            }
            return NO;
        }
        CGSize sz = layer.drawableSize;
        a->width = (u64)sz.width; a->height = (u64)sz.height;
        a->ok = 1;
        return YES;
    }
    pthread_mutex_lock(&submit_lock);
    fg_ring[w] = fg_fit(fg_ring[w], cur);
    if (ov) fg_oring[w] = fg_fit(fg_oring[w], ov);
    fg_ohas[w] = ov != nil;
    fg_pq[w] = hdr_layer && a->pq;
    static int pq_said; // (under submit_lock)
    if (fg_pq[w] && !pq_said) {
        pq_said = 1;
        fprintf(stderr, "victory_metal: framegen: the picture is the title's HDR10 plane, format %lu\n", (unsigned long)cur.pixelFormat);
    }
    // (A picture of the other kind is no neighbour of this one, of the same size and format too.)
    BOOL fresh = l >= 0 && (fg_pq[l] != fg_pq[w] || fg_ring[l].width != cur.width || fg_ring[l].height != cur.height || fg_ring[l].pixelFormat != cur.pixelFormat);
    int gen = 0;
    struct shot_item shots[5]; int nshots = 0;
    id<MTLCommandBuffer> shot_commands = nil;
    if (fg_mode() == 2) fg_pipelines(); // asked for from the first present on
    if (fg_mvfg()) {
        // The frame's inputs: what its upscaling left since the present before (none: nothing is generated to it).
        id<MTLTexture> td = fg_depth[w], tm = fg_motion[w];
        fg_depth[w] = fg_pdepth; fg_motion[w] = fg_pmotion; fg_pdepth = td; fg_pmotion = tm;
        fg_in[w] = fg_pin;
        memset(&fg_pin, 0, sizeof fg_pin);
    }
    recover_queue_locked();
    id<MTLCommandBuffer> commands = [queue commandBuffer];
    id<MTLBlitCommandEncoder> b = [commands blitCommandEncoder];
    [b waitForFence:fence];
    [b copyFromTexture:cur toTexture:fg_ring[w]];
    if (ov) [b copyFromTexture:ov toTexture:fg_oring[w]];
    [b updateFence:fence];
    if (rr_frag_level() >= 3) [b updateFence:gfence];
    [b endEncoding];
    struct fg_sent *const sent = calloc(1, sizeof *sent);
    atomic_store(&sent->left, 1);
    sent->at = CACurrentMediaTime();
    fg_sending = sent;
    fg_grouped(commands);
    [commands commit];
    if (fg_mvfg()) {
        atomic_fetch_add(&fg_n_real, 1);
        BOOL reset = fg_in[w].reset || l < 0 || fresh || !fg_in[l].valid;
        static int brief; // (one thread presents)
        brief = fg_short(fg_dt, fg_limit(), brief);
        if (!fg_in[w].valid) { atomic_fetch_add(&fg_n_noin, 1); fg_mfx_last = -1; }
        else if (brief) { atomic_fetch_add(&fg_n_fast, 1); fg_mfx_last = -1; }
        else if (fg_nogen()) { atomic_fetch_add(&fg_n_wait, 1); fg_mfx_last = -1; }
        else if (fg_mode() == 3) {
            // MetalFX keeps a history: a frame it was not given the one before of starts it anew, and is not shown.
            reset = reset || fg_mfx_last != l;
            if (!fg_interpolate(l, w, reset)) { fg_mfx_last = -1; atomic_fetch_add(&fg_n_wait, 1); }
            else { fg_mfx_last = w; if (reset) atomic_fetch_add(&fg_n_reset, 1); else { gen = 1; atomic_fetch_add(&fg_n_gen, 1); } }
        }
        else if (reset) atomic_fetch_add(&fg_n_reset, 1);
        else if (fg_generate(l, w)) { gen = 1; atomic_fetch_add(&fg_n_gen, 1); }
        else atomic_fetch_add(&fg_n_wait, 1);
        fg_report();
        // VICTORY_METAL_SHOT with a generator: at <folder>/go the two frames, the one generated between them and the
        // newer one's depth and motion vectors are written (the pass census of the plain present is not taken here).
        if (gen && shot_dir()) {
            char go[1024]; snprintf(go, sizeof go, "%s/go", shot_dir());
            if (access(go, F_OK) == 0) {
                unlink(go);
                id<MTLTexture> ts[5] = { fg_ring[l], fg_gen[w], fg_ring[w], fg_depth[w], fg_motion[w] };
                static const char *tn[5] = { "fg-older", "fg-generated", "fg-newer", "fg-depth", "fg-motion" };
                shot_commands = [queue commandBuffer];
                id<MTLBlitCommandEncoder> sb = [shot_commands blitCommandEncoder];
                [sb waitForFence:fence];
                for (int i = 0; i < 5; i++) { snprintf(shots[nshots].name, 64, "%s", tn[i]); if (shot_copy(sb, ts[i], &shots[nshots])) nshots++; }
                [sb updateFence:fence];
                [sb endEncoding];
                [shot_commands commit];
            }
        }
    }
    fg_sending = NULL;
    const int mix = !fg_mvfg() && l >= 0 && !fresh;
    sent->pics = (struct fg_pics){ fg_ring[w], mix ? fg_ring[l] : nil, gen ? fg_gen[w] : nil, ov ? fg_oring[w] : nil,
                                   present_four_for(fg_pq[w]), w, mix ? l : -1, fg_dt, fg_dt_pace };
    sent->no = ++fg_sent_no;
    pthread_mutex_unlock(&submit_lock);
    if (fg_ready_on()) {
        pthread_mutex_lock(&fg_mu);
        fg_count(w, mix ? l : -1, 1);
        pthread_mutex_unlock(&fg_mu);
    }
    fg_sent_less(sent, 0.0); // (its own hold; the GPU may be through already)
    if (shot_commands) {
        [shot_commands waitUntilCompleted];
        shot_frame = a->frame;
        for (int i = 0; i < nshots; i++) shot_write(&shots[i], "");
        for (int i = 0; i < nshots; i++) { shots[i].tex = nil; shots[i].buf = nil; }
        fprintf(stderr, "victory_metal: shot frame %llu: %d images of the frame generator in %s\n", a->frame, nshots, shot_dir());
    }
    pthread_mutex_lock(&fg_mu);
    fg_prevslot = fresh ? -1 : l; fg_latest = w; fg_latest_gen = gen;
    if (!fg_ready_on()) { fg_seq++; pthread_cond_signal(&fg_cv); }
    pthread_mutex_unlock(&fg_mu);
    CGSize sz = layer.drawableSize;
    a->width = (u64)sz.width; a->height = (u64)sz.height;
    a->ok = 1;
    return YES;
}

static NTSTATUS present(void *p)
{
    fast_cores();
    if (tl_on()) { os_unfair_lock_lock(&tl_lock); tl_setup(); double nowt = tl_now();
        if (tl_phead && !tl_slow && nowt - tl_pres[(tl_phead - 1) % 32] > tl_limit_s && nowt - tl_slow_at > tl_space_s && nowt - tl_last_dump > 2.0) { tl_slow = 1; tl_slow_at = nowt; tl_slow_gap = nowt - tl_pres[(tl_phead - 1) % 32];
            for (unsigned k = 0; k < 3; k++) tl_slow_before[k] = tl_phead > k + 1 ? tl_pres[(tl_phead - 1 - k) % 32] - tl_pres[(tl_phead - 2 - k) % 32] : 0; }
        tl_pres[tl_phead++ % 32] = nowt; os_unfair_lock_unlock(&tl_lock); }
    struct present_args *a = p;
    atomic_fetch_add(&present_no, 1);
    pg_report();
    @autoreleasepool {
        if (!layer) {
            // (A test's present, and only a test's: the title's window has its layer before the first one. It
            // counts for the mesh pull windows and the halves as one shown does, so a present a line there is of
            // both kinds.)
            atomic_fetch_add(&pull_presents, 1);
            pthread_mutex_lock(&submit_lock);
            present_half();
            sm_bare(a->frame);
            pthread_mutex_unlock(&submit_lock);
            return 0;
        }
        u64 start = now_ns();
        if (a->refit) fit_layer();
        if (fg_on() && a->texture && make_present_pipeline(a->pq != 0) && blend_pipeline && fg_submit(a)) {
            a->waited_ns = 0;
            a->cpu_ns = now_ns() - start;
            return 0;
        }
        u64 asked = now_ns();
        id<CAMetalDrawable> drawable = [layer nextDrawable];
        a->waited_ns = now_ns() - asked;
        if (!drawable) {
            a->cpu_ns = now_ns() - start;
            return 0;
        }
        id<MTLTexture> target = drawable.texture;
        MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
        pass.colorAttachments[0].texture = target;
        pass.colorAttachments[0].storeAction = MTLStoreActionStore;
        id<MTLRenderPipelineState> pipeline = a->texture ? make_present_pipeline(a->pq != 0) : nil;
        if (!pipeline && fps_overlay_enabled()) make_present_pipeline(0);
        if (pipeline) {
            pass.colorAttachments[0].loadAction = MTLLoadActionDontCare;
        } else {
            double f = (double)(a->frame % 240) / 240.0;
            pass.colorAttachments[0].loadAction = MTLLoadActionClear;
            pass.colorAttachments[0].clearColor = MTLClearColorMake(0.1 + 0.5 * f, 0.25, 0.6 - 0.5 * f, 1.0);
        }
        const struct picture_fit fit = present_fit(target, pipeline ? TOBJ(a->texture) : nil);
        fit_pass(pass, &fit);
        // Encoded and committed under the submit lock: Metal orders a fence's
        // waits and updates as they are encoded, so a command buffer must
        // be committed in the order its fence waits were encoded, or one
        // waits for an update committed after it and the queue stalls.
        pthread_mutex_lock(&submit_lock);
        recover_queue_locked();
        bpx_have = 0; bpx_have2 = 0; bpx_between = 0; bpx_open = 0; // the pass census: a frame's passes against its own
        atomic_fetch_add(&mq_presents, 1);
        atomic_fetch_add(&pull_presents, 1);
        lg_present_ring();
        atomic_fetch_add(&pa_presents, 1);
        present_half();
        atomic_fetch_add(&bp_presents, 1);
        id<MTLCommandBuffer> commands = [queue commandBuffer];
        // VICTORY_METAL_SHOT: arm on <folder>/go (record the next frame's passes), dump at the present after it.
        struct shot_item shots[40]; int nshots = 0; BOOL shooting = NO;
        if (shot_dir()) {
            int st = atomic_load(&shot_state);
            if (st == 0) {
                char go[1024]; snprintf(go, sizeof go, "%s/go", shot_dir());
                struct stat ask;
                if (stat(go, &ask) == 0) { shot_pair = ask.st_size > 0; unlink(go); os_unfair_lock_lock(&shot_lock); shot_rts = [NSMutableArray new]; os_unfair_lock_unlock(&shot_lock); atomic_store(&shot_state, 1); }
            } else if (st == 1) {
                shooting = YES; shot_frame = a->frame;
                id<MTLBlitCommandEncoder> blit = [commands blitCommandEncoder];
                [blit waitForFence:fence];
                os_unfair_lock_lock(&shot_lock); NSArray<id<MTLTexture>> *rts = [shot_rts copy]; atomic_store(&shot_state, 2); os_unfair_lock_unlock(&shot_lock);
                for (NSUInteger i = 0; i < rts.count && nshots < 36; i++) { snprintf(shots[nshots].name, 64, "rt%02lu", (unsigned long)i); if (shot_copy(blit, rts[i], &shots[nshots])) nshots++; }
                if (a->texture) { snprintf(shots[nshots].name, 64, "plane"); if (shot_copy(blit, TOBJ(a->texture), &shots[nshots])) nshots++; }
                else fprintf(stderr, "victory_metal: shot frame %llu: no plane texture (the window shows the clear colour)\n", a->frame);
                if (a->overlay) { snprintf(shots[nshots].name, 64, "overlay"); if (shot_copy(blit, TOBJ(a->overlay), &shots[nshots])) nshots++; }
                id<MTLTexture> pt = a->texture ? TOBJ(a->texture) : nil, base = pt.parentTexture ?: pt;
                BOOL was_rt = NO; for (id<MTLTexture> r in rts) if (r == pt || (r.parentTexture ?: r) == base) was_rt = YES;
                fprintf(stderr, "victory_metal: shot frame %llu: %lu render targets >= 640 wide this frame; the plane (%p, base %p, %lux%lu, usage %lu) %s one of them\n",
                        a->frame, (unsigned long)rts.count, (__bridge void *)pt, (__bridge void *)base, (unsigned long)pt.width, (unsigned long)pt.height,
                        (unsigned long)pt.usage, was_rt ? "was" : "was NOT");
                [blit endEncoding];
            }
        }
        id<MTLTexture> shown = a->texture ? TOBJ(a->texture) : nil;
        id<MTLRenderCommandEncoder> encoder = [commands renderCommandEncoderWithDescriptor:pass];
        // After every encoder submitted before it, and before the next frame
        // overwrites the presented texture (all untracked).
        [encoder waitForFence:fence beforeStages:MTLRenderStageFragment];
        fit_draws(encoder, &fit);
        if (pipeline) {
            // VICTORY_METAL_PRESENT_ONE_PASS=1: the overlay in the picture's own pass.
            int with_overlay = 0;
            [encoder setRenderPipelineState:present_pick(pipeline, shown, target, a->overlay && overlay_pipeline, &with_overlay)];
            [encoder setFragmentTexture:shown atIndex:0];
            if (with_overlay) [encoder setFragmentTexture:TOBJ(a->overlay) atIndex:1];
            [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            if (!with_overlay && a->overlay && overlay_pipeline) {
                [encoder setRenderPipelineState:overlay_pipeline];
                [encoder setFragmentTexture:TOBJ(a->overlay) atIndex:0];
                [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
            }
        }
        if (fps_overlay_enabled() && fps_hud_pipeline) {
            struct fps_hud_uniform hud;
            fill_fps_hud(&hud, (float)fit.w, (float)fit.h);
            [encoder setRenderPipelineState:fps_hud_pipeline];
            [encoder setVertexBytes:&hud length:sizeof(hud) atIndex:0];
            [encoder setFragmentBytes:&hud length:sizeof(hud) atIndex:0];
            [encoder drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6];
        }
        [encoder updateFence:fence afterStages:MTLRenderStageFragment];
        [encoder endEncoding];
        // (`gap_note`: the call, the drawable, and the commit.)
        const double present_at = (double)start * 1e-9, present_shown = (double)(asked + a->waited_ns) * 1e-9, present_committed = tl_now();
        const u64 sm_of = sm_commit(1, a->frame);
        [commands addCompletedHandler:^(id<MTLCommandBuffer> done) {
            sm_done(sm_of, 1, done);
            // The present's own GPU time, and its place in the busy and idle sums (VICTORY_METAL_CPU_TIMES=1).
            if (done.status == MTLCommandBufferStatusCompleted && done.GPUEndTime > done.GPUStartTime)
                atomic_fetch_add(&present_gpu_ns, (u64)((done.GPUEndTime - done.GPUStartTime) * 1e9));
            if (rs_on()) gap_note(done, 0, 0, present_at, present_shown, present_committed, 0);
            if (hl_on()) {
                const struct hl_sent hl = {.of = HL_PRESENT, .encoded = present_at, .shown = present_shown};
                hl_note(done, &hl, present_committed);
            }
            bp_cb_note(done);
            if (done.status == MTLCommandBufferStatusError) {
                note_revoked(done);
                static _Atomic u64 psaid;
                if (atomic_fetch_add(&psaid, 1) < 4)
                    fprintf(stderr, "victory_metal: present command buffer failed: code %ld, %s\n",
                            (long)done.error.code, done.error.localizedDescription.UTF8String ?: "?");
            }
        }];
        if (shooting) {
            id<MTLBlitCommandEncoder> blit = [commands blitCommandEncoder];
            snprintf(shots[nshots].name, 64, "window"); if (shot_copy(blit, target, &shots[nshots])) nshots++;
            [blit endEncoding];
        }
        pg_watch(drawable, 0);
        [commands presentDrawable:drawable];
        [commands commit];
        pthread_mutex_unlock(&submit_lock);
        static struct shot_item kept[40]; static int nkept; static u64 kept_frame;
        if (shooting && shot_pair) {
            for (nkept = 0; nkept < nshots; nkept++) kept[nkept] = shots[nkept];
            kept_frame = a->frame; shot_pair = 0;
            os_unfair_lock_lock(&shot_lock); shot_rts = [NSMutableArray new]; os_unfair_lock_unlock(&shot_lock);
            atomic_store(&shot_state, 1);
        } else if (shooting) {
            [commands waitUntilCompleted];
            shot_frame = kept_frame;
            for (int i = 0; i < nkept; i++) { shot_write(&kept[i], ""); kept[i].tex = nil; kept[i].buf = nil; }
            nkept = 0;
            shot_frame = a->frame;
            for (int i = 0; i < nshots; i++) shot_write(&shots[i], "");
            for (int i = 0; i < nshots; i++) { shots[i].tex = nil; shots[i].buf = nil; }
            fprintf(stderr, "victory_metal: shot frame %llu: %d images in %s\n", a->frame, nshots, shot_dir());
            atomic_store(&shot_state, 0);
        }
        a->width = target.width;
        a->height = target.height;
        a->cpu_ns = now_ns() - start;
        a->ok = 1;
    }
    return 0;
}

// Diagnostics, off unless VICTORY_METAL_WRAP_CHECK=1: right before Metal wraps a range, the
// bytes in it that are not writable (the GPU's writes there are dropped with no error on an
// M2 Pro, measured: only the protection at wrap time counts), by kind, and the lifts that failed.
static _Atomic u64 wc_protect_failed, wc_wraps, wc_bad, wc_ro, wc_ro_fixed_max, wc_none, wc_hole;
static int wrap_check_on(void) { static int on = -1; if (on < 0) { const char *v = getenv("VICTORY_METAL_WRAP_CHECK"); on = v && strcmp(v, "1") == 0; } return on; }
static void wrap_check(u64 va, u64 len)
{
    mach_vm_address_t cur = va, end = va + len;
    u64 ro = 0, ro_max = 0, none = 0, hole = 0;
    natural_t depth = 0;
    while (cur < end) {
        mach_vm_address_t reg_addr = cur;
        mach_vm_size_t reg_size = 0;
        vm_region_submap_info_data_64_t info;
        mach_msg_type_number_t count = VM_REGION_SUBMAP_INFO_COUNT_64;
        if (mach_vm_region_recurse(mach_task_self(), &reg_addr, &reg_size, &depth, (vm_region_recurse_info_t)&info, &count) != KERN_SUCCESS || reg_size == 0) { hole += end - cur; break; }
        if (info.is_submap) { depth++; continue; }
        if (reg_addr >= end) { hole += end - cur; break; }
        if (reg_addr > cur) { hole += reg_addr - cur; cur = reg_addr; }
        mach_vm_address_t seg_end = reg_addr + reg_size < end ? reg_addr + reg_size : end;
        u64 n = seg_end - cur;
        if (!(info.protection & VM_PROT_READ)) none += n;
        else if (!(info.protection & VM_PROT_WRITE)) { if (info.max_protection & VM_PROT_WRITE) ro += n; else ro_max += n; }
        cur = seg_end;
        depth = 0;
    }
    u64 w = atomic_fetch_add(&wc_wraps, 1) + 1;
    if (ro | ro_max | none | hole) {
        u64 k = atomic_fetch_add(&wc_bad, 1);
        atomic_fetch_add(&wc_ro, ro); atomic_fetch_add(&wc_ro_fixed_max, ro_max); atomic_fetch_add(&wc_none, none); atomic_fetch_add(&wc_hole, hole);
        if (k < 20) fprintf(stderr, "victory_metal: wrap check: [%#llx, +%#llx) not all writable: read-only %llu B (max read-only %llu B), no access %llu B, unmapped %llu B\n",
                            va, len, ro, ro_max, none, hole);
    }
    if ((w & 4095) == 0)
        fprintf(stderr, "victory_metal: wrap check: %llu wraps, %llu not all writable; read-only %llu MiB (max read-only %llu MiB), no access %llu MiB, unmapped %llu MiB; failed lifts %llu\n",
                w, atomic_load(&wc_bad), atomic_load(&wc_ro) >> 20, atomic_load(&wc_ro_fixed_max) >> 20, atomic_load(&wc_none) >> 20, atomic_load(&wc_hole) >> 20, atomic_load(&wc_protect_failed));
}

// VICTORY_METAL_WRITABLE_ALIAS=1 (off by default): Metal maps no-copy memory for the GPU with
// the protection it has when wrapped, and drops GPU writes to pages read-only then with no
// error (an M2 Pro, measured). Lifting the title's own pages (the default path below) races
// with the guards and Wine's write watch, which protect them again (seen: a few wraps a
// thousand left partly read-only) and turns those guards off for the pages it lifts. So the
// range is mapped a second time (mach_vm_remap, copy = FALSE: the same pages both ways), the
// alias made read and write, and Metal wraps the alias; the title's address keeps its
// protection. The alias goes with the buffer (its deallocator), which the PE side releases
// only frames after the GPU's last use. Ported from upstream's victory-d3d12 alias.rs
// (1407de0c, e7f5a3c7). 0 where no alias can be made: the range is wrapped as before.
static int writable_alias_on(void) { static int on = -1; if (on < 0) { const char *v = getenv("VICTORY_METAL_WRITABLE_ALIAS"); on = v && strcmp(v, "1") == 0; } return on; }
static u64 writable_alias(u64 va, u64 len)
{
    static _Atomic u64 failed;
    kern_return_t kr = KERN_INVALID_ARGUMENT;
    mach_vm_address_t at = 0;
    if (!((va | len) & (vm_page_size - 1))) {
        vm_prot_t cur, max;
        kr = mach_vm_remap(mach_task_self(), &at, len, 0, VM_FLAGS_ANYWHERE, mach_task_self(), va, FALSE, &cur, &max, VM_INHERIT_NONE);
        if (kr == KERN_SUCCESS) {
            kr = mach_vm_protect(mach_task_self(), at, len, FALSE, VM_PROT_READ | VM_PROT_WRITE);
            if (kr != KERN_SUCCESS) { mach_vm_deallocate(mach_task_self(), at, len); at = 0; }
        } else {
            at = 0;
        }
    }
    if (!at && atomic_fetch_add(&failed, 1) < 8)
        fprintf(stderr, "victory_metal: no writable alias for [%#llx, +%#llx) (kern_return %d): wrapped as before\n", va, len, kr);
    return at;
}

// 4: wraps PE memory [va, va + len) as a shared, untracked Metal buffer with
// no copy, and makes it resident. Both ends must be page-aligned.
struct wrap_args { u64 va, len, ok, handle, gpu; };
// VICTORY_METAL_CPU_TIMES=1: where a wrap's time goes (lifting the Mach protections, creating the buffer, making it resident).
static _Atomic u64 wrap_split_ns[3];
static NTSTATUS wrap(void *p)
{
    struct wrap_args *a = p;
    // With `ok` 2 on entry (VICTORY_METAL_LAZY_WRAPS): the buffer is made and left out of the residency set until
    // call 27 (`resident`) puts it there, before the first submission whose work reaches it (after winmac's wrap,
    // GPL-3.0, tools/macos/metal-bridge.sh): a page no one wired or touched does not exist.
    const int deferred = a->ok == 2;
    a->ok = 0;
    static int split_on = -1;
    if (split_on < 0) split_on = getenv("VICTORY_METAL_CPU_TIMES") != NULL;
    u64 wt0 = split_on ? now_ns() : 0, wt1 = 0, wt2 = 0;
    @autoreleasepool {
        // Wine implements MEM_WRITE_WATCH by keeping untouched pages at Mach
        // VM_PROT_READ while VirtualQuery reports PAGE_READWRITE (and
        // VirtualProtect(PAGE_READWRITE) leaves VPROT_WRITEWATCH pages
        // VM_PROT_READ). On Apple Silicon, newBufferWithBytesNoCopy maps
        // VM_PROT_READ pages read-only in the GPU MMU, so a GPU write there
        // faults. Lift any writable-max read-only Mach subregions before
        // wrapping so every page receives a read-write GPU mapping.
        // VICTORY_METAL_WRITABLE_ALIAS=1: wrap a read-write alias of the range instead (see writable_alias).
        u64 at = writable_alias_on() ? writable_alias(a->va, a->len) : 0;
        mach_vm_address_t cur = (mach_vm_address_t)a->va;
        mach_vm_address_t end = at ? cur : cur + (mach_vm_address_t)a->len;
        natural_t depth = 0;
        while (cur < end) {
            mach_vm_address_t reg_addr = cur;
            mach_vm_size_t reg_size = 0;
            vm_region_submap_info_data_64_t info;
            mach_msg_type_number_t count = VM_REGION_SUBMAP_INFO_COUNT_64;
            kern_return_t kr = mach_vm_region_recurse(mach_task_self(), &reg_addr, &reg_size, &depth,
                                                      (vm_region_recurse_info_t)&info, &count);
            if (kr != KERN_SUCCESS || reg_size == 0) break;
            if (info.is_submap) {
                depth++;
                continue;
            }
            if (reg_addr >= end) break;
            mach_vm_address_t seg_start = reg_addr > cur ? reg_addr : cur;
            mach_vm_address_t seg_end = reg_addr + reg_size;
            if (seg_end > end) seg_end = end;
            if (seg_end <= cur) break;
            if ((info.protection & VM_PROT_READ) && !(info.protection & VM_PROT_WRITE)
                && (info.max_protection & VM_PROT_WRITE)) {
                if (mach_vm_protect(mach_task_self(), seg_start, seg_end - seg_start, FALSE,
                                    info.protection | VM_PROT_WRITE) != KERN_SUCCESS)
                    atomic_fetch_add(&wc_protect_failed, 1);
            }
            cur = seg_end;
            depth = 0;
        }
        if (wrap_check_on()) wrap_check(at ? at : a->va, a->len);
        if (split_on) wt1 = now_ns();
        lg_mark();
        id<MTLBuffer> b = [device newBufferWithBytesNoCopy:(void *)(uintptr_t)(at ? at : a->va) length:a->len
                                                    options:MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked
                                                deallocator:at ? ^(void *ptr, NSUInteger n) { mach_vm_deallocate(mach_task_self(), (mach_vm_address_t)ptr, n); } : nil];
        if (split_on) wt2 = now_ns();
        lg_mark();
        if (!b && at) mach_vm_deallocate(mach_task_self(), at, a->len);
        if (!b) {
            static _Atomic u64 refused;
            if (atomic_fetch_add(&refused, 1) < 4) say_memory("a refused wrap");
            return 0;
        }
        b.label = @"w";
        atomic_fetch_add(&mem_wrap, (long long)a->len);
        if (!deferred) make_resident(b);
        a->handle = hand_out(b);
        a->gpu = b.gpuAddress;
        a->ok = 1;
        if (split_on) {
            u64 wt3 = now_ns();
            atomic_fetch_add(&wrap_split_ns[0], wt1 - wt0);
            atomic_fetch_add(&wrap_split_ns[1], wt2 - wt1);
            atomic_fetch_add(&wrap_split_ns[2], wt3 - wt2);
        }
    }
    return 0;
}

// 5: releases a handle (any object this library handed out); a buffer or
// texture also leaves the residency set.
static void prune_empty_tex_heaps(void);
static void keep_heaps(NSUInteger out[3]);
struct release_args { u64 handle; };
static void conc_drop(u64 handle);
// VICTORY_METAL_HOLD_RELEASE (on unless 0): command buffers are made without retained references, so a released
// buffer or texture (a wrap of title memory, a texture of a heap) is held (and one not in a heap kept in the residency set) until the GPU has
// finished every command buffer committed up to the next serial after its release, then let go at a
// later submit. Without it, an object leaves at once (or at the next half-second batch) even while a
// command buffer still in flight reads it: a GPU address fault (kIOGPUCommandBufferCallbackErrorPageFault)
// after long play with much memory churn. It was off unless set to 1 until 20 December, and set in the README's
// command only: a profile started without that command let objects go under the GPU. `=0` is that, as it was.
static int hold_release(void) { static int on = -1; if (on < 0) { const char *v = getenv("VICTORY_METAL_HOLD_RELEASE"); on = !(v && strcmp(v, "0") == 0); fprintf(stderr, on ? "victory_metal: released objects held until the GPU is past them (VICTORY_METAL_HOLD_RELEASE, on unless 0)\n" : "victory_metal: VICTORY_METAL_HOLD_RELEASE=0: a released object leaves at once, also under a command buffer in flight\n"); } return on; }
static NSMutableArray *held_objects;     // released objects, oldest first
static NSMutableArray *held_serials;     // NSNumber: the serial each must see completed
static os_unfair_lock held_lock = OS_UNFAIR_LOCK_INIT;
static unsigned long held_count(void)
{
    os_unfair_lock_lock(&held_lock);
    const unsigned long n = held_objects.count;
    os_unfair_lock_unlock(&held_lock);
    return n;
}
static NTSTATUS release_now(void *raw);
// Lets go of held objects the GPU is past; called at submit, outside the submit lock's encoding.
static void release_held_in_pool(void);
static _Atomic int retired_any;
static void release_held(void)
{
    if (!hold_release() && !atomic_load(&retired_any)) return;
    // submit runs on a Wine thread with no autorelease pool of its own: without one, the autoreleased
    // subarray below kept every released object alive for ever (device memory 14.5 -> 19.7 GiB).
    // Freed on a queue of its own, not here: letting go of a wrap unmaps its memory and leaves the residency
    // set, and while moving thousands come due at once, which held submit for 400-550 ms frames.
    static dispatch_queue_t q;
    static _Atomic int queued;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ q = dispatch_queue_create("victory.metal.release_held", DISPATCH_QUEUE_SERIAL); });
    int no = 0;
    if (!atomic_compare_exchange_strong(&queued, &no, 1)) return;
    dispatch_async(q, ^{ atomic_store(&queued, 0); @autoreleasepool { release_held_in_pool(); } });
}
static void release_held_in_pool(void)
{
    u64 done = event.signaledValue;
    NSMutableArray *ready = nil;
    os_unfair_lock_lock(&held_lock);
    NSUInteger n = 0;
    while (n < held_serials.count && [held_serials[n] unsignedLongLongValue] <= done) n++;
    if (n) {
        ready = [[held_objects subarrayWithRange:NSMakeRange(0, n)] mutableCopy];
        [held_objects removeObjectsInRange:NSMakeRange(0, n)];
        [held_serials removeObjectsInRange:NSMakeRange(0, n)];
    }
    os_unfair_lock_unlock(&held_lock);
    // Each handed over at +1, as a handle is, so it is freed inside release_now as before.
    while (ready.count) {
        void *raw;
        @autoreleasepool { raw = (__bridge_retained void *)ready.lastObject; [ready removeLastObject]; }
        release_now(raw);
    }
}
// An object of the bridge's own that is replaced (a scratch buffer grown, an upscaler or a picture of another size)
// while a command buffer may still name it: command buffers of the title's work keep no references (whatever
// VICTORY_METAL_HOLD_RELEASE says), so it is held as a released handle is, until the GPU has finished every command
// buffer committed up to the one being encoded now, and let go then. Before, a scratch buffer went at once (WinMac's
// #414, item 1, is of this kind) and an upscaler or a frame generator's texture never (its item 2). Held in an array
// of its own: release_now takes that for neither a resource nor an allocation and only lets it go, so nothing of the
// residency set or of the memory lines, which count the title's objects, is touched.
static void retire(id object)
{
    if (!object) return;
    os_unfair_lock_lock(&held_lock);
    u64 after = __atomic_load_n(&last_serial, __ATOMIC_ACQUIRE) + 1;
    if (!held_objects) { held_objects = [NSMutableArray new]; held_serials = [NSMutableArray new]; }
    [held_objects addObject:@[object]];
    [held_serials addObject:@(after)];
    os_unfair_lock_unlock(&held_lock);
    atomic_store(&retired_any, 1);
}
// A scratch buffer grows: said each time (they grow a few times a run), with the command buffer being encoded, to set
// beside a "command buffer N failed" line.
static void say_scratch_grown(const char *which, id<MTLBuffer> was, u64 want)
{
    fprintf(stderr, "victory_metal: %s scratch buffer grows from %llu to %llu KiB at %.1f s, present %llu, while command buffer %llu is encoded; "
            "the one before is held until the GPU is past it\n", which, (u64)was.length >> 10, want >> 10, tl_now(),
            (u64)atomic_load(&present_no), __atomic_load_n(&last_serial, __ATOMIC_ACQUIRE) + 1);
}
static NTSTATUS release_handle(void *p)
{
    struct release_args *a = p;
    remap_drop(a->handle);
    conc_drop(a->handle);
    if (hold_release()) {
        @autoreleasepool {
            // Heap-backed resources (textures of the texture and render target heaps, mostly) are held as well: a
            // texture let go while a command buffer in flight still samples it through a heap slot it read before
            // the slot changed is a GPU address fault too (the faults of 9 December were in passes of skinned and
            // textured shadow and G-buffer draws). Their heap space is reused that much later, so the texture heaps
            // may grow (an earlier trial saw about 160 to 590 heaps in 6 minutes, before held objects were freed off
            // the submit path): VICTORY_METAL_HOLD_HEAP=0 lets them go at once as before, to compare the "tex heaps"
            // count of the memory lines.
            static int hold_heap = -1;
            if (hold_heap < 0) { const char *v = getenv("VICTORY_METAL_HOLD_HEAP"); hold_heap = !(v && strcmp(v, "0") == 0); }
            if (!hold_heap) {
                id peek = (__bridge id)(void *)(uintptr_t)a->handle;
                if ([peek conformsToProtocol:@protocol(MTLResource)] && [(id<MTLResource>)peek heap] != nil) {
                    peek = nil;
                    return release_now((void *)(uintptr_t)a->handle);
                }
                peek = nil;
            }
            id object = (__bridge_transfer id)(void *)(uintptr_t)a->handle;
            os_unfair_lock_lock(&held_lock);
            // A command buffer being encoded now commits as last_serial + 1. (Read under the lock, so the serials of
            // the list never go down: the review of f9dd9049.)
            u64 after = __atomic_load_n(&last_serial, __ATOMIC_ACQUIRE) + 1;
            if (!held_objects) { held_objects = [NSMutableArray new]; held_serials = [NSMutableArray new]; }
            [held_objects addObject:object];
            [held_serials addObject:@(after)];
            os_unfair_lock_unlock(&held_lock);
        }
        return 0;
    }
    return release_now((void *)(uintptr_t)a->handle);
}
static NTSTATUS release_now(void *raw)
{
    @autoreleasepool {
        id object = (__bridge_transfer id)raw;
        // Log only: of the live objects no more (hand_out counted it).
        if (object) {
            const int kind = lo_kind(object);
            // (An object let go that was never handed out by hand_out would take a count under 0: said, the first eight.)
            static _Atomic int said;
            if (atomic_fetch_sub_explicit(&lo_v[kind], 1, memory_order_relaxed) <= 0 && atomic_fetch_add(&said, 1) < 8)
                fprintf(stderr, "victory_metal: live objects: one of kind %d let go that was not counted handed out (%s)\n", kind, object_getClassName(object));
        }
        // Heap-backed resources stay resident via their owning MTLHeap and are
        // never added to or removed from the residency set individually.
        int from_heap = [object conformsToProtocol:@protocol(MTLResource)] && [(id<MTLResource>)object heap] != nil;
        // (VICTORY_METAL_ALIAS_SHARE: a placement heap of the render targets' pool goes; its textures went before.)
        if ([object conformsToProtocol:@protocol(MTLHeap)] && ((id<MTLHeap>)object).type == MTLHeapTypePlacement) {
            atomic_fetch_sub(&placed_heaps, 1);
            atomic_fetch_sub(&placed_heap_bytes, (long long)((id<MTLHeap>)object).size);
        }
        // Only make_buffer makes buffers in a heap (the buffer heap pool): one let go, for the "section buffers" line.
        if (from_heap && [object conformsToProtocol:@protocol(MTLBuffer)]) {
            atomic_fetch_add(&sb_gone_n, 1);
            atomic_fetch_add(&sb_gone_b, ((id<MTLBuffer>)object).length);
        }
        // A view of a texture and a texture over a buffer are allocations by their protocol but were never added to the
        // set (only make_texture's own textures, buffers and heaps are): taking one out did nothing to the set, yet
        // marked it changed, and the whole set was committed again (WinMac's #429).
        int view = [object conformsToProtocol:@protocol(MTLTexture)] &&
                   (((id<MTLTexture>)object).parentTexture != nil || ((id<MTLTexture>)object).buffer != nil);
        if (view) atomic_fetch_add(&res_views_out, 1);
        if (!from_heap && !view && [object conformsToProtocol:@protocol(MTLAllocation)]) {
            os_unfair_lock_lock(&residency_lock);
            if (res_batch()) {
                if (!res_pending_remove) res_pending_remove = [NSMutableArray new];
                [res_pending_remove addObject:object];
            } else {
                [residency removeAllocation:object];
                residency_dirty = 1;
            }
            os_unfair_lock_unlock(&residency_lock);
        }
        if (!from_heap) {
            lg_mark();
            if ([object conformsToProtocol:@protocol(MTLBuffer)]) {
                u64 n = ((id<MTLBuffer>)object).length;
                atomic_fetch_sub([((id<MTLBuffer>)object).label isEqualToString:@"w"] ? &mem_wrap : &mem_buf, (long long)n);
            } else if ([object conformsToProtocol:@protocol(MTLTexture)] && ((id<MTLTexture>)object).parentTexture == nil && ((id<MTLTexture>)object).buffer == nil) {
                atomic_fetch_sub(&mem_tex, (long long)((id<MTLTexture>)object).allocatedSize);
            }
        }
        object = nil;
        if (!from_heap) lg_mark();
        if (from_heap) {
            static _Atomic u64 heap_releases = 0;
            static _Atomic u64 last_prune_ns = 0;
            u64 now = now_ns(), last = atomic_load(&last_prune_ns);
            if ((atomic_fetch_add(&heap_releases, 1) & 255) == 255 || now - last > 1000000000ull) {
                atomic_store(&last_prune_ns, now);
                prune_empty_tex_heaps();
            }
        }
    }
    return 0;
}

// The converter's C API (Apple's Metal shader converter), loaded at run time
// from VICTORY_MSC_LIB. The shader's DXIL container carries its root
// signature, which the converter honours.
typedef struct IRCompiler IRCompiler;
typedef struct IRObject IRObject;
typedef struct IRError IRError;
typedef struct IRMetalLibBinary IRMetalLibBinary;
typedef struct IRShaderReflection IRShaderReflection;
static struct {
    IRCompiler *(*CompilerCreate)(void);
    void (*CompilerDestroy)(IRCompiler *);
    IRObject *(*ObjectCreateFromDXIL)(const uint8_t *, size_t, int);
    IRObject *(*CompileAndLink)(IRCompiler *, const char *, const IRObject *, IRError **);
    int (*ObjectStage)(const IRObject *);
    IRMetalLibBinary *(*LibCreate)(void);
    bool (*ObjectLib)(const IRObject *, int, IRMetalLibBinary *);
    size_t (*LibSize)(const IRMetalLibBinary *);
    size_t (*LibBytes)(const IRMetalLibBinary *, uint8_t *);
    void (*LibDestroy)(IRMetalLibBinary *);
    uint32_t (*ErrorCode)(const IRError *);
    void (*ErrorDestroy)(IRError *);
    IRShaderReflection *(*ReflCreate)(void);
    bool (*ObjectRefl)(const IRObject *, int, IRShaderReflection *);
    const char *(*ReflEntry)(const IRShaderReflection *);
    const char *(*ReflJSON)(const IRShaderReflection *);
    void (*ReflReleaseString)(const char *);
    void (*ReflDestroy)(IRShaderReflection *);
    void (*ObjectDestroy)(IRObject *);
    // Geometry emulation; may be missing (then kind 3 pipelines are refused).
    void (*EnableEmulation)(IRCompiler *, bool);
    void (*HasGeometryShader)(IRCompiler *, bool);
    void (*InputTopology)(IRCompiler *, int);
    // Dual-source blending (IRDualSourceBlendingConfiguration); may be missing.
    void (*DualSource)(IRCompiler *, int);
    // The settings D3DMetal makes (`configure`); each may be missing.
    void (*CompatibilityFlags)(IRCompiler *, uint64_t);
    void (*MinimumFamily)(IRCompiler *, int);
    void (*Yield)(IRCompiler *, bool, int, uint16_t, uint16_t);
    void (*GloballyCoherent)(IRCompiler *, bool);
    void (*FP64Emulation)(IRCompiler *, bool);
    void (*FloatToUnorm)(IRCompiler *, bool);
    void (*PayloadReadWA)(IRCompiler *, bool);
    void (*ShaderDetection)(IRCompiler *, bool);
} ir;
static pthread_mutex_t converter_lock = PTHREAD_MUTEX_INITIALIZER;

static int load_converter(char *err, size_t errlen)
{
    pthread_mutex_lock(&converter_lock);
    int ok = ir.CompilerCreate != NULL;
    if (!ok) {
        const char *path = getenv("VICTORY_MSC_LIB");
        void *h = path ? dlopen(path, RTLD_NOW | RTLD_LOCAL) : NULL;
        ok = h != NULL;
        if (!h) snprintf(err, errlen, "dlopen %s: %s", path ? path : "(VICTORY_MSC_LIB unset)", dlerror());
#define SYM(field, name) if (ok && !(*(void **)&ir.field = dlsym(h, name))) { snprintf(err, errlen, "missing %s", name); ok = 0; }
        SYM(CompilerDestroy, "IRCompilerDestroy")
        SYM(ObjectCreateFromDXIL, "IRObjectCreateFromDXIL") SYM(CompileAndLink, "IRCompilerAllocCompileAndLink")
        SYM(ObjectStage, "IRObjectGetMetalIRShaderStage") SYM(LibCreate, "IRMetalLibBinaryCreate")
        SYM(ObjectLib, "IRObjectGetMetalLibBinary") SYM(LibSize, "IRMetalLibGetBytecodeSize")
        SYM(LibBytes, "IRMetalLibGetBytecode") SYM(LibDestroy, "IRMetalLibBinaryDestroy")
        SYM(ErrorCode, "IRErrorGetCode") SYM(ErrorDestroy, "IRErrorDestroy")
        SYM(ReflCreate, "IRShaderReflectionCreate") SYM(ObjectRefl, "IRObjectGetReflection")
        SYM(ReflEntry, "IRShaderReflectionGetEntryPointFunctionName") SYM(ReflDestroy, "IRShaderReflectionDestroy")
        SYM(ReflJSON, "IRShaderReflectionCopyJSONString") SYM(ReflReleaseString, "IRShaderReflectionReleaseString")
        SYM(ObjectDestroy, "IRObjectDestroy")
        if (ok) {
            *(void **)&ir.EnableEmulation = dlsym(h, "IRCompilerEnableGeometryAndTessellationEmulation");
            *(void **)&ir.HasGeometryShader = dlsym(h, "IRCompilerSetHasGeometryShader");
            *(void **)&ir.InputTopology = dlsym(h, "IRCompilerSetInputTopology");
            *(void **)&ir.DualSource = dlsym(h, "IRCompilerSetDualSourceBlendingConfiguration");
            *(void **)&ir.CompatibilityFlags = dlsym(h, "IRCompilerSetCompatibilityFlags");
            *(void **)&ir.MinimumFamily = dlsym(h, "IRCompilerSetMinimumGPUFamily");
            // C++ entries of the converter D3DMetal ships, by their mangled names.
            *(void **)&ir.Yield = dlsym(h, "_Z21IRCompilerEnableYieldP10IRCompilerb17DXIL2AIRYieldModett");
            *(void **)&ir.GloballyCoherent = dlsym(h, "_Z33IRCompilerSupportGloballyCoherentP10IRCompilerb");
            *(void **)&ir.FP64Emulation = dlsym(h, "_Z29IRCompilerEnableFP64EmulationP10IRCompilerb");
            *(void **)&ir.FloatToUnorm = dlsym(h, "_Z27IRCompilerPatchFloatToUnormP10IRCompilerb");
            *(void **)&ir.PayloadReadWA = dlsym(h, "_Z32IRCompilerEnableGOSPayloadReadWAP10IRCompilerb");
            *(void **)&ir.ShaderDetection = dlsym(h, "_Z31IRCompilerEnableShaderDetectionP10IRCompilerb");
        }
        // Last: the other calls test this one to know the table is whole.
        SYM(CompilerCreate, "IRCompilerCreate")
#undef SYM
    }
    pthread_mutex_unlock(&converter_lock);
    return ok;
}

// Part `name` of a DXBC container (its data and size), or NULL where the container cannot be read or has none.
static const uint8_t *dxil_part(u64 dxil, u64 len, const char name[4], uint32_t *size)
{
    if (!dxil || len < 36) return NULL;
    const uint8_t *b = (const uint8_t *)(uintptr_t)dxil;
    if (memcmp(b, "DXBC", 4) != 0) return NULL;
    uint32_t parts = 0;
    memcpy(&parts, b + 28, 4);
    if (parts > 64 || (u64)32 + (u64)parts * 4 > len) return NULL;
    for (uint32_t i = 0; i < parts; i++) {
        uint32_t off = 0, n = 0;
        memcpy(&off, b + 32 + i * 4, 4);
        if ((u64)off + 8 > len) continue;
        memcpy(&n, b + off + 4, 4);
        if ((u64)off + 8 + n > len) continue;
        if (memcmp(b + off, name, 4) == 0) { *size = n; return b + off + 8; }
    }
    return NULL;
}

// The program kind in a DXIL container's program header (the version word's high half): 0 pixel, 1 vertex,
// 2 geometry, 5 compute, 13 mesh, 14 amplification; -1 where it cannot be read.
static int dxil_kind(u64 dxil, u64 len)
{
    uint32_t n = 0, version = 0;
    const uint8_t *p = dxil_part(dxil, len, "DXIL", &n);
    if (!p || n < 4) return -1;
    memcpy(&version, p, 4);
    return (int)(version >> 16);
}

// Whether a DXIL container's feature flags (`SFI0`, bit 0) name doubles; also where they cannot be read, so
// that such a program keeps the converter's FP64 emulation.
static int dxil_has_fp64(u64 dxil, u64 len)
{
    uint32_t n = 0;
    uint64_t features = 0;
    const uint8_t *p = dxil_part(dxil, len, "SFI0", &n);
    if (!p || n < 8) return 1;
    memcpy(&features, p, 8);
    return (features & 1) != 0;
}

// VICTORY_MSC_COMPUTE_UNORM=1 (off by default; B4 of the 17 December bundle), with VICTORY_MSC_STAGE_FLAGS=1: the
// float-to-unorm patch for compute programs too, so that what they write to a UNORM texture is D3D12's (a NaN 0, past 1
// the largest). From macbox-gdk #171 (1cbc567, GPL-3.0). Without the stage flags every program has it.
static int msc_compute_unorm(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_MSC_COMPUTE_UNORM");
        on = v && strcmp(v, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_MSC_COMPUTE_UNORM=1: compute programs keep the float-to-unorm patch\n");
    }
    return on;
}

// Configure the shader converter with bounds checks, loop yield on Apple 9/10,
// globally coherent views, FP64 emulation, and family workarounds for the
// highest GPU family supported by the device (up to Apple 10). `plain`: the
// program is converted by itself (not a half of the geometry emulation).
// `nobounds`: without the bounds checks, whatever the mask says (VICTORY_METAL_NOBOUNDS).
static void configure(IRCompiler *compiler, u64 dxil, u64 len, int plain, int nobounds)
{
    int family = gpu_family;
    int yield = (family == 1009 || family == 1010);
    // Bounds check 1, positions inf to NaN 2, minimum LOD clamp 4, LOD bias 8
    // (below Apple 10), position invariance 16, sample NaN to zero 32 (below
    // Apple 10), D3DMetal's 0x80 and 0x100 (below Apple 10), and 0x600.
    uint64_t flags = msc_compat_flags();
    int fp64 = 1, unorm = 1, payload = 1;
    // VICTORY_MSC_STAGE_FLAGS=1: by the program's stage (see `msc_stage_flags`).
    if (msc_stage_flags()) {
        const int kind = plain ? dxil_kind(dxil, len) : -1;
        if (kind == 5) { flags &= ~(uint64_t)(2 | 8 | 16); unorm = msc_compute_unorm(); payload = 0; }
        else if (kind == 1) { flags &= ~(uint64_t)8; unorm = 0; payload = 0; }
        else if (kind == 0) { flags &= ~(uint64_t)(2 | 16); payload = 0; }
        fp64 = dxil_has_fp64(dxil, len);
        static _Atomic int told;
        if (!atomic_exchange(&told, 1))
            fprintf(stderr, "victory_metal: VICTORY_MSC_STAGE_FLAGS=1: the converter is set up by stage (compute and vertex "
                    "programs without the float-to-unorm patch and the payload read workaround, pixel programs without the "
                    "latter, FP64 emulation only for programs with doubles; first program: kind %d, flags 0x%llx, fp64 %d)\n",
                    kind, (unsigned long long)flags, fp64);
    }
    if (nobounds) flags &= ~(uint64_t)1;
    if (ir.CompatibilityFlags) ir.CompatibilityFlags(compiler, flags);
    if (ir.MinimumFamily) ir.MinimumFamily(compiler, family);
    if (ir.Yield) ir.Yield(compiler, yield, yield ? 3 : 0, yield ? 128 : 0, yield ? 2048 : 0);
    if (ir.GloballyCoherent) ir.GloballyCoherent(compiler, msc_coherent());
    if (ir.FP64Emulation) ir.FP64Emulation(compiler, fp64);
    if (ir.FloatToUnorm) ir.FloatToUnorm(compiler, unorm);
    if (ir.PayloadReadWA) ir.PayloadReadWA(compiler, payload);
    if (ir.ShaderDetection) ir.ShaderDetection(compiler, family >= 1008);
}

// How convert() takes a program: by itself, or as one of the converter's
// geometry emulation: a vertex program feeding a geometry program (its
// object function) or the geometry program (a mesh function).
enum { PLAIN = 0, EMULATED_VERTEX = 1, EMULATED_GEOMETRY = 2 };

// The attribute index the converter gave vertex input `name` (its
// "vertex_inputs" entry's "index"), or -1 if the program reads no such input.
static long vertex_input_index(NSString *json, const char *name)
{
    const char *text = json.UTF8String;
    const char *start = text ? strstr(text, "\"vertex_inputs\":[") : NULL;
    if (!start) return -1;
    const char *end = strchr(start, ']');
    char key[64];
    snprintf(key, sizeof(key), "\"name\":\"%s\"", name);
    const char *at = strstr(start, key);
    if (!at || (end && at > end)) return -1;
    const char *object = at;
    while (object > start && *object != '{') object--;
    const char *index = strstr(object, "\"index\":");
    return index && index < at ? strtol(index + 8, NULL, 10) : -1;
}

// "name":number in a reflection's text, else `otherwise`.
static long number(NSString *json, const char *name, long otherwise)
{
    const char *text = json.UTF8String;
    char key[96];
    snprintf(key, sizeof(key), "\"%s\":", name);
    const char *at = text ? strstr(text, key) : NULL;
    long value;
    return at && sscanf(at + strlen(key), "%ld", &value) == 1 ? value : otherwise;
}

static NSString *ir_cache_key(u64 dxil, u64 len, int mode, int dual, int nobounds)
{
    CC_SHA256_CTX ctx;
    CC_SHA256_Init(&ctx);
    uint32_t hdr[3] = {(uint32_t)mode, (uint32_t)dual, (uint32_t)gpu_family};
    CC_SHA256_Update(&ctx, hdr, sizeof(hdr));
    // VICTORY_METAL_MSC_COHERENT=0 converts differently: its keys differ too. The default adds nothing, so
    // the keys (and files) made before the switch stay the ones read.
    if (!msc_coherent()) {
        static const char probe[] = "msc coherent 0";
        CC_SHA256_Update(&ctx, probe, (CC_LONG)(sizeof probe - 1));
    }
    // VICTORY_METAL_MSC_FLAGS: the mask in the key too; without them, nothing is added.
    if (msc_flags_custom()) {
        static const char probe[] = "msc flags ";
        uint64_t mask = msc_compat_flags();
        CC_SHA256_Update(&ctx, probe, (CC_LONG)(sizeof probe - 1));
        CC_SHA256_Update(&ctx, &mask, (CC_LONG)sizeof mask);
    }
    // VICTORY_MSC_STAGE_FLAGS=1 converts by stage: its keys differ too; without it, nothing is added.
    if (msc_stage_flags()) {
        static const char probe[] = "msc stage flags 1";
        CC_SHA256_Update(&ctx, probe, (CC_LONG)(sizeof probe - 1));
        // And VICTORY_MSC_COMPUTE_UNORM=1, the compute programs alone.
        if (msc_compute_unorm() && mode == PLAIN && dxil_kind(dxil, len) == 5) {
            static const char unorm[] = "msc compute unorm 1";
            CC_SHA256_Update(&ctx, unorm, (CC_LONG)(sizeof unorm - 1));
        }
    }
    // VICTORY_METAL_NOBOUNDS: the same container converted without bounds checks is another program.
    if (nobounds) {
        static const char probe[] = "msc nobounds 1";
        CC_SHA256_Update(&ctx, probe, (CC_LONG)(sizeof probe - 1));
    }
    CC_SHA256_Update(&ctx, (const void *)(uintptr_t)dxil, (CC_LONG)len);
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256_Final(digest, &ctx);
    char hex[CC_SHA256_DIGEST_LENGTH * 2 + 1];
    static const char d[] = "0123456789abcdef";
    for (int i = 0; i < CC_SHA256_DIGEST_LENGTH; i++) {
        hex[i * 2] = d[digest[i] >> 4];
        hex[i * 2 + 1] = d[digest[i] & 15];
    }
    hex[CC_SHA256_DIGEST_LENGTH * 2] = 0;
    return [NSString stringWithUTF8String:hex];
}

static void on_big_stack(void (^body)(void));

// Converts one DXIL container (carrying its root signature) to a Metal
// function; with `json`, the converter's reflection as text. The emulated
// programs are specialized with the vertex program's output size,
// `*vertex_output` (the vertex program sets it). A pixel program for
// dual-source blending (`dual`) writes its second target as the first
// target's second source. `nobounds`: without bounds checks (VICTORY_METAL_NOBOUNDS). Uses an in-memory and on-disk IR cache; only
// cache misses invoke `libmetalirconverter` (on a big stack).
static id<MTLFunction> convert_as(u64 dxil, u64 len, int mode, long *vertex_output, int dual, int nobounds, char *err, size_t errlen, NSString **json)
{
    static const uint32_t IR_MAGIC = 0x564D4952u; // "VMIR"
    NSString *key = ir_cache_key(dxil, len, mode, dual, nobounds);
    id<MTLLibrary> library = nil;
    NSString *entry = nil, *reflected = nil;

    // 1. In-memory IR cache lookup.
    os_unfair_lock_lock(&ir_cache_lock);
    NSArray *cached = ir_cache[key];
    os_unfair_lock_unlock(&ir_cache_lock);
    if (cached) {
        library = cached[0];
        entry = cached[1];
        NSString *r = cached[2];
        reflected = r.length ? r : nil;
    }

    // 2. On-disk IR cache lookup.
    NSString *file_path = (!library && ir_cache_dir) ? [ir_cache_dir stringByAppendingPathComponent:[key stringByAppendingString:@".ir"]] : nil;
    if (!library && file_path) {
        NSData *blob = [NSData dataWithContentsOfFile:file_path];
        if (blob.length >= 16) {
            const uint8_t *p = (const uint8_t *)blob.bytes;
            uint32_t h[4];
            memcpy(h, p, 16);
            if (h[0] == IR_MAGIC && (size_t)16 + h[1] + h[2] + h[3] == blob.length && h[1] > 0 && h[3] > 0) {
                NSString *e_str = [[NSString alloc] initWithBytes:p + 16 length:h[1] encoding:NSUTF8StringEncoding];
                NSString *j_str = h[2] ? [[NSString alloc] initWithBytes:p + 16 + h[1] length:h[2] encoding:NSUTF8StringEncoding] : nil;
                dispatch_data_t data = dispatch_data_create(p + 16 + h[1] + h[2], h[3], NULL, DISPATCH_DATA_DESTRUCTOR_DEFAULT);
                NSError *lib_err = nil;
                id<MTLLibrary> lib = [device newLibraryWithData:data error:&lib_err];
                if (lib && e_str) {
                    library = lib;
                    entry = e_str;
                    reflected = j_str;
                    os_unfair_lock_lock(&ir_cache_lock);
                    ir_cache[key] = @[library, entry, reflected ?: @""];
                    os_unfair_lock_unlock(&ir_cache_lock);
                }
            }
        }
    }

    // 3. Cache miss: run Apple's DXIL-to-Metal-IR converter.
    if (!library) {
        if (!load_converter(err, errlen)) return nil;
        IRCompiler *compiler = ir.CompilerCreate();
        configure(compiler, dxil, len, mode == PLAIN, nobounds);
        if (dual) {
            if (!ir.DualSource) {
                snprintf(err, errlen, "this converter has no dual-source blending");
                ir.CompilerDestroy(compiler);
                return nil;
            }
            // IRDualSourceBlendingConfigurationForceEnabled.
            ir.DualSource(compiler, 1);
        }
        if (mode != PLAIN) {
            if (!ir.EnableEmulation || !ir.HasGeometryShader || !ir.InputTopology) {
                snprintf(err, errlen, "this converter has no geometry emulation");
                ir.CompilerDestroy(compiler);
                return nil;
            }
            ir.EnableEmulation(compiler, true);
            if (mode == EMULATED_VERTEX) {
                ir.HasGeometryShader(compiler, true);
                // Triangles: the only input the recorder feeds a geometry program.
                ir.InputTopology(compiler, 3);
            }
        }
        IRObject *in = ir.ObjectCreateFromDXIL((const uint8_t *)(uintptr_t)dxil, len, 0);
        __block IRError *e = NULL;
        __block IRObject *out = NULL;
        if (in) {
            on_big_stack(^{
                out = ir.CompileAndLink(compiler, NULL, in, &e);
            });
        }
        if (!out) {
            snprintf(err, errlen, "the converter refused it (error %u)", e ? ir.ErrorCode(e) : 0);
            if (e) ir.ErrorDestroy(e);
            if (in) ir.ObjectDestroy(in);
            ir.CompilerDestroy(compiler);
            return nil;
        }
        int stage = ir.ObjectStage(out);
        IRMetalLibBinary *lib = ir.LibCreate();
        NSMutableData *bytes = nil;
        if (ir.ObjectLib(out, stage, lib)) {
            bytes = [NSMutableData dataWithLength:ir.LibSize(lib)];
            ir.LibBytes(lib, bytes.mutableBytes);
        }
        entry = @"main";
        IRShaderReflection *r = ir.ReflCreate();
        if (ir.ObjectRefl(out, stage, r)) {
            if (ir.ReflEntry(r)) entry = [NSString stringWithUTF8String:ir.ReflEntry(r)];
            // Always capture reflection JSON so cache hits serve any caller needing it.
            const char *text = ir.ReflJSON(r);
            if (text) {
                reflected = [NSString stringWithUTF8String:text];
                ir.ReflReleaseString(text);
            }
        }
        ir.ReflDestroy(r);
        ir.LibDestroy(lib);
        ir.ObjectDestroy(out);
        ir.ObjectDestroy(in);
        ir.CompilerDestroy(compiler);
        if (!bytes) {
            snprintf(err, errlen, "no metallib for stage %d", stage);
            return nil;
        }
        NSError *lib_err = nil;
        dispatch_data_t data = dispatch_data_create(bytes.bytes, bytes.length, NULL, DISPATCH_DATA_DESTRUCTOR_DEFAULT);
        library = [device newLibraryWithData:data error:&lib_err];
        if (!library) {
            snprintf(err, errlen, "newLibraryWithData: %s", lib_err.localizedDescription.UTF8String ?: "?");
            return nil;
        }
        os_unfair_lock_lock(&ir_cache_lock);
        ir_cache[key] = @[library, entry, reflected ?: @""];
        os_unfair_lock_unlock(&ir_cache_lock);
        if (file_path) {
            NSData *e_data = [entry dataUsingEncoding:NSUTF8StringEncoding];
            NSData *j_data = reflected ? [reflected dataUsingEncoding:NSUTF8StringEncoding] : [NSData data];
            uint32_t h[4] = {IR_MAGIC, (uint32_t)e_data.length, (uint32_t)j_data.length, (uint32_t)bytes.length};
            NSMutableData *out_blob = [NSMutableData dataWithCapacity:16 + e_data.length + j_data.length + bytes.length];
            [out_blob appendBytes:h length:16];
            [out_blob appendData:e_data];
            [out_blob appendData:j_data];
            [out_blob appendData:bytes];
            NSString *tmp = [NSString stringWithFormat:@"%@.tmp.%d.%llu", file_path, (int)getpid(), (u64)(uintptr_t)pthread_self()];
            if ([out_blob writeToFile:tmp atomically:NO]) {
                rename(tmp.UTF8String, file_path.UTF8String);
            } else {
                unlink(tmp.UTF8String);
            }
        }
    }

    if (json) *json = reflected;
    NSError *error = nil;
    if (mode == PLAIN) {
        id<MTLFunction> function = [library newFunctionWithName:entry];
        if (!function) snprintf(err, errlen, "no function: %s", error.localizedDescription.UTF8String ?: "");
        return function;
    }
    if (mode == EMULATED_VERTEX) {
        *vertex_output = number(reflected, "vertex_output_size_in_bytes", 0);
        entry = [entry stringByAppendingString:@".dxil_irconverter_object_shader"];
    }
    MTLFunctionConstantValues *constants = [MTLFunctionConstantValues new];
    bool tessellation = false;
    int size = (int)*vertex_output;
    [constants setConstantValue:&tessellation type:MTLDataTypeBool withName:@"tessellationEnabled"];
    [constants setConstantValue:&size type:MTLDataTypeInt withName:@"vertex_shader_output_size_fc"];
    id<MTLFunction> function = [library newFunctionWithName:entry constantValues:constants error:&error];
    if (!function) snprintf(err, errlen, "no %s: %s", entry.UTF8String, error.localizedDescription.UTF8String ?: "");
    return function;
}

static id<MTLFunction> convert(u64 dxil, u64 len, int nobounds, char *err, size_t errlen, NSString **json)
{
    return convert_as(dxil, len, PLAIN, NULL, 0, nobounds, err, errlen, json);
}

// "name":[x,y,z] in a reflection's text, into `out`.
static void three(NSString *json, const char *name, u64 *out)
{
    const char *text = json.UTF8String;
    char key[64];
    snprintf(key, sizeof(key), "\"%s\":[", name);
    const char *at = text ? strstr(text, key) : NULL;
    unsigned x = 0, y = 0, z = 0;
    if (at && sscanf(at + strlen(key), "%u,%u,%u", &x, &y, &z) == 3) {
        out[0] = x;
        out[1] = y;
        out[2] = z;
    }
}

// Runs `body` on a thread with a 16 MiB stack (the converter recurses
// deeply; the unix-call stack is 1 MiB).
static void *run_block(void *p)
{
    void (^body)(void) = (__bridge void (^)(void))p;
    body();
    return NULL;
}
static void on_big_stack(void (^body)(void))
{
    pthread_attr_t attr;
    pthread_t thread;
    pthread_attr_init(&attr);
    pthread_attr_setstacksize(&attr, 16 << 20);
    if (pthread_create(&thread, &attr, run_block, (__bridge void *)body) == 0) pthread_join(thread, NULL);
}

// 6: a compute pipeline from a DXIL container that carries its root
// signature; `threads` is its thread-group size.
struct pipeline_args { u64 kind, dxil, len, ok, handle, threads_x, threads_y, threads_z, convert_us, build_us; char err[256]; };
static int use_binary_archive(void);
// A render or mesh pipeline with no fragment stage (depth only) is neither looked up in the archive nor added:
// added, it fails the archive's next save ("expecting 'fragment' stage in pipeline no. ...", 15 December).
static int arc_with(id<MTLFunction> fragment)
{
    if (!use_binary_archive()) return 0;
    if (!fragment) atomic_fetch_add(&arc_n[6], 1);
    return fragment != nil;
}
static int use_binary_archive(void)
{
    static int on = -1;
    if (on < 0) on = !getenv("MTL_SHADER_VALIDATION");
    return on && binary_archive != nil;
}

// VICTORY_METAL_CONCURRENT_PIPES=<fnv,fnv,...> (the FNV-1a hashes `VICTORY_METAL_GPU_TIMES=1` logs for each
// compute pipeline): runs of dispatches of these pipelines go to a concurrent encoder instead of the serial one
// (their dispatches may overlap; the title's own barriers still apply, and the encoders stay ordered by fences).
// Only for pipelines whose dispatches write independent cells; off by default.
// A released handle's address is reused by later objects, so release drops it from the list.
static u64 conc_handles[64];
static int conc_n;
static os_unfair_lock conc_lock = OS_UNFAIR_LOCK_INIT;
static int conc_pipe(u64 handle)
{
    int found = 0;
    os_unfair_lock_lock(&conc_lock);
    for (int i = 0; i < conc_n; i++) if (conc_handles[i] == handle) found = 1;
    os_unfair_lock_unlock(&conc_lock);
    return found;
}
// VICTORY_METAL_SPLIT_FNV=<fnv,fnv,...> with VICTORY_METAL_GPU_TIMES=1: a compute encoder whose first dispatch
// runs one of these pipelines is ended after it, and so is every compute encoder after it up to the next render
// pass or blit encoder (a chain, at most SW_MAX encoders): each dispatch gets timestamps of its own, where the
// timing sums an encoder by its first pipeline, and the chain's encoders are summed by place every 5 s. Each
// extra encoder waits on the fence, so the chain runs a little slower; a probe, off by default. Under conc_lock.
#define SW_MAX 512
static u64 split_handles[64];
static int split_n;
static int split_pipe(u64 handle)
{
    int found = 0;
    os_unfair_lock_lock(&conc_lock);
    for (int i = 0; i < split_n; i++) if (split_handles[i] == handle) found = 1;
    os_unfair_lock_unlock(&conc_lock);
    return found;
}
static void nb_drop(u64 handle);
// VICTORY_METAL_BARRIER_RUNS=1 (off by default; log only; the plan for concurrent passes 1a): how the title's compute
// dispatches lie between the barriers of their compute encoders. A concurrent encoder may run the dispatches
// between two barriers at once; a barrier after each makes them take turns. Every 5 s: the runs of dispatches
// between two barriers (any: the title's, the group clamp's, other ones of ours; an encoder's start and end close a
// run too), by their length, as runs and dispatches a present; and the barriers by sender. And for each program of
// VICTORY_METAL_BARRIER_RUNS_OF=<hashes> (the title's; victory-gpu tells each pipeline when it is made,
// `make_pipeline` kind 0x700), over the compute encoders whose first dispatch is its: an encoder's dispatches, direct
// and from a buffer, the title's barriers, the group clamp's, and the longest run without a barrier. Counted as
// encoded, under the submit lock; nothing encoded changes.
static int barrier_runs(void)
{
    static int on = -1;
    if (on < 0) {
        const char *e = getenv("VICTORY_METAL_BARRIER_RUNS");
        on = e && strcmp(e, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_BARRIER_RUNS=1: the title's compute dispatches between barriers are counted (log only)\n");
    }
    return on;
}
enum { BR_BUCKETS = 6, BR_OF_MAX = 16 };
static const char *const br_bucket_name[BR_BUCKETS] = {"1", "2", "3-4", "5-8", "9-16", "17+"};
static os_unfair_lock br_lock = OS_UNFAIR_LOCK_INIT;
static u64 br_runs[BR_BUCKETS], br_run_dispatches[BR_BUCKETS], br_bars[3], br_said_ns;
// The title's barriers sent, by the class of the call they are of (victory-gpu `barrier_classes`, in the barrier's
// word, bits 40 to 42: 0 of no call with groups, 1 empty, 2 reader to writer, 3 writer to reader, 4 both unordered,
// 5 general), and the runs as they would be were the empty ones not sent: all the title's groups allow to be
// dropped without knowing the programs (the plan for concurrent passes, 7). Counted only: every barrier is sent as before.
// (Those runs are the least such a switch would give: the group clamp would no longer stop at an empty barrier
// either, as with VICTORY_METAL_BARRIER_FREE, which this count does not follow.)
enum { BR_CLASSES = 6 };
static const char *const br_class_name[BR_CLASSES] = {"of no groups", "empty", "reader to writer", "writer to reader", "both unordered", "general"};
static u64 br_by_class[BR_CLASSES], br_runs2[BR_BUCKETS], br_run_dispatches2[BR_BUCKETS];
static int br_game_class; // of the title's barrier being encoded (under the submit lock)
// Compute encoders opened, and those opened right after another compute encoder of the command buffer: nothing
// lies between the two but the wait for the fence the first updates, which makes them take turns as a barrier
// does (conc.m: two kernels an encoder each 1.00 ms without a fence, 2.04 with).
static u64 br_encoders, br_after_compute;
static _Atomic u64 br_presents;
static struct { u64 handle, title, encoders, direct, indirect, game, clamp, longest_sum, longest_most, by_class[BR_CLASSES], longest2_sum, longest2_most; } br_of[BR_OF_MAX];
static int br_of_n;
// The runs of one dispatch (series 5; the plan of 18 December): which programs run alone between two of the
// points that end a run, and what those are on each side: a barrier of the title's (by the class of its call), one
// of the group clamp's, another of ours, the encoder's edge. By the first pipeline's handle (the stream's; a
// program's second pipelines run in its place), 256 of them, the rest counted together; under br_lock, emptied by
// the line. `br_last_pipe` and `br_last_indirect`: the last dispatch of the open run; `br_left`: what ended the run
// before it (BR_EDGE at an encoder's start), and `br_left_class` the title's barrier's class there.
enum { BR_TITLE, BR_CLAMP, BR_OURS, BR_EDGE, BR_ENDS };
enum { BR_ONE_MAX = 256 };
static struct { u64 pipe, n, direct, indirect, left[BR_ENDS], right[BR_ENDS]; } br_one[BR_ONE_MAX];
static u64 br_one_others, br_one_all, br_one_titles, br_one_clamp, br_one_edge, br_one_class[2][BR_CLASSES];
static u64 br_last_pipe;
static int br_last_indirect, br_left = BR_EDGE, br_left_class;
// A run of one dispatch ended by `right` (with the title's barrier's class `right_class`).
static void br_one_note(int right, int right_class)
{
    uint32_t k = (uint32_t)((br_last_pipe >> 4) * 0x9E3779B97F4A7C15ull >> 56);
    int at = -1;
    for (int i = 0; i < BR_ONE_MAX; i++, k = (k + 1) % BR_ONE_MAX) {
        if (br_one[k].pipe == br_last_pipe || !br_one[k].pipe) { at = (int)k; break; }
    }
    br_one_all++;
    br_one_titles += br_left == BR_TITLE && right == BR_TITLE;
    br_one_clamp += br_left == BR_CLAMP || right == BR_CLAMP;
    br_one_edge += br_left == BR_EDGE || right == BR_EDGE;
    if (br_left == BR_TITLE) br_one_class[0][br_left_class]++;
    if (right == BR_TITLE) br_one_class[1][right_class]++;
    if (at < 0) { br_one_others++; return; }
    br_one[at].pipe = br_last_pipe;
    br_one[at].n++;
    if (br_last_indirect) br_one[at].indirect++; else br_one[at].direct++;
    br_one[at].left[br_left]++;
    br_one[at].right[right]++;
}
// The open compute encoder (under the submit lock): the dispatches since its last barrier, and its own counts.
static u64 br_run, br_run2;
static struct { int seen, of; u64 direct, indirect, game, clamp, longest, by_class[BR_CLASSES], longest2; } br_enc;
static void br_watch(u64 handle, u64 title)
{
    os_unfair_lock_lock(&br_lock);
    if (br_of_n < BR_OF_MAX) { br_of[br_of_n].handle = handle; br_of[br_of_n].title = title; br_of_n++; }
    os_unfair_lock_unlock(&br_lock);
}
// The open run ends at `end` (BR_*; `end_class` the class of a title's barrier there), which is what begins the next.
static void br_close_run(int end, int end_class)
{
    const int left = br_left, left_class = br_left_class;
    br_left = end; br_left_class = end_class;
    if (!br_run) return;
    const int b = br_run <= 1 ? 0 : br_run == 2 ? 1 : br_run <= 4 ? 2 : br_run <= 8 ? 3 : br_run <= 16 ? 4 : 5;
    os_unfair_lock_lock(&br_lock);
    br_runs[b]++; br_run_dispatches[b] += br_run;
    if (br_run == 1) {
        const int now_left = br_left, now_class = br_left_class;
        br_left = left; br_left_class = left_class;
        br_one_note(end, end_class);
        br_left = now_left; br_left_class = now_class;
    }
    os_unfair_lock_unlock(&br_lock);
    if (br_run > br_enc.longest) br_enc.longest = br_run;
    br_run = 0;
}
// The same for the runs without the empty barriers.
static void br_close_run2(void)
{
    if (!br_run2) return;
    const int b = br_run2 <= 1 ? 0 : br_run2 == 2 ? 1 : br_run2 <= 4 ? 2 : br_run2 <= 8 ? 3 : br_run2 <= 16 ? 4 : 5;
    os_unfair_lock_lock(&br_lock);
    br_runs2[b]++; br_run_dispatches2[b] += br_run2;
    os_unfair_lock_unlock(&br_lock);
    if (br_run2 > br_enc.longest2) br_enc.longest2 = br_run2;
    br_run2 = 0;
}
// Our own barriers by what they are for (the third of the senders, told apart: `br_barrier`'s `who` from 2), and
// where they stand among the title's dispatches: the barriers with none of those between them are one place. With the
// title's barrier or the encoder's edge at that place ours part nothing of the title's that is not parted without
// them; with the group clamp's, the same but for that one; else ours alone part the dispatches before from those
// after. (Dispatches of ours are not looked at: a barrier beside the title's may still order one of ours.) Under the
// submit lock till a place is settled, the sums under br_lock.
enum { BR_BY_COPY_BEFORE = 2, BR_BY_COPY_TITLES, BR_BY_COPY_MEET, BR_BY_COPY_AFTER, BR_BY_PREP_BEFORE, BR_BY_PREP_IN, BR_BY_RECTS, BR_BY_PULL,
       BR_BY_DEPTH, BR_BY_CLEAR_BEFORE, BR_BY_CLEAR_AFTER, BR_BY_AMBIENT, BR_BY_UPSCALE, BR_BY_CHECK, BR_BY_END };
enum { BR_CAUSES = BR_BY_END - 2 };
static const char *const br_cause_name[BR_CAUSES] = {"before copies", "the title's own between copies", "between copies that meet", "after copies",
    "before a pass's prep", "inside a prep", "rectangles' prep", "a prep to the pulled kernels", "depth twins", "before a clear", "after a clear",
    "ambient passes", "the upscaler", "the clamp's check"};
static u64 br_own[BR_CAUSES][4], br_own_places; // [all, at the title's or an edge, at the clamp's, alone]; the places of ours alone
static uint32_t br_place_own[BR_CAUSES], br_place_n;
static int br_place_ends; // bit 0 the title's barrier or an encoder's edge, bit 1 the group clamp's
static void br_place_settle(void)
{
    if (br_place_n) {
        const int where = br_place_ends & 1 ? 1 : br_place_ends & 2 ? 2 : 3;
        os_unfair_lock_lock(&br_lock);
        for (int c = 0; c < BR_CAUSES; c++) { br_own[c][0] += br_place_own[c]; br_own[c][where] += br_place_own[c]; }
        br_own_places += where == 3;
        os_unfair_lock_unlock(&br_lock);
        memset(br_place_own, 0, sizeof br_place_own);
    }
    br_place_n = 0; br_place_ends = 0;
}
static void br_begin_encoder(int after_compute)
{
    if (!barrier_runs()) return;
    br_left = BR_EDGE; br_left_class = 0;
    br_place_ends = 1;
    os_unfair_lock_lock(&br_lock);
    br_encoders++; br_after_compute += after_compute != 0;
    os_unfair_lock_unlock(&br_lock);
}
// A dispatch of the title's with pipeline `pipe`, from a buffer or not.
static void br_dispatch(u64 pipe, int indirect)
{
    if (!barrier_runs()) return;
    br_place_settle();
    if (!br_enc.seen) {
        br_enc.seen = 1; br_enc.of = -1;
        os_unfair_lock_lock(&br_lock);
        // (A program's second pipeline has another handle: by the first's, which the stream names.)
        for (int i = 0; i < br_of_n; i++) if (br_of[i].handle == pipe) br_enc.of = i;
        os_unfair_lock_unlock(&br_lock);
    }
    br_run++; br_run2++;
    if (indirect) br_enc.indirect++; else br_enc.direct++;
    br_last_pipe = pipe; br_last_indirect = indirect;
}
// A barrier sent in the compute encoder: `who` 0 the title's, 1 the group clamp's, from 2 another of ours (BR_BY_*).
static void br_barrier(int who)
{
    if (!barrier_runs()) return;
    if (who < 2) {
        br_place_ends |= who == 0 ? 1 : 2;
    } else {
        br_place_own[who - 2]++; br_place_n++;
        who = 2;
    }
    const int class = who == 0 && br_game_class < BR_CLASSES ? br_game_class : 0;
    br_close_run(who == 0 ? BR_TITLE : who == 1 ? BR_CLAMP : BR_OURS, class);
    if (!(who == 0 && class == 1)) br_close_run2();
    os_unfair_lock_lock(&br_lock);
    br_bars[who]++;
    if (who == 0) br_by_class[class]++;
    os_unfair_lock_unlock(&br_lock);
    if (who == 0) { br_enc.game++; br_enc.by_class[class]++; } else if (who == 1) br_enc.clamp++;
}
static void br_end_encoder(void)
{
    if (!barrier_runs()) return;
    br_place_ends |= 1;
    br_place_settle();
    br_close_run(BR_EDGE, 0);
    br_close_run2();
    if (br_enc.seen && br_enc.of >= 0) {
        os_unfair_lock_lock(&br_lock);
        typeof(br_of[0]) *o = &br_of[br_enc.of];
        o->encoders++; o->direct += br_enc.direct; o->indirect += br_enc.indirect; o->game += br_enc.game; o->clamp += br_enc.clamp;
        o->longest_sum += br_enc.longest;
        if (br_enc.longest > o->longest_most) o->longest_most = br_enc.longest;
        for (int c = 0; c < BR_CLASSES; c++) o->by_class[c] += br_enc.by_class[c];
        o->longest2_sum += br_enc.longest2;
        if (br_enc.longest2 > o->longest2_most) o->longest2_most = br_enc.longest2;
        os_unfair_lock_unlock(&br_lock);
    }
    memset(&br_enc, 0, sizeof br_enc);
}
#define BR_BAR(who_, ...) do { __VA_ARGS__; br_barrier(who_); } while (0)
static u64 now_ns(void);
static u64 pf_find(u64 handle);
// The runs of one dispatch (`br_one`), taken under br_lock: the 20 programs with most, in `out`, and the summary.
static void br_one_lines(double per, char *out, size_t cap, char *sum, size_t sum_cap)
{
    typeof(br_one[0]) top[20];
    int n_top = 0;
    u64 rest = br_one_others;
    for (int i = 0; i < BR_ONE_MAX; i++) {
        if (!br_one[i].pipe) continue;
        // Kept in order by count: a new one goes in where it belongs, the twentieth falls out to the rest.
        int at = n_top;
        while (at > 0 && top[at - 1].n < br_one[i].n) at--;
        if (at < 20) {
            if (n_top == 20) rest += top[19].n; else n_top++;
            memmove(&top[at + 1], &top[at], sizeof top[0] * (size_t)(n_top - 1 - at));
            top[at] = br_one[i];
        } else {
            rest += br_one[i].n;
        }
    }
    int n = snprintf(out, cap, "victory_metal: barrier runs of one (5 s): the programs that run alone between two ends of a run "
                     "(a present; the ends before and after it: the title's barrier/the group clamp's/another of ours/the encoder's edge):");
    for (int i = 0; i < n_top && n < (int)cap - 200; i++) {
        const typeof(top[0]) *t = &top[i];
        // (The handle where the pipeline's hash is not known.)
        const u64 fnv = pf_find(t->pipe);
        n += snprintf(out + n, cap - (size_t)n, " %016llx%s %.1f (%.1f direct, %.1f from a buffer; before %.1f/%.1f/%.1f/%.1f, after %.1f/%.1f/%.1f/%.1f);",
                      fnv ? fnv : t->pipe, fnv ? "" : " (a handle)", (double)t->n * per, (double)t->direct * per, (double)t->indirect * per,
                      (double)t->left[0] * per, (double)t->left[1] * per, (double)t->left[2] * per, (double)t->left[3] * per,
                      (double)t->right[0] * per, (double)t->right[1] * per, (double)t->right[2] * per, (double)t->right[3] * per);
    }
    snprintf(out + n, cap - (size_t)n, " others %.1f\n", (double)rest * per);
    int m = snprintf(sum, sum_cap, "victory_metal: barrier runs of one by their ends (5 s, a present): runs of one %.1f; the title's barriers on both "
                     "sides %.1f; the group clamp's on a side at least %.1f; an encoder's edge on a side at least %.1f; the title's barriers' "
                     "classes before:", (double)br_one_all * per, (double)br_one_titles * per, (double)br_one_clamp * per, (double)br_one_edge * per);
    for (int side = 0; side < 2; side++) {
        if (side) m += snprintf(sum + m, sum_cap - (size_t)m, " after:");
        for (int c = 1; c <= BR_CLASSES; c++)
            m += snprintf(sum + m, sum_cap - (size_t)m, " %s %.1f%s", br_class_name[c % BR_CLASSES], (double)br_one_class[side][c % BR_CLASSES] * per,
                          c < BR_CLASSES ? "," : side ? "\n" : ";");
    }
    memset(br_one, 0, sizeof br_one);
    br_one_others = br_one_all = br_one_titles = br_one_clamp = br_one_edge = 0;
    memset(br_one_class, 0, sizeof br_one_class);
}
// The lines, every 5 s, from a completed handler.
static void br_say(void)
{
    if (!barrier_runs()) return;
    const u64 now = now_ns();
    char line[1200], classes[900], of[BR_OF_MAX][700], ones[5200], ones_sum[900], own[1800];
    int n_of = 0;
    os_unfair_lock_lock(&br_lock);
    if (!br_said_ns) br_said_ns = now;
    if (now - br_said_ns < 5000000000ull) { os_unfair_lock_unlock(&br_lock); return; }
    br_said_ns = now;
    const u64 presents = atomic_exchange(&br_presents, 0);
    const double per = presents ? 1.0 / (double)presents : 0.0;
    int n = snprintf(line, sizeof line, "victory_metal: barrier runs (5 s, %llu presents; VICTORY_METAL_BARRIER_RUNS=1): the title's compute "
                     "dispatches between two barriers of their encoder, by how many (runs/dispatches a present):", presents);
    for (int b = 0; b < BR_BUCKETS; b++)
        n += snprintf(line + n, sizeof line - (size_t)n, " %s %.1f/%.1f%s", br_bucket_name[b], (double)br_runs[b] * per,
                      (double)br_run_dispatches[b] * per, b + 1 < BR_BUCKETS ? "," : ";");
    snprintf(line + n, sizeof line - (size_t)n, " barriers a present: the title's %.1f, the group clamp's %.1f, other ones of ours %.1f; "
             "compute encoders a present %.1f, %.1f of them opened right after another compute encoder (its fence between)\n",
             (double)br_bars[0] * per, (double)br_bars[1] * per, (double)br_bars[2] * per, (double)br_encoders * per, (double)br_after_compute * per);
    // The second line: the title's barriers by the class of their call, and the runs without the empty ones.
    int m = snprintf(classes, sizeof classes, "victory_metal: barrier runs by the title's groups (5 s): its barriers sent in compute encoders a present:");
    for (int c = 1; c <= BR_CLASSES; c++)
        m += snprintf(classes + m, sizeof classes - (size_t)m, " %s %.1f%s", br_class_name[c % BR_CLASSES], (double)br_by_class[c % BR_CLASSES] * per,
                      c < BR_CLASSES ? "," : ";");
    m += snprintf(classes + m, sizeof classes - (size_t)m, " the runs were the empty ones not sent (runs/dispatches a present):");
    for (int b = 0; b < BR_BUCKETS; b++)
        m += snprintf(classes + m, sizeof classes - (size_t)m, " %s %.1f/%.1f%s", br_bucket_name[b], (double)br_runs2[b] * per,
                      (double)br_run_dispatches2[b] * per, b + 1 < BR_BUCKETS ? "," : "\n");
    memset(br_runs, 0, sizeof br_runs); memset(br_run_dispatches, 0, sizeof br_run_dispatches); memset(br_bars, 0, sizeof br_bars);
    memset(br_by_class, 0, sizeof br_by_class); memset(br_runs2, 0, sizeof br_runs2); memset(br_run_dispatches2, 0, sizeof br_run_dispatches2);
    br_encoders = br_after_compute = 0;
    // Our own by cause.
    int k = snprintf(own, sizeof own, "victory_metal: barrier runs, other ones of ours by cause (5 s, a present: all = with no dispatch of the title's "
                     "between them and its barrier or the encoder's edge + the same with the group clamp's alone + ours alone):");
    for (int c = 0; c < BR_CAUSES; c++)
        if (br_own[c][0])
            k += snprintf(own + k, sizeof own - (size_t)k, " %s %.1f = %.1f + %.1f + %.1f;", br_cause_name[c], (double)br_own[c][0] * per,
                          (double)br_own[c][1] * per, (double)br_own[c][2] * per, (double)br_own[c][3] * per);
    snprintf(own + k, sizeof own - (size_t)k, " places where ours alone part the title's dispatches %.1f\n", (double)br_own_places * per);
    memset(br_own, 0, sizeof br_own);
    br_own_places = 0;
    br_one_lines(per, ones, sizeof ones, ones_sum, sizeof ones_sum);
    for (int i = 0; i < br_of_n; i++) {
        typeof(br_of[0]) *o = &br_of[i];
        if (!o->encoders) continue;
        const double e = 1.0 / (double)o->encoders;
        snprintf(of[n_of++], sizeof of[0], "victory_metal: barrier runs of %016llx (5 s): %llu encoders that begin with it (%.1f a present); an encoder: "
                 "dispatches %.1f direct and %.1f from a buffer, the title's barriers %.1f, the group clamp's %.1f, the longest run without a "
                 "barrier %.1f (the most %llu); the title's by its groups: empty %.1f, reader to writer %.1f, writer to reader %.1f, both "
                 "unordered %.1f, general %.1f, of no groups %.1f; the longest run were the empty ones not sent %.1f (the most %llu)\n",
                 o->title, o->encoders, (double)o->encoders * per, (double)o->direct * e, (double)o->indirect * e,
                 (double)o->game * e, (double)o->clamp * e, (double)o->longest_sum * e, o->longest_most, (double)o->by_class[1] * e,
                 (double)o->by_class[2] * e, (double)o->by_class[3] * e, (double)o->by_class[4] * e, (double)o->by_class[5] * e,
                 (double)o->by_class[0] * e, (double)o->longest2_sum * e, o->longest2_most);
        const u64 handle = o->handle, title = o->title;
        memset(o, 0, sizeof *o);
        o->handle = handle; o->title = title;
    }
    os_unfair_lock_unlock(&br_lock);
    fputs(line, stderr);
    fputs(own, stderr);
    fputs(classes, stderr);
    fputs(ones, stderr);
    fputs(ones_sum, stderr);
    for (int i = 0; i < n_of; i++) fputs(of[i], stderr);
}
// VICTORY_METAL_SKIP_DISPATCH=<hashes> (none by default; C1 of series 3): the compute pipelines of the title's programs
// it names (victory-gpu tells each when it is made: `make_pipeline`, kind 0x600), whose dispatches, direct and from a
// buffer, are not encoded, nor the clamp of their groups: the ray chain's, whose light we make ourselves. The barriers
// around them stay. With VICTORY_METAL_AB=skip, in every other AB_FRAMES presents.
//
// Whether a pipeline is one of them is asked at every dispatch, four times at one from a buffer: some 4,500 times a
// frame on the submitting thread, and each took the lock and walked the whole list (61 pipelines in the README's
// set), all of it for a pipeline not listed. The list is kept as it was, under its lock, for who is in and how many
// (skip_add, skip_drop, at a pipeline's making and release); beside it a table by the handle's hash that skip_has
// reads without the lock: a slot holds 0 (never used), 1 (a handle that went) or a handle, and a lookup walks from
// the handle's slot to the first 0. A slot changes by one atomic store under the lock, so a reader sees a handle
// either in or out, as it did when it took the lock just before or just after the change.
#define SKIP_MAX 1024
#define SKIP_SLOTS 4096 // a power of two, four times the list
#define SKIP_GONE 1ull
static u64 skip_handles[SKIP_MAX];
static _Atomic u64 skip_table[SKIP_SLOTS];
static int skip_used; // slots of the table not 0 (under the lock)
static _Atomic int skip_n;
static _Atomic u64 skip_done; // dispatches left out, since the mesh pull line before
static os_unfair_lock skip_lock = OS_UNFAIR_LOCK_INIT;
static unsigned skip_slot(u64 handle) { return (unsigned)(((handle >> 4) * 0x9E3779B97F4A7C15ull) >> 52) & (SKIP_SLOTS - 1); }
// The slot of the table that holds `handle`, or -1; `*free_at`: the first slot on its way a handle may take (one
// that went, else the 0 the walk ended at), or -1. Under the lock.
static int skip_find(u64 handle, int *free_at)
{
    int gone = -1;
    for (unsigned i = skip_slot(handle), k = 0; k < SKIP_SLOTS; i = (i + 1) & (SKIP_SLOTS - 1), k++) {
        const u64 at = atomic_load_explicit(&skip_table[i], memory_order_relaxed);
        if (at == handle) { if (free_at) *free_at = gone; return (int)i; }
        if (at == SKIP_GONE && gone < 0) gone = (int)i;
        if (at == 0) { if (free_at) *free_at = gone >= 0 ? gone : (int)i; return -1; }
    }
    if (free_at) *free_at = gone;
    return -1;
}
// Whether the list holds `handle`, as skip_has found it until 20 December: the lock, and the whole list walked. For
// a handle the table cannot hold (0, 1), and for the test that the table says the same.
static int skip_listed(u64 handle)
{
    int found = 0;
    os_unfair_lock_lock(&skip_lock);
    const int n = atomic_load(&skip_n);
    for (int i = 0; i < n && !found; i++) found = skip_handles[i] == handle;
    os_unfair_lock_unlock(&skip_lock);
    return found;
}
static void skip_add(u64 handle)
{
    os_unfair_lock_lock(&skip_lock);
    int n = atomic_load(&skip_n), table_full = 0;
    if (n < SKIP_MAX) {
        int free_at = -1;
        // (In the table once, however many times in the list. A new slot only while three quarters of them are
        // not used up, so that a walk always ends at a 0.)
        if (handle > SKIP_GONE && skip_find(handle, &free_at) < 0) {
            const int fresh = free_at >= 0 && atomic_load_explicit(&skip_table[free_at], memory_order_relaxed) == 0;
            if (free_at < 0 || (fresh && skip_used >= SKIP_SLOTS / 4 * 3)) { n = SKIP_MAX; table_full = 1; }
            else { skip_used += fresh; atomic_store_explicit(&skip_table[free_at], handle, memory_order_release); }
        }
        if (n < SKIP_MAX) { skip_handles[n] = handle; atomic_store(&skip_n, n + 1); }
    }
    os_unfair_lock_unlock(&skip_lock);
    if (n == 0) fprintf(stderr, "victory_metal: VICTORY_METAL_SKIP_DISPATCH: dispatches of the programs it names are left out\n");
    // (Two limits: the pipelines listed at once, and the table's slots ever taken, those of pipelines that went among them.)
    if (n == SKIP_MAX && !table_full) fprintf(stderr, "victory_metal: VICTORY_METAL_SKIP_DISPATCH: more than %d pipelines listed at once; the rest run\n", SKIP_MAX);
    if (table_full) fprintf(stderr, "victory_metal: VICTORY_METAL_SKIP_DISPATCH: %d slots of its table taken by pipelines listed since the start; the rest run\n", SKIP_SLOTS / 4 * 3);
}
static int skip_has(u64 handle)
{
    if (handle <= SKIP_GONE) return skip_listed(handle);
    for (unsigned i = skip_slot(handle), k = 0; k < SKIP_SLOTS; i = (i + 1) & (SKIP_SLOTS - 1), k++) {
        const u64 at = atomic_load_explicit(&skip_table[i], memory_order_acquire);
        if (at == handle) return 1;
        if (at == 0) return 0;
    }
    return 0;
}
static void skip_drop(u64 handle)
{
    if (!atomic_load(&skip_n)) return;
    os_unfair_lock_lock(&skip_lock);
    int n = atomic_load(&skip_n), still = 0;
    for (int i = 0; i < n; i++) if (skip_handles[i] == handle) { skip_handles[i] = skip_handles[--n]; break; }
    atomic_store(&skip_n, n);
    // (Out of the table when the list holds it no more: the list let one of two go, as it always did.)
    for (int i = 0; i < n && !still; i++) still = skip_handles[i] == handle;
    const int at = still || handle <= SKIP_GONE ? -1 : skip_find(handle, NULL);
    if (at >= 0) atomic_store_explicit(&skip_table[at], SKIP_GONE, memory_order_release);
    os_unfair_lock_unlock(&skip_lock);
}
// Tests: `op` 0 lists `handle`, 1 lets it go, 2 neither; then what the table (`fast`) and the list (`listed`) say of
// it, and how many the list holds.
struct skip_test_args { u64 op, handle, fast, listed, n; };
static NTSTATUS skip_test(void *p)
{
    struct skip_test_args *a = p;
    if (a->op == 0) skip_add(a->handle);
    if (a->op == 1) skip_drop(a->handle);
    a->fast = (u64)skip_has(a->handle);
    a->listed = (u64)skip_listed(a->handle);
    a->n = (u64)atomic_load(&skip_n);
    return 0;
}
// Tests of VICTORY_METAL_PRESENT_ONE_PASS and VICTORY_METAL_UPSCALER_PACK, with no window: a picture of `w` x `h`
// noise and an overlay of noise with every alpha (of the target's size, or `ow` x `oh`) are shown on a target of `tw` x `th` in two passes (as without the
// switch) and in one, and read back: `one` is the largest difference of a channel between the two, of 255. For a
// target of the picture's size: `exact`, the largest difference between the picture alone sampled and read (0: the
// same bits), and `one_exact`, between one pass sampled and one pass read. `pack_n` colours (around every power of
// two the word holds, and noise) are packed both ways on the GPU: `pack_differ` words differ, and of the colours
// they unpack to the largest difference is `pack_ppm` millionths of the colour's largest channel.
struct present_test_args { u64 w, h, tw, th, ok, one, exact, one_exact, pack_n, pack_differ, pack_ppm, ow, oh; };
static const char *UPSCALE_SOURCE; // (the upscaler's passes, below)
static uint32_t pt_noise(uint32_t *state) { *state ^= *state << 13; *state ^= *state >> 17; *state ^= *state << 5; return *state; }
static id<MTLTexture> pt_texture(NSUInteger w, NSUInteger h, MTLPixelFormat format, uint32_t *noise, int target)
{
    MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:format width:w height:h mipmapped:NO];
    d.usage = target ? MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead : MTLTextureUsageShaderRead;
    d.storageMode = MTLStorageModeShared;
    id<MTLTexture> t = [device newTextureWithDescriptor:d];
    if (t && noise) {
        uint32_t *px = malloc(w * h * 4);
        for (NSUInteger i = 0; i < w * h; i++) px[i] = pt_noise(noise);
        [t replaceRegion:MTLRegionMake2D(0, 0, w, h) mipmapLevel:0 withBytes:px bytesPerRow:w * 4];
        free(px);
    }
    return t;
}
// `first` over the whole target, then `second` (if any) over it, as a present draws them; the target's bytes.
static uint8_t *pt_draw(id<MTLRenderPipelineState> first, id<MTLRenderPipelineState> second, id<MTLTexture> plane, id<MTLTexture> over,
                        NSUInteger tw, NSUInteger th)
{
    id<MTLTexture> target = pt_texture(tw, th, hdr_layer ? MTLPixelFormatBGR10A2Unorm : MTLPixelFormatBGRA8Unorm, NULL, 1);
    if (!target || !first) return NULL;
    MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
    pass.colorAttachments[0].texture = target;
    pass.colorAttachments[0].storeAction = MTLStoreActionStore;
    pass.colorAttachments[0].loadAction = MTLLoadActionClear;
    id<MTLCommandBuffer> commands = [queue commandBuffer];
    id<MTLRenderCommandEncoder> e = [commands renderCommandEncoderWithDescriptor:pass];
    [e setRenderPipelineState:first];
    [e setFragmentTexture:plane atIndex:0];
    if (!second) [e setFragmentTexture:over atIndex:1];
    [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    if (second) {
        [e setRenderPipelineState:second];
        [e setFragmentTexture:over atIndex:0];
        [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    }
    [e endEncoding];
    [commands commit];
    [commands waitUntilCompleted];
    uint8_t *bytes = malloc(tw * th * 4);
    [target getBytes:bytes bytesPerRow:tw * 4 fromRegion:MTLRegionMake2D(0, 0, tw, th) mipmapLevel:0];
    return bytes;
}
static u64 pt_differ(const uint8_t *a, const uint8_t *b, NSUInteger n)
{
    u64 most = 0;
    for (NSUInteger i = 0; a && b && i < n; i++) { const u64 d = a[i] > b[i] ? a[i] - b[i] : b[i] - a[i]; if (d > most) most = d; }
    return a && b ? most : 255;
}
static void pt_unpack(uint32_t v, double out[3])
{
    const double scale = exp2((double)(v >> 27) - 24.0);
    out[0] = (v & 511) * scale; out[1] = ((v >> 9) & 511) * scale; out[2] = ((v >> 18) & 511) * scale;
}
// (Both tests of the present put passes of their own where the present keeps its: one at a time.)
static pthread_mutex_t present_tests = PTHREAD_MUTEX_INITIALIZER;
static NTSTATUS present_tested(struct present_test_args *a);
static NTSTATUS present_test(void *p)
{
    pthread_mutex_lock(&present_tests);
    const NTSTATUS s = present_tested(p);
    pthread_mutex_unlock(&present_tests);
    return s;
}
static NTSTATUS present_tested(struct present_test_args *a)
{
    a->ok = 0;
    @autoreleasepool {
        present_test_pipes = 1;
        present_pipeline = nil; // made again, with the one-pass ones
        id<MTLRenderPipelineState> sharp = make_present_pipeline(0);
        const char *sharp_env = getenv("VICTORY_METAL_PRESENT_SHARP");
        if (!sharp || !overlay_pipeline || !test_one_pipeline || (sharp_env && strcmp(sharp_env, "0") == 0)) return 0;
        uint32_t noise = 0x9e3779b9u;
        id<MTLTexture> plane = pt_texture(a->w, a->h, MTLPixelFormatRGBA8Unorm, &noise, 0);
        // (The overlay of the target's size, or of `ow` x `oh` if given: it is sampled by its own size either way.)
        id<MTLTexture> over = pt_texture(a->ow ? a->ow : a->tw, a->oh ? a->oh : a->th, MTLPixelFormatRGBA8Unorm, &noise, 0);
        if (!plane || !over) return 0;
        const NSUInteger n = a->tw * a->th * 4;
        uint8_t *two = pt_draw(sharp, overlay_pipeline, plane, over, a->tw, a->th);
        uint8_t *one = pt_draw(test_one_pipeline, nil, plane, over, a->tw, a->th);
        a->one = pt_differ(two, one, n);
        a->exact = a->one_exact = 255;
        if (a->w == a->tw && a->h == a->th) {
            // (The picture alone: the overlay's place holds the picture, which the pass does not read.)
            uint8_t *sampled = pt_draw(sharp, nil, plane, plane, a->tw, a->th);
            uint8_t *read = pt_draw(test_sharp_exact_pipeline, nil, plane, plane, a->tw, a->th);
            uint8_t *one_read = pt_draw(test_one_exact_pipeline, nil, plane, over, a->tw, a->th);
            a->exact = pt_differ(sampled, read, n);
            a->one_exact = pt_differ(one, one_read, n);
            free(sampled); free(read); free(one_read);
        }
        free(two); free(one);
        // The two packings.
        NSError *e = nil;
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:UPSCALE_SOURCE] options:nil error:&e];
        id<MTLFunction> f = [l newFunctionWithName:@"pack_test"];
        id<MTLComputePipelineState> pack = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
        if (!pack) return 0;
        enum { PT_COLOURS = 1 << 16 };
        id<MTLBuffer> in = [device newBufferWithLength:PT_COLOURS * 12 options:MTLResourceStorageModeShared];
        id<MTLBuffer> out = [device newBufferWithLength:PT_COLOURS * 8 options:MTLResourceStorageModeShared];
        float *c = in.contents;
        uint32_t count = 0;
        // Around every power of two from 2^-20 to 2^17: the power, its neighbours by a step and by a few, as the
        // largest channel, with the others noise under it.
        for (int power = -20; power <= 17; power++) {
            union { float f; uint32_t u; } top = { .f = ldexpf(1.0f, power) };
            for (int step = -4; step <= 4; step++) {
                union { float f; uint32_t u; } t = { .u = top.u + step };
                for (int which = 0; which < 3; which++, count++) {
                    for (int k = 0; k < 3; k++) c[3 * count + k] = t.f * (float)(pt_noise(&noise) >> 8) / 16777216.0f;
                    c[3 * count + which] = t.f;
                }
            }
        }
        // Noise over the whole range, and under it and over it.
        for (; count < PT_COLOURS; count++)
            for (int k = 0; k < 3; k++) c[3 * count + k] = ldexpf((float)(pt_noise(&noise) >> 8) / 16777216.0f, (int)(pt_noise(&noise) % 44) - 24);
        id<MTLCommandBuffer> commands = [queue commandBuffer];
        id<MTLComputeCommandEncoder> ce = [commands computeCommandEncoder];
        [ce setComputePipelineState:pack];
        [ce setBuffer:in offset:0 atIndex:0];
        [ce setBuffer:out offset:0 atIndex:1];
        [ce setBytes:&count length:4 atIndex:2];
        [ce dispatchThreads:MTLSizeMake(count, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
        [ce endEncoding];
        [commands commit];
        [commands waitUntilCompleted];
        const uint32_t *w = out.contents;
        double most = 0.0;
        a->pack_n = count; a->pack_differ = 0;
        for (uint32_t i = 0; i < count; i++) {
            if (w[2 * i] == w[2 * i + 1]) continue;
            a->pack_differ++;
            double x[3], y[3], top = 0.0, d = 0.0;
            pt_unpack(w[2 * i], x); pt_unpack(w[2 * i + 1], y);
            for (int k = 0; k < 3; k++) { if (x[k] > top) top = x[k]; if (fabs(x[k] - y[k]) > d) d = fabs(x[k] - y[k]); }
            if (top > 0.0 && d / top > most) most = d / top;
            else if (top == 0.0 && d > 0.0) most = 1.0;
        }
        a->pack_ppm = (u64)(most * 1e6 + 0.5);
        a->ok = 1;
    }
    return 0;
}
// Tests of VICTORY_HDR, with no window and no screen. `op` 0: the passes of a PQ layer against the same sums done here,
// as the largest difference of a channel, of 1,023: `scene`, the title's HDR10 plane (shown as it is); `sdr`, an SDR
// picture; `ui`, the interface over the HDR10 plane, mixed as light; `one`, picture and interface in one pass against two, and
// read against sampled; `white`, the code of SDR white. `op` 1: which of `n` screens `frames` (x, y, width, height
// each) the title's window opens on by `secondary` (`at`; -1: none). `op` 2: the nits said for a screen's `most` room.
struct hdr_test_args { u64 op, ok, scene, sdr, ui, one, white, n; int64_t at; double frames[16], most, nits; char secondary[32]; };
static double ht_pq(double nits)
{
    const double p = pow(nits / 10000.0, 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);
}
static void ht_sdr(const double c[3], double out[3])
{
    static const double m[3][3] = {{0.6274039, 0.3292830, 0.0433131}, {0.0690973, 0.9195404, 0.0113623}, {0.0163914, 0.0880133, 0.8955953}};
    double l[3];
    for (int i = 0; i < 3; i++) l[i] = c[i] <= 0.04045 ? c[i] / 12.92 : pow((c[i] + 0.055) / 1.055, 2.4);
    for (int i = 0; i < 3; i++) out[i] = ht_pq((m[i][0] * l[0] + m[i][1] * l[1] + m[i][2] * l[2]) * hdr_paper_white());
}
static double ht_light(double e)
{
    const double p = pow(e, 1.0 / 78.84375);
    return 10000.0 * pow(fmax(p - 0.8359375, 0.0) / (18.8515625 - 18.6875 * p), 1.0 / 0.1593017578125);
}
static id<MTLTexture> ht_flat(MTLPixelFormat format, uint32_t word)
{
    id<MTLTexture> t = pt_texture(8, 8, format, NULL, 0);
    uint32_t px[64];
    for (int i = 0; i < 64; i++) px[i] = word;
    [t replaceRegion:MTLRegionMake2D(0, 0, 8, 8) mipmapLevel:0 withBytes:px bytesPerRow:32];
    return t;
}
static void ht_most(u64 *most, double got, double want) { const u64 d = (u64)(fabs(got - want * 1023.0) + 0.5); if (d > *most) *most = d; }
static u64 ht_differ(const uint8_t *a, const uint8_t *b, NSUInteger n)
{
    u64 most = 0;
    if (!a || !b) return 1023;
    for (NSUInteger i = 0; i < n; i++) {
        const uint32_t x = ((const uint32_t *)a)[i], y = ((const uint32_t *)b)[i];
        for (int k = 0; k < 30; k += 10) { const int d = abs((int)(x >> k & 1023) - (int)(y >> k & 1023)); if ((u64)d > most) most = (u64)d; }
    }
    return most;
}
static NTSTATUS hdr_test(void *p)
{
    struct hdr_test_args *a = p;
    if (a->op == 1) {
        CGRect f[4];
        const int n = (int)MIN(a->n, 4ull);
        for (int i = 0; i < n; i++) f[i] = CGRectMake(a->frames[4 * i], a->frames[4 * i + 1], a->frames[4 * i + 2], a->frames[4 * i + 3]);
        a->at = hdr_screen_of(f, n, a->secondary[0] ? a->secondary : NULL);
        a->ok = 1;
        return 0;
    }
    if (a->op == 2) { a->nits = hdr_told(a->most); a->ok = 1; return 0; }
    a->ok = 0;
    pthread_mutex_lock(&present_tests);
    @autoreleasepool {
        id<MTLRenderPipelineState> kept[4] = { present_pipeline, one_pipeline, one_exact_pipeline, sharp_exact_pipeline }, overlay_kept = overlay_pipeline, hud_kept = fps_hud_pipeline;
        const int layer_kept = hdr_layer;
        present_test_pipes = 1;
        hdr_layer = 1;
        present_pipeline = nil;
        id<MTLRenderPipelineState> sdr = make_present_pipeline(0), scene = make_present_pipeline(1), over = overlay_pipeline;
        if (sdr && scene && over && fps_hud_pipeline && sdr != scene) {
            uint32_t noise = 0x9e3779b9u;
            for (int i = 0; i < 60; i++) {
                // (Black, white and the primaries first, then noise; the interface at every alpha. The last twelve: the darkest
                // codes of the scene, 1 to 6, under a black interface at 128 and at 254.)
                const int dark = i < 48 ? 0 : (i - 48) % 6 + 1;
                static const uint32_t firsts[6] = {0x000000, 0xffffff, 0x0000ff, 0x00ff00, 0xff0000, 0x808080};
                const uint32_t c = dark ? 0 : i < 6 ? firsts[i] : pt_noise(&noise) & 0xffffff, alpha = dark ? (i < 54 ? 128 : 254) : i % 3 == 0 ? 255 : i % 3 == 1 ? 0 : pt_noise(&noise) & 255;
                const uint32_t pq = dark ? (uint32_t)dark * 0x100401u : i < 6 ? (i & 1 ? 0x3fffffff : 0) : pt_noise(&noise) & 0x3fffffff;
                const double sc[3] = {(c & 255) / 255.0, (c >> 8 & 255) / 255.0, (c >> 16 & 255) / 255.0};
                const double hc[3] = {(pq & 1023) / 1023.0, (pq >> 10 & 1023) / 1023.0, (pq >> 20 & 1023) / 1023.0};
                double want[3];
                ht_sdr(sc, want);
                double mixed[3]; // (the interface over the plane: as light; untouched where it is not there, or is all there)
                for (int j = 0; j < 3; j++) {
                    const double below = ht_light(hc[j]), ui = ht_light(want[j]);
                    mixed[j] = alpha == 0 ? hc[j] : alpha == 255 ? want[j] : ht_pq(below + (ui - below) * alpha / 255.0);
                }
                id<MTLTexture> ps = ht_flat(MTLPixelFormatRGBA8Unorm, c | 0xff000000u), ph = ht_flat(MTLPixelFormatRGB10A2Unorm, pq | 0xc0000000u), pu = ht_flat(MTLPixelFormatRGBA8Unorm, c | alpha << 24);
                uint8_t *shown[3] = { pt_draw(scene, nil, ph, ph, 8, 8), pt_draw(sdr, nil, ps, ps, 8, 8), pt_draw(scene, over, ph, pu, 8, 8) };
                for (int k = 0; k < 3; k++) {
                    const uint32_t w = shown[k] ? ((uint32_t *)shown[k])[27] : 0; // (blue in the low bits)
                    const double got[3] = {w >> 20 & 1023, w >> 10 & 1023, w & 1023};
                    for (int j = 0; j < 3; j++)
                        ht_most(k == 0 ? &a->scene : k == 1 ? &a->sdr : &a->ui, got[j], k == 0 ? hc[j] : k == 1 ? want[j] : mixed[j]);
                    if (k == 1 && i == 1) a->white = (u64)got[0];
                }
                if (dark) {
                    uint8_t *one = pt_draw(hdr_passes[1][1], nil, ph, pu, 8, 8);
                    const u64 d = ht_differ(shown[2], one, 64);
                    if (d > a->one) a->one = d;
                    free(one);
                }
                for (int k = 0; k < 3; k++) free(shown[k]);
            }
            // One pass against two, of the picture's size and scaled; the HDR10 plane is noise of ten bits.
            for (int i = 0; i < 2; i++) {
                const NSUInteger tw = i ? 416 : 320, th = i ? 234 : 180;
                id<MTLTexture> ph = pt_texture(320, 180, MTLPixelFormatRGB10A2Unorm, &noise, 0), pu = pt_texture(tw, th, MTLPixelFormatRGBA8Unorm, &noise, 0);
                uint8_t *two = pt_draw(scene, over, ph, pu, tw, th), *one = pt_draw(hdr_passes[1][1], nil, ph, pu, tw, th);
                u64 d = ht_differ(two, one, tw * th);
                if (d > a->one) a->one = d;
                if (!i) {
                    uint8_t *one_read = pt_draw(hdr_passes[1][2], nil, ph, pu, tw, th), *alone = pt_draw(scene, nil, ph, ph, tw, th), *read = pt_draw(hdr_passes[1][3], nil, ph, ph, tw, th);
                    if ((d = ht_differ(one, one_read, tw * th)) > a->one) a->one = d;
                    if ((d = ht_differ(alone, read, tw * th)) > a->one) a->one = d;
                    free(one_read); free(alone); free(read);
                }
                free(two); free(one);
            }
            a->ok = 1;
        }
        hdr_layer = layer_kept;
        for (int i = 0; i < 2; i++) for (int k = 0; k < 4; k++) hdr_passes[i][k] = nil;
        present_pipeline = kept[0]; one_pipeline = kept[1]; one_exact_pipeline = kept[2]; sharp_exact_pipeline = kept[3];
        overlay_pipeline = overlay_kept; fps_hud_pipeline = hud_kept;
    }
    pthread_mutex_unlock(&present_tests);
    return 0;
}
// Tests of the frame generator (mvfg), with no window: from the frames `a` and `b` of `w` x `h` (RGBA8, or with `pq`
// RGB10A2 on a layer in PQ), a depth the same everywhere and the motion `mx`, `my` everywhere (from a point of b to
// its place in a), what fg_generate makes of them (`out`), and that and `b` as fg_draw shows them with the interface
// `ui` over them (`shown`, `shown_own`; blue in the low bits). `flags`: rules off. All pictures a word a texel. `ok` 2: as asked;
// 1: the passes were there and nothing was generated. `tw` x `th`, if given: a window of that size, as with
// VICTORY_PRESENT_FIT=1, with the counter over the picture if `hud`.
struct fg_frame_test_args { u64 ok, w, h, pq, flags, a, b, ui, out, shown, shown_own; float mx, my; u64 scale, tw, th, hud; };
static void fgt_read(id<MTLTexture> from, u64 to)
{
    id<MTLBuffer> at = [device newBufferWithLength:from.width * from.height * 4 options:MTLResourceStorageModeShared];
    pthread_mutex_lock(&submit_lock);
    id<MTLCommandBuffer> commands = [queue commandBuffer];
    id<MTLBlitCommandEncoder> e = [commands blitCommandEncoder];
    [e waitForFence:fence];
    [e copyFromTexture:from sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(from.width, from.height, 1)
              toBuffer:at destinationOffset:0 destinationBytesPerRow:from.width * 4 destinationBytesPerImage:0];
    [e updateFence:fence];
    [e endEncoding];
    [commands commit];
    pthread_mutex_unlock(&submit_lock);
    [commands waitUntilCompleted];
    memcpy((void *)to, at.contents, at.length);
}
static id<MTLTexture> fgt_filled(NSUInteger w, NSUInteger h, MTLPixelFormat format, const void *px)
{
    id<MTLTexture> t = pt_texture(w, h, format, NULL, 0);
    [t replaceRegion:MTLRegionMake2D(0, 0, w, h) mipmapLevel:0 withBytes:px bytesPerRow:w * (format == MTLPixelFormatRG32Float ? 8 : 4)];
    return t;
}
static NTSTATUS fg_frame_test(void *p)
{
    struct fg_frame_test_args *a = p;
    a->ok = 0;
    pthread_mutex_lock(&present_tests);
    @autoreleasepool {
        id<MTLRenderPipelineState> kept[4] = { present_pipeline, one_pipeline, one_exact_pipeline, sharp_exact_pipeline }, overlay_kept = overlay_pipeline, hud_kept = fps_hud_pipeline, blend_kept = blend_pipeline;
        const int layer_kept = hdr_layer;
        for (int i = 0; i < 6000 && !fg_pipelines() && atomic_load(&fg_pipe_state) != 3; i++) usleep(10000);
        hdr_layer = a->pq != 0;
        present_pipeline = nil;
        const NSUInteger w = a->w, h = a->h, scale = a->scale ? a->scale : 1; // (the window's pixels for one of the picture's)
        if (fg_pipelines() && make_present_pipeline(a->pq != 0)) {
            // (A present of an SDR picture in between, as the title's thread may make one: the drawing below must not look.)
            make_present_pipeline(0);
            a->ok = 1;
            const MTLPixelFormat pf = a->pq ? MTLPixelFormatRGB10A2Unorm : MTLPixelFormatRGBA8Unorm;
            float *one = malloc(w * h * 8);
            for (NSUInteger i = 0; i < w * h; i++) one[i] = 0.01f;
            id<MTLTexture> depth = fgt_filled(w, h, MTLPixelFormatR32Float, one);
            for (NSUInteger i = 0; i < w * h; i++) { one[2 * i] = a->mx; one[2 * i + 1] = a->my; }
            id<MTLTexture> motion = fgt_filled(w, h, MTLPixelFormatRG32Float, one);
            free(one);
            const struct fg_inputs in = { .valid = 1, .rsz = { (uint32_t)w, (uint32_t)h }, .inverted = 1, .vscale = { 1, 1 }, .planes = { 0.05f, 10000.0f }, .fov = 1.0f };
            pthread_mutex_lock(&submit_lock);
            for (int i = 0; i < 2; i++) {
                fg_ring[i] = fgt_filled(w, h, pf, (const void *)(i ? a->b : a->a));
                fg_pq[i] = a->pq != 0; fg_in[i] = in; fg_depth[i] = depth; fg_motion[i] = motion;
            }
            fg_test_flags = (uint32_t)a->flags;
            const BOOL made = fg_generate(0, 1);
            fg_test_flags = 0;
            pthread_mutex_unlock(&submit_lock);
            if (made) {
                fgt_read(fg_gen[1], a->out);
                const struct fg_pics x = { fg_ring[1], nil, fg_gen[1], a->ui ? fgt_filled(w, h, MTLPixelFormatRGBA8Unorm, (const void *)a->ui) : nil, present_four_for(fg_pq[1]), 1, -1, 0.0, 0.0 };
                for (int i = 0; i < 2; i++) {
                    id<MTLTexture> target = pt_texture(a->tw ? a->tw : w * scale, a->th ? a->th : h * scale, hdr_layer ? MTLPixelFormatBGR10A2Unorm : MTLPixelFormatBGRA8Unorm, NULL, 1);
                    MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
                    pass.colorAttachments[0].texture = target;
                    pass.colorAttachments[0].storeAction = MTLStoreActionStore;
                    present_fit_test = a->tw && a->th;
                    const struct picture_fit fit = present_fit(target, fg_ring[1]);
                    present_fit_test = 0;
                    fit_pass(pass, &fit);
                    pthread_mutex_lock(&submit_lock);
                    id<MTLCommandBuffer> commands = [queue commandBuffer];
                    id<MTLRenderCommandEncoder> e = [commands renderCommandEncoderWithDescriptor:pass];
                    [e waitForFence:fence beforeStages:MTLRenderStageFragment];
                    fit_draws(e, &fit);
                    fg_draw(e, target, &x, i ? -1 : -2);
                    if (a->hud && fps_hud_pipeline) {
                        static struct fps_hud_uniform hud; // (one reading for both pictures; present_tests is held)
                        if (!i) fill_fps_hud(&hud, (float)fit.w, (float)fit.h);
                        [e setRenderPipelineState:fps_hud_pipeline];
                        [e setVertexBytes:&hud length:sizeof(hud) atIndex:0];
                        [e setFragmentBytes:&hud length:sizeof(hud) atIndex:0];
                        [e drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:6];
                    }
                    [e updateFence:fence afterStages:MTLRenderStageFragment];
                    [e endEncoding];
                    [commands commit];
                    pthread_mutex_unlock(&submit_lock);
                    fgt_read(target, i ? a->shown_own : a->shown);
                }
                a->ok = 2;
            }
            for (int i = 0; i < 2; i++) { fg_ring[i] = nil; fg_pq[i] = 0; memset(&fg_in[i], 0, sizeof fg_in[i]); fg_depth[i] = fg_motion[i] = fg_gen[i] = nil; }
        }
        hdr_layer = layer_kept;
        for (int i = 0; i < 2; i++) for (int k = 0; k < 4; k++) hdr_passes[i][k] = nil;
        present_pipeline = kept[0]; one_pipeline = kept[1]; one_exact_pipeline = kept[2]; sharp_exact_pipeline = kept[3];
        overlay_pipeline = overlay_kept; fps_hud_pipeline = hud_kept; blend_pipeline = blend_kept;
    }
    pthread_mutex_unlock(&present_tests);
    return 0;
}
// VICTORY_TLS_DIRECT (victory-loader `tls`): a pthread key of the process's own for the title's thread-local reads.
// Under this Wine a thread's gs is the base of its pthread keys' values, so the title's code reads key k's value on
// its thread as gs:[8 * k]; the 64 slots Windows keeps in the thread block lie among the keys (0x1480 is key 656),
// which is why Wine gives none of them out, and a key made here is one nothing else can be given. `op` 0: the key,
// made at the first call with no destructor, plus one (0: none could be made). Tests: `op` 1 sets the calling
// thread's value of it to `value` the system's way, 2 reads it.
struct tls_key_args { u64 op, key, value; };
static pthread_key_t tls_key_made;
static int tls_key_ok;
static void tls_key_make(void) { tls_key_ok = pthread_key_create(&tls_key_made, NULL) == 0; }
static NTSTATUS tls_key(void *p)
{
    struct tls_key_args *a = p;
    static pthread_once_t once = PTHREAD_ONCE_INIT;
    pthread_once(&once, tls_key_make);
    a->key = tls_key_ok ? (u64)tls_key_made + 1 : 0;
    if (tls_key_ok && a->op == 1) pthread_setspecific(tls_key_made, (void *)(uintptr_t)a->value);
    if (tls_key_ok && a->op == 2) a->value = (u64)(uintptr_t)pthread_getspecific(tls_key_made);
    return 0;
}
// VICTORY_METAL_BARRIER_FREE=<groups> (none by default; the plan for concurrent passes 2; the owner lifted the ban on the
// group clamp and the barriers for this test on 18 December): the compute pipelines of programs the list declares
// independent of one another, a group at a time (victory-gpu tells each when it is made: `make_pipeline`, kind 0x800,
// `threads_x` the group's number from 1). Out of the game any barrier makes two kernels that could run at once take
// turns (miron_tools/bench/conc.m: 1.00 ms without one, 2.00 with), and the title sends one after nearly every
// dispatch.
// - A barrier of the title's between two dispatches of one group, with nothing but barriers between them, is not
//   sent (`bf_free`). The barrier before the first dispatch of such a run and the one after its last are sent as
//   before: the run sees all that was before it, and what follows sees all of the run.
// - The clamp of indirect dispatches' groups gathers its jobs through such a barrier, where it stopped at any: the
//   run's indirect dispatches are all clamped by one dispatch of the clamp before the first of them, with its one
//   barrier after it. The clamp itself, its jobs and what each record comes to are as they were.
// What must be true of a group is the list's word, which the bridge does not check: no dispatch of it writes what
// another reads or writes, nor another's indirect arguments. For the last, VICTORY_METAL_BARRIER_FREE_CHECK=1 (tests
// and a first run): after such a run the clamp runs again on the same arguments, with a budget of its own, and the
// records that differ from the first are counted ("arguments changed"; any at all is a stop). (A record the first
// look cut because the command buffer's budget of threads was spent differs too: the second look's budget is
// whole. The budget is 2^27 threads a buffer.)
// With VICTORY_METAL_AB=barrier_free, in every other AB_FRAMES presents. The mesh pull line says the counts.
#define BF_MAX 1024
static struct { u64 handle; int group; } bf_list[BF_MAX];
static _Atomic int bf_n;
static os_unfair_lock bf_lock = OS_UNFAIR_LOCK_INIT;
// Since the mesh pull line before: the title's barriers not sent, the clamp's batches that went through one, the
// longest run of dispatches between two barriers sent with one not sent among them, records clamped again and those
// that differed.
static _Atomic u64 bf_skipped, bf_joined, bf_longest, bf_checked, bf_changed;
// And since the start, for the tests (`bf_count`): barriers not sent, batches gathered through one, records clamped
// again, records that differed.
static _Atomic u64 bf_all[4];
struct bf_count_args { u64 skipped, joined, checked, changed; };
static NTSTATUS bf_count(void *p)
{
    struct bf_count_args *a = p;
    a->skipped = atomic_load(&bf_all[0]); a->joined = atomic_load(&bf_all[1]);
    a->checked = atomic_load(&bf_all[2]); a->changed = atomic_load(&bf_all[3]);
    return 0;
}
static void bf_add(u64 handle, int group)
{
    os_unfair_lock_lock(&bf_lock);
    const int n = atomic_load(&bf_n);
    if (n < BF_MAX && group > 0) { bf_list[n].handle = handle; bf_list[n].group = group; atomic_store(&bf_n, n + 1); }
    os_unfair_lock_unlock(&bf_lock);
}
// The group of the program whose pipeline is `handle`; 0: of none.
static int bf_group(u64 handle)
{
    int group = 0;
    os_unfair_lock_lock(&bf_lock);
    const int n = atomic_load(&bf_n);
    for (int i = 0; i < n && !group; i++) if (bf_list[i].handle == handle) group = bf_list[i].group;
    os_unfair_lock_unlock(&bf_lock);
    return group;
}
static void bf_drop(u64 handle)
{
    if (!atomic_load(&bf_n)) return;
    os_unfair_lock_lock(&bf_lock);
    int n = atomic_load(&bf_n);
    for (int i = 0; i < n; i++) if (bf_list[i].handle == handle) { bf_list[i] = bf_list[--n]; break; }
    atomic_store(&bf_n, n);
    os_unfair_lock_unlock(&bf_lock);
}
static int bf_check(void)
{
    static int on = -1;
    if (on < 0) {
        const char *e = getenv("VICTORY_METAL_BARRIER_FREE_CHECK");
        on = e && strcmp(e, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_BARRIER_FREE_CHECK=1: after a run of a group's dispatches the clamp of their "
                        "groups runs again and what differs is counted (the mesh pull line)\n");
    }
    return on;
}
static void rb_drop(u64 plain);
static void conc_drop(u64 handle)
{
    nb_drop(handle);
    rb_drop(handle);
    skip_drop(handle);
    bf_drop(handle);
    if (!conc_n && !split_n) return;
    os_unfair_lock_lock(&conc_lock);
    for (int i = 0; i < conc_n; i++) if (conc_handles[i] == handle) { conc_handles[i] = conc_handles[--conc_n]; break; }
    for (int i = 0; i < split_n; i++) if (split_handles[i] == handle) { split_handles[i] = split_handles[--split_n]; break; }
    os_unfair_lock_unlock(&conc_lock);
}
// VICTORY_METAL_NOBOUNDS=<title hashes> (victory-gpu `mac_switches::nobounds_list`): each listed compute program's
// pipeline has a second one, of the same container converted without bounds checks, which a dispatch runs in its
// place: always, or with VICTORY_METAL_AB=bounds only in the command buffers begun in a B window (the half is read
// once a command buffer, and its encoders are timed under it). The container is the same, so everything that keeps
// programs by its hash must tell the two apart: the IR cache by its key; the binary archive by the converted
// function. The lists by FNV (VICTORY_METAL_CONCURRENT_PIPES, VICTORY_METAL_SPLIT_FNV, pf_note) hold handles, and only
// the first pipeline has one. Under nb_lock. `nb_chain`: the pipelines whose encoders the "ab bounds" line times.
// VICTORY_METAL_AB=rcp and =loops (with VICTORY_RCP_FAST=1 and VICTORY_LOOP_CONSTANTS): a compute program translated
// with the switch is another container; its pipeline is the second one of the same program's without it, in the
// same table (`ab`: NB_BOUNDS, NB_RCP, NB_LOOPS), and runs in its place in the command buffers begun in a B window.
#define NB_MAX 8192 // (a long drive makes 3,900 compute pipelines, VICTORY_METAL_AB=bounds_all a second of nearly each)
enum { NB_BOUNDS, NB_RCP, NB_LOOPS, NB_NOFENCE, NB_SLOTS, NB_ALL, NB_SLOTS_ALL }; // (`Second` of victory-gpu `mac_switches`)
static struct { u64 plain, title; __strong id<MTLComputePipelineState> pipe; int used, ab; } nb[NB_MAX];
// By the first pipeline's handle, its place in `nb` plus one (open addressing; made again when one goes).
static uint16_t nb_at[4 * NB_MAX];
// The compute programs with no second pipeline, by why (victory-gpu `mac_switches::SecondMade`): the switch changes
// nothing in them, they could not be made, VICTORY_METAL_NOBOUNDS has them, the switch's list leaves them out.
static _Atomic u64 nb_none[4];
static _Atomic u64 nb_first; // first pipelines asked for without bounds checks (VICTORY_METAL_NOBOUNDS_ALL)
static uint32_t nb_hash(u64 handle) { return (uint32_t)((handle >> 4) * 0x9E3779B97F4A7C15ull >> 49); } // of 4 * NB_MAX
static void nb_enter(int i)
{
    uint32_t k = nb_hash(nb[i].plain);
    while (nb_at[k]) k = (k + 1) % (4 * NB_MAX);
    nb_at[k] = (uint16_t)(i + 1);
}
// Of the second pipelines of `handle` of a kind in `kinds` (bits by NB_*), the last kind's, or -1. (A program without
// bounds checks has two in a run whose halves differ by a translation: its own without them, and the other one's.)
static int nb_find(u64 handle, int kinds)
{
    int best = -1;
    for (uint32_t k = nb_hash(handle); nb_at[k]; k = (k + 1) % (4 * NB_MAX)) {
        const int i = nb_at[k] - 1;
        if (nb[i].plain == handle && (kinds >> nb[i].ab & 1) && (best < 0 || nb[i].ab > nb[best].ab)) best = i;
    }
    return best;
}
static _Atomic int nb_n;
static int nb_listed;
static u64 nb_chain[2][8];
static int nb_chain_n[2];
static NSMutableArray *nb_gone; // of released pipelines: kept, a command buffer in flight may still run one
static _Atomic u64 nb_runs;     // dispatches run without bounds checks, since the last line
static os_unfair_lock nb_lock = OS_UNFAIR_LOCK_INIT;
// The pipeline to run for `handle`: its second one if it has one of a kind in `kinds` (bits by NB_*).
static u64 nb_swap(u64 handle, int kinds)
{
    u64 to = handle;
    os_unfair_lock_lock(&nb_lock);
    const int i = nb_find(handle, kinds);
    if (i >= 0) { to = (u64)(uintptr_t)(__bridge void *)nb[i].pipe; nb[i].used = 1; }
    os_unfair_lock_unlock(&nb_lock);
    if (to != handle) atomic_fetch_add(&nb_runs, 1);
    return to;
}
static void nb_drop(u64 handle)
{
    if (!atomic_load(&nb_n) && !nb_chain_n[0] && !nb_chain_n[1]) return;
    os_unfair_lock_lock(&nb_lock);
    int n = atomic_load(&nb_n);
    const int had = n;
    for (int i = 0; i < n;) {
        if (nb[i].plain != handle) { i++; continue; }
        if (!nb_gone) nb_gone = [NSMutableArray new];
        [nb_gone addObject:nb[i].pipe];
        nb[i] = nb[n - 1];
        nb[--n].pipe = nil;
    }
    if (n != had) {
        atomic_store(&nb_n, n);
        memset(nb_at, 0, sizeof nb_at);
        for (int j = 0; j < n; j++) nb_enter(j);
    }
    for (int c = 0; c < 2; c++)
        for (int i = 0; i < nb_chain_n[c]; i++)
            if (nb_chain[c][i] == handle) { nb_chain[c][i] = nb_chain[c][--nb_chain_n[c]]; break; }
    os_unfair_lock_unlock(&nb_lock);
}
// The chain (0 or 1) compute encoders beginning with `handle` are timed as, or -1.
static int nb_chain_of(u64 handle)
{
    int chain = -1;
    os_unfair_lock_lock(&nb_lock);
    for (int c = 0; c < 2; c++)
        for (int i = 0; i < nb_chain_n[c]; i++) if (nb_chain[c][i] == handle) chain = c;
    os_unfair_lock_unlock(&nb_lock);
    return chain;
}
static void nb_chain_add(u64 handle, int chain)
{
    os_unfair_lock_lock(&nb_lock);
    if (nb_chain_n[chain] < 8) nb_chain[chain][nb_chain_n[chain]++] = handle;
    os_unfair_lock_unlock(&nb_lock);
}
// VICTORY_METAL_GPU_TIMES=1: each compute pipeline's FNV by handle, for the chain's lines (a handle made again
// takes its new hash).
#define PFN_MAX 16384
static u64 pf_h[PFN_MAX], pf_fnv[PFN_MAX];
static int pf_n;
static os_unfair_lock pf_lock = OS_UNFAIR_LOCK_INIT;
static void pf_note(u64 handle, u64 fnv)
{
    os_unfair_lock_lock(&pf_lock);
    int i = 0;
    while (i < pf_n && pf_h[i] != handle) i++;
    if (i < PFN_MAX) { pf_h[i] = handle; pf_fnv[i] = fnv; if (i == pf_n) pf_n++; }
    os_unfair_lock_unlock(&pf_lock);
}
static u64 pf_find(u64 handle)
{
    u64 fnv = 0;
    os_unfair_lock_lock(&pf_lock);
    for (int i = 0; i < pf_n; i++) if (pf_h[i] == handle) { fnv = pf_fnv[i]; break; }
    os_unfair_lock_unlock(&pf_lock);
    return fnv;
}

static NTSTATUS make_pipeline(void *p)
{
    struct pipeline_args *a = p;
    // About the pipeline at `handle`, made before: 0x200 and 0x300, its encoders are a chain the "ab bounds" line
    // times; 0x100, its second pipeline, of the same container, without bounds checks (`threads_x` the programs
    // VICTORY_METAL_NOBOUNDS lists, `threads_y` the title's hash of this one).
    if (a->kind == 0x200 || a->kind == 0x300) {
        nb_chain_add(a->handle, a->kind == 0x300);
        a->ok = 1;
        return 0;
    }
    if (a->kind == 0x800) { // of a group of programs independent of one another (VICTORY_METAL_BARRIER_FREE; `threads_x` the group)
        bf_add(a->handle, (int)a->threads_x);
        a->ok = 1;
        return 0;
    }
    if (a->kind == 0x700) { // its encoders are counted apart (VICTORY_METAL_BARRIER_RUNS_OF; `threads_x` the title's hash)
        br_watch(a->handle, a->threads_x);
        a->ok = 1;
        return 0;
    }
    if (a->kind == 0x600) { // its dispatches are left out (VICTORY_METAL_SKIP_DISPATCH)
        skip_add(a->handle);
        a->ok = 1;
        return 0;
    }
    if (a->kind == 0x500) { // a program has no second pipeline: why (`nb_none`)
        atomic_fetch_add(&nb_none[a->threads_x & 3], 1);
        a->ok = 1;
        return 0;
    }
    // 0x400: its second pipeline, of another container (`threads_x` NB_RCP and on, `threads_y` as above; `threads_z`:
    // it too without bounds checks, as the first one's that runs in the other half).
    const int nobounds = a->kind == 0x100, second = a->kind == 0x400, second_ab = second ? (int)a->threads_x : NB_BOUNDS;
    // (Kind 0 with 1 in `threads_x`: a first pipeline without them, VICTORY_METAL_NOBOUNDS_ALL.)
    const int unchecked = nobounds || (a->kind == 0 && a->threads_x == 1 && (msc_compat_flags() & 1)) || (second && a->threads_z && (msc_compat_flags() & 1));
    if (a->kind == 0 && unchecked) atomic_fetch_add(&nb_first, 1);
    const u64 plain = a->handle, title = a->threads_y;
    if (nobounds) nb_listed = (int)a->threads_x;
    // A mask without the checks (VICTORY_METAL_MSC_FLAGS=0x486) builds both alike, under two keys and at two
    // addresses: a comparison of the two would say 0. No program is swapped then.
    if ((nobounds || second_ab == NB_ALL) && !(msc_compat_flags() & 1)) {
        static _Atomic int told;
        if (!atomic_exchange(&told, 1))
            fprintf(stderr, "victory_metal: VICTORY_METAL_NOBOUNDS: NO PROGRAM IS SWAPPED: the mask 0x%llx (VICTORY_METAL_MSC_FLAGS) leaves "
                    "out the bounds checks of every program already; set its bit 1 (0x487)\n", (unsigned long long)msc_compat_flags());
        SAY(a->err, "the converter's mask has no bounds checks to leave out");
        return 0;
    }
    if (a->kind != 0 && !nobounds && !second) {
        SAY(a->err, "pipeline kind %llu: use the graphics entry", a->kind);
        return 0;
    }
    @autoreleasepool {
        u64 t = now_ns();
        NSString *json = nil;
        id<MTLFunction> function = convert(a->dxil, a->len, unchecked, a->err, sizeof(a->err), &json);
        a->convert_us = (now_ns() - t) / 1000;
        if (!function) return 0;
        three(json, "tg_size", &a->threads_x);
        t = now_ns();
        NSError *error = nil;
        id<MTLComputePipelineState> pipeline = nil;
        // VICTORY_METAL_LABELS=1: the pipeline's label is its container's FNV-1a (as the log line below gives it).
        NSString *label = nil;
        if (metal_labels()) {
            u64 lh = 1469598103934665603ull;
            for (u64 i = 0; i < a->len; i++) lh = (lh ^ ((const unsigned char *)(uintptr_t)a->dxil)[i]) * 1099511628211ull;
            label = [NSString stringWithFormat:@"c %016llx", (unsigned long long)lh];
        }
        if (label && !use_binary_archive()) {
            MTLComputePipelineDescriptor *cd = [MTLComputePipelineDescriptor new];
            cd.computeFunction = function;
            cd.label = label;
            pipeline = [device newComputePipelineStateWithDescriptor:cd options:MTLPipelineOptionNone reflection:nil error:&error];
        } else if (use_binary_archive()) {
            MTLComputePipelineDescriptor *cd = [MTLComputePipelineDescriptor new];
            cd.computeFunction = function;
            if (label) cd.label = label;
            pthread_rwlock_rdlock(&archive_lock);
            cd.binaryArchives = arc_all;
            pipeline = [device newComputePipelineStateWithDescriptor:cd options:MTLPipelineOptionFailOnBinaryArchiveMiss reflection:nil error:nil];
            pthread_rwlock_unlock(&archive_lock);
            arc_note(pipeline ? 0 : 1, nil);
            if (!pipeline) {
                cd.binaryArchives = nil;
                pipeline = [device newComputePipelineStateWithDescriptor:cd options:MTLPipelineOptionNone reflection:nil error:&error];
                if (pipeline) {
                    NSError *ae = nil;
                    pthread_rwlock_wrlock(&archive_lock);
                    BOOL added = [binary_archive addComputePipelineFunctionsWithDescriptor:cd error:&ae];
                    arc_added(added, ae, cd);
                    pthread_rwlock_unlock(&archive_lock);
                }
            }
        } else {
            pipeline = [device newComputePipelineStateWithFunction:function error:&error];
        }
        a->build_us = (now_ns() - t) / 1000;
        if (!pipeline) {
            SAY(a->err, "pipeline: %s", error.localizedDescription.UTF8String ?: "?");
            return 0;
        }
        if (nobounds || second) {
            // Never the checked one again, from whatever cache: that would measure nothing.
            if ((u64)(uintptr_t)(__bridge void *)pipeline == plain || pipeline == nil) {
                SAY(a->err, "the first pipeline came back");
                return 0;
            }
            os_unfair_lock_lock(&nb_lock);
            const int at = atomic_load(&nb_n);
            if (at < NB_MAX) {
                nb[at].plain = plain; nb[at].title = title; nb[at].pipe = pipeline; nb[at].used = 0; nb[at].ab = second_ab;
                nb_enter(at);
                atomic_store(&nb_n, at + 1);
            }
            os_unfair_lock_unlock(&nb_lock);
            if (at >= NB_MAX) { SAY(a->err, "more than %d second pipelines", NB_MAX); return 0; }
            if (second) { a->ok = 1; return 0; }
            fprintf(stderr, "victory_metal: VICTORY_METAL_NOBOUNDS: program %016llx: pipeline %#llx with bounds checks, %#llx without (different); "
                    "IR cache keys %.12s and %.12s\n", title, plain, (u64)(uintptr_t)(__bridge void *)pipeline,
                    ir_cache_key(a->dxil, a->len, PLAIN, 0, 0).UTF8String, ir_cache_key(a->dxil, a->len, PLAIN, 0, 1).UTF8String);
            a->ok = 1;
            return 0;
        }
        a->handle = hand_out(pipeline);
        const char *conc_list = getenv("VICTORY_METAL_CONCURRENT_PIPES");
        // (VICTORY_METAL_GPU_TIMES is read once a run: `mesh_count_on`.)
        const int gpu_times = mesh_count_on();
        if (conc_list || gpu_times || error_detail() || metal_labels() || barrier_runs()) {
            u64 h = 1469598103934665603ull;
            for (u64 i = 0; i < a->len; i++) h = (h ^ ((const unsigned char *)(uintptr_t)a->dxil)[i]) * 1099511628211ull;
            // VICTORY_METAL_BARRIER_RUNS=1: the hash by handle for the line of runs of one dispatch.
            if (barrier_runs()) pf_note(a->handle, h);
            // VICTORY_METAL_LABELS=1: the hash by handle for an encoder's label (also when no other switch notes it).
            if (metal_labels() && !gpu_times && !error_detail()) pf_note(a->handle, h);
            // What bounds how many of its threads a core keeps (registers: max threads; group memory: its length).
            if (gpu_times)
                fprintf(stderr, "victory_metal: compute pipeline %#llx dxil %llu bytes fnv %016llx max threads %lu width %lu group memory %lu\n",
                        a->handle, a->len, h, (unsigned long)pipeline.maxTotalThreadsPerThreadgroup,
                        (unsigned long)pipeline.threadExecutionWidth, (unsigned long)pipeline.staticThreadgroupMemoryLength);
            char hex[17];
            snprintf(hex, sizeof hex, "%016llx", h);
            static const char *split_list;
            static dispatch_once_t split_list_once;
            dispatch_once(&split_list_once, ^{ split_list = getenv("VICTORY_METAL_SPLIT_FNV"); });
            // VICTORY_METAL_ERROR_DETAIL=1: the hash by handle for an encoder's signposts.
            if (error_detail() && !gpu_times) pf_note(a->handle, h);
            if (gpu_times) {
                pf_note(a->handle, h);
                if (split_list && strcasestr(split_list, hex) && split_n < 64) {
                    os_unfair_lock_lock(&conc_lock);
                    split_handles[split_n++] = a->handle;
                    os_unfair_lock_unlock(&conc_lock);
                    fprintf(stderr, "victory_metal: pipeline %#llx (fnv %s) starts a chain of one-dispatch encoders (VICTORY_METAL_SPLIT_FNV)\n", a->handle, hex);
                }
            }
            if (conc_list && strcasestr(conc_list, hex) && conc_n < 64) {
                os_unfair_lock_lock(&conc_lock);
                conc_handles[conc_n++] = a->handle;
                os_unfair_lock_unlock(&conc_lock);
                fprintf(stderr, "victory_metal: pipeline %#llx (fnv %s) dispatches concurrently (VICTORY_METAL_CONCURRENT_PIPES)\n", a->handle, hex);
            }
        }
        a->ok = 1;
    }
    return 0;
}

// 12: a render pipeline: kind 1, a vertex and a fragment program; kind 2, a
// mesh and a fragment program (no object stage); kind 3, a vertex, a
// geometry and a fragment program, through the converter's geometry
// emulation (the vertex program as an object function, the geometry
// program as a mesh function). `fragment` may be 0 (depth only). Formats are MTLPixelFormat values; each `blend` word packs
// one target's state: enabled (bit 0), source and destination factors and
// operation for colour (bits 1-5, 6-10, 11-13) and alpha (14-18, 19-23,
// 24-26), and the MTLColorWriteMask (27-30). `topology` is the input
// MTLPrimitiveTopologyClass of a vertex pipeline. `threads` returns a mesh
// program's thread-group size; for kind 3, the vertices an object thread
// group runs (whole triangles whose outputs fit the payload), the input
// triangles a mesh thread group takes and the geometry program's instances.
// A vertex input of an input layout: the converter's name for it (the
// semantic in lower case and its index), MTLVertexFormat, byte offset, the
// title's vertex buffer slot, per instance, instance step rate.
struct vertex_input { char name[40]; u64 format, offset, slot, instanced, step_rate; };
struct graphics_args {
    u64 kind, first, first_len, geometry, geometry_len, fragment, fragment_len;
    u64 colors[8], depth, stencil, samples, alpha_to_coverage, topology, blend[8];
    u64 inputs;
    struct vertex_input input[16];
    u64 ok, handle, threads[3], convert_us, build_us;
    char err[256];
};
// VICTORY_METAL_NOBOUNDS_PS=<title hashes> (series 3's C2; victory-gpu `mac_switches::nobounds_ps`): a render
// pipeline whose pixel program is listed has a second one, made alike with the pixel program converted without
// bounds checks (`make_graphics` with kind bit 0x10, the first's handle in `handle`, the program's hash in
// `threads[0]`), which a draw sets in its place: always, or with VICTORY_METAL_AB=bounds_ps in the command buffers of
// half B (`ab_by_frames`). The container is the same, so the IR cache tells the two apart by its key, as for
// VICTORY_METAL_NOBOUNDS; the binary archive keeps both (another fragment function). By the first's handle, open
// addressing, a slot gone keeps RB_GONE; under rb_lock. Every 5 s a line (`rb_say`).
#define RB_CAP 8192
#define RB_GONE 1ull
static u64 rb_plain[RB_CAP], rb_title[RB_CAP];
static __strong id<MTLRenderPipelineState> rb_pipe[RB_CAP];
static _Atomic int rb_n;             // seconds made (and not gone)
static int rb_used;                  // slots ever taken, gone ones too (taken again first; full at 3/4)
static _Atomic u64 rb_sets, rb_made, rb_said_ns;
static os_unfair_lock rb_lock = OS_UNFAIR_LOCK_INIT;
static uint32_t rb_hash(u64 handle) { return (uint32_t)((handle >> 4) * 0x9E3779B97F4A7C15ull >> 51) % RB_CAP; }
static int rb_add(u64 plain, id<MTLRenderPipelineState> pipe, u64 title)
{
    os_unfair_lock_lock(&rb_lock);
    // Its own slot if it has one; else the first slot gone on its way, taken again; else the empty one at the end
    // (only these count toward the table's 3/4, so a long drive of pipelines made and dropped does not fill it).
    uint32_t k = rb_hash(plain);
    int64_t gone = -1;
    while (rb_plain[k] && rb_plain[k] != plain) {
        if (rb_plain[k] == RB_GONE && gone < 0) gone = k;
        k = (k + 1) % RB_CAP;
    }
    int ok = 1;
    if (!rb_plain[k]) {
        if (gone >= 0) k = (uint32_t)gone;
        else if (rb_used >= RB_CAP / 4 * 3) ok = 0;
        else rb_used++;
        if (ok) atomic_fetch_add(&rb_n, 1);
    }
    if (ok) { rb_plain[k] = plain; rb_pipe[k] = pipe; rb_title[k] = title; }
    os_unfair_lock_unlock(&rb_lock);
    if (ok) atomic_fetch_add(&rb_made, 1);
    return ok;
}
// The pipeline to set for `plain`: its second, if it has one.
static u64 rb_swap(u64 plain)
{
    u64 to = plain;
    os_unfair_lock_lock(&rb_lock);
    for (uint32_t k = rb_hash(plain); rb_plain[k]; k = (k + 1) % RB_CAP) {
        if (rb_plain[k] == plain) { to = (u64)(uintptr_t)(__bridge void *)rb_pipe[k]; break; }
    }
    os_unfair_lock_unlock(&rb_lock);
    if (to != plain) atomic_fetch_add(&rb_sets, 1);
    return to;
}
// The first pipeline goes: its second with it.
static void rb_drop(u64 plain)
{
    if (!atomic_load(&rb_n)) return;
    os_unfair_lock_lock(&rb_lock);
    for (uint32_t k = rb_hash(plain); rb_plain[k]; k = (k + 1) % RB_CAP) {
        if (rb_plain[k] == plain) { rb_plain[k] = RB_GONE; rb_pipe[k] = nil; rb_title[k] = 0; atomic_fetch_sub(&rb_n, 1); break; }
    }
    os_unfair_lock_unlock(&rb_lock);
}
// Every 5 s, from a completed handler: the seconds standing, made and set since.
static void rb_say(void)
{
    const u64 now = now_ns();
    u64 was = atomic_load(&rb_said_ns);
    if (!was) { atomic_compare_exchange_strong(&rb_said_ns, &was, now); return; }
    if (now - was < 5000000000ull || !atomic_compare_exchange_strong(&rb_said_ns, &was, now)) return;
    fprintf(stderr, "victory_metal: nobounds_ps (5 s): render pipelines with a second without the pixel program's bounds checks %d "
            "(made since the last line %llu), set in place of the first %llu times\n",
            atomic_load(&rb_n), atomic_exchange(&rb_made, 0), atomic_exchange(&rb_sets, 0));
}
// VICTORY_WIRE_OVERLAY (victory-gpu `metal/wire_overlay.rs`; from WinMac 0e60f97, GPL-3.0, which names earlier
// GPL-3.0-or-later projects as its source): overhead wires drawn again at the output's size after the temporal upscale.
//
// make_graphics with kind flag WIRE_OVERLAY_KIND builds the title's vertex or mesh program with the coverage fragment
// program below in place of the title's: it tests the scene depth (the nearest of the 4 texels around the pixel, at
// `(position - offset) * scale`; reversed when flags bit 0, else forward with k an absolute bias) and writes a
// coverage weight, faded with view distance near / z when fade > 0. Its arguments are the fragment root arguments
// (buffer 2). K_WIRE_RESOLVE then darkens the upscaled output by the coverage. (Bit 34 is K_BARRIER_BUFFERS in a
// barrier's header: another command's flags, no meeting.)
#define WIRE_OVERLAY_KIND (1ull << 34)

static const char *WIRE_OVERLAY_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct WireIn { float4 pos [[position]]; };\n"
    "struct WireArgs { depth2d<float, access::read> depth; float2 scale; float2 offset;\n"
    "    float k; float near_z; float fade; float weight; uint flags; uint pad; };\n"
    "fragment half4 victory_wire_overlay(WireIn in [[stage_in]], constant WireArgs &a [[buffer(2)]]) {\n"
    "    bool rev = (a.flags & 1u) != 0u;\n"
    "    float2 ip = (in.pos.xy - a.offset) * a.scale - 0.5f;\n"
    "    int2 base = int2(floor(ip));\n"
    "    int2 hi = int2(int(a.depth.get_width()) - 1, int(a.depth.get_height()) - 1);\n"
    "    float nearest = rev ? 0.0f : 1.0f;\n"
    "    for (int i = 0; i < 4; i++) {\n"
    "        uint2 t = uint2(clamp(base + int2(i & 1, i >> 1), int2(0), hi));\n"
    "        float d = a.depth.read(t);\n"
    "        nearest = rev ? max(nearest, d) : min(nearest, d);\n"
    "    }\n"
    "    float z = in.pos.z;\n"
    "    if (rev ? (z * a.k < nearest) : (z > nearest + a.k)) discard_fragment();\n"
    "    float w = a.weight;\n"
    "    if (a.fade > 0.0f && z > 0.0f) w *= saturate((a.fade - a.near_z / z) / (0.5f * a.fade));\n"
    "    return half4(half(w), 0.0h, 0.0h, 0.0h);\n"
    "}\n";

static id<MTLFunction> wire_overlay_fragment(char *err, size_t errlen)
{
    static id<MTLFunction> fn;
    static dispatch_once_t once;
    static char why[200];
    dispatch_once(&once, ^{
        MTLCompileOptions *o = [MTLCompileOptions new];
        o.languageVersion = MTLLanguageVersion3_1;
        NSError *e = nil;
        id<MTLLibrary> lib = [device newLibraryWithSource:@(WIRE_OVERLAY_SOURCE) options:o error:&e];
        fn = lib ? [lib newFunctionWithName:@"victory_wire_overlay"] : nil;
        if (!fn) snprintf(why, sizeof(why), "wire overlay fragment: %s", e.localizedDescription.UTF8String ?: "no function");
    });
    if (!fn) snprintf(err, errlen, "%s", why);
    return fn;
}

// The overlay's render pipeline: `first` (a vertex program, or a mesh program when `mesh`) with the coverage fragment
// program, one R16Float target with additive blending (the caller's colors[0] and blend[0]), no depth. Built directly,
// never through the pipeline archive.
static id<MTLRenderPipelineState> wire_overlay_pipeline(id<MTLFunction> first, int mesh, u64 topology, const u64 threads[3],
                                                        u64 color, u64 blend, char *err, size_t errlen)
{
    id<MTLFunction> fragment = wire_overlay_fragment(err, errlen);
    if (!fragment) return nil;
    NSError *e = nil;
    id<MTLRenderPipelineState> pipeline = nil;
    void (^target)(MTLRenderPipelineColorAttachmentDescriptor *) = ^(MTLRenderPipelineColorAttachmentDescriptor *c) {
        c.pixelFormat = (MTLPixelFormat)color;
        c.blendingEnabled = blend & 1;
        c.sourceRGBBlendFactor = (MTLBlendFactor)(blend >> 1 & 31);
        c.destinationRGBBlendFactor = (MTLBlendFactor)(blend >> 6 & 31);
        c.rgbBlendOperation = (MTLBlendOperation)(blend >> 11 & 7);
        c.sourceAlphaBlendFactor = (MTLBlendFactor)(blend >> 14 & 31);
        c.destinationAlphaBlendFactor = (MTLBlendFactor)(blend >> 19 & 31);
        c.alphaBlendOperation = (MTLBlendOperation)(blend >> 24 & 7);
        c.writeMask = (MTLColorWriteMask)(blend >> 27 & 15);
    };
    if (!mesh) {
        MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
        d.vertexFunction = first;
        d.fragmentFunction = fragment;
        target(d.colorAttachments[0]);
        d.rasterSampleCount = 1;
        d.inputPrimitiveTopology = (MTLPrimitiveTopologyClass)topology;
        pipeline = [device newRenderPipelineStateWithDescriptor:d error:&e];
    } else {
        MTLMeshRenderPipelineDescriptor *d = [MTLMeshRenderPipelineDescriptor new];
        d.meshFunction = first;
        d.fragmentFunction = fragment;
        target(d.colorAttachments[0]);
        d.rasterSampleCount = 1;
        u64 n = threads[0] * (threads[1] ? threads[1] : 1) * (threads[2] ? threads[2] : 1);
        if (n) d.maxTotalThreadsPerMeshThreadgroup = n;
        pipeline = [device newRenderPipelineStateWithMeshDescriptor:d options:MTLPipelineOptionNone reflection:nil error:&e];
    }
    if (!pipeline) snprintf(err, errlen, "wire overlay pipeline: %s", e.localizedDescription.UTF8String ?: "?");
    return pipeline;
}

// K_WIRE_RESOLVE: darkens the output toward the wire colour by the coverage, blending in tone-mapped (Reinhard,
// v / (1 + v)) space so sub-pixel edges against bright linear HDR sky stay smooth after the title's tone mapping. The
// output is a float format (ours after the sharpening: RGBA16Float), or RGB9E5 packed in R32Uint.
static const char *WIRE_RESOLVE_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct P { uint2 size; float gain; float pad; float4 color; };\n"
    "static inline float3 blend_wire(float3 v, float3 target, float c) {\n"
    "    float3 d = min(v, target);\n"
    "    float3 vt = max(v, float3(0.0f));\n"
    "    float3 tv = vt / (1.0f + vt);\n"
    "    float3 td = max(d, float3(0.0f)) / (1.0f + max(d, float3(0.0f)));\n"
    "    float3 tm = mix(tv, min(tv, td), c);\n"
    "    return min(v, tm / max(1.0f - tm, 1e-4f));\n"
    "}\n"
    "static inline float3 unpack_rgb9e5(uint v) {\n"
    "    float s = exp2(float(int(v >> 27u)) - 24.0f);\n"
    "    return float3(float(v & 511u), float((v >> 9u) & 511u), float((v >> 18u) & 511u)) * s;\n"
    "}\n"
    "static inline uint pack_rgb9e5(float3 v) {\n"
    "    float3 c = clamp(select(float3(0.0f), v, isfinite(v)), float3(0.0f), float3(65408.0f));\n"
    "    float max_c = max(c.r, max(c.g, c.b));\n"
    "    int exp_shared = max(-16, (max_c > 0.0f) ? int(floor(log2(max_c))) : -16) + 16;\n"
    "    float denom = exp2(float(exp_shared - 24));\n"
    "    int max_m = int(floor(max_c / denom + 0.5f));\n"
    "    if (max_m == 512) { denom *= 2.0f; exp_shared += 1; }\n"
    "    uint r = min(511u, uint(floor(c.r / denom + 0.5f)));\n"
    "    uint g = min(511u, uint(floor(c.g / denom + 0.5f)));\n"
    "    uint b = min(511u, uint(floor(c.b / denom + 0.5f)));\n"
    "    return r | (g << 9u) | (b << 18u) | (uint(clamp(exp_shared, 0, 31)) << 27u);\n"
    "}\n"
    "kernel void wire_resolve(texture2d<half, access::read> cov [[texture(0)]],\n"
    "    texture2d<float, access::read_write> dst [[texture(1)]], constant P &a [[buffer(0)]],\n"
    "    uint2 p [[thread_position_in_grid]]) {\n"
    "    if (any(p >= a.size)) return;\n"
    "    float c = saturate(float(cov.read(p).r) * a.gain);\n"
    "    if (c <= 0.0f) return;\n"
    "    float4 v = dst.read(p);\n"
    "    v.rgb = blend_wire(v.rgb, a.color.rgb, c);\n"
    "    dst.write(v, p);\n"
    "}\n"
    "kernel void wire_resolve_rgb9e5(texture2d<half, access::read> cov [[texture(0)]],\n"
    "    texture2d<uint, access::read_write> dst [[texture(1)]], constant P &a [[buffer(0)]],\n"
    "    uint2 p [[thread_position_in_grid]]) {\n"
    "    if (any(p >= a.size)) return;\n"
    "    float c = saturate(float(cov.read(p).r) * a.gain);\n"
    "    if (c <= 0.0f) return;\n"
    "    float3 v = unpack_rgb9e5(dst.read(p).r);\n"
    "    v = blend_wire(v, a.color.rgb, c);\n"
    "    dst.write(uint4(pack_rgb9e5(v), 0u, 0u, 0u), p);\n"
    "}\n";

static float wire_f32(u64 bits) { uint32_t b = (uint32_t)bits; float f; memcpy(&f, &b, 4); return f; }

struct wire_resolve_params { uint32_t size[2]; float gain, pad; float color[4]; };

static id<MTLComputePipelineState> wire_resolve_pipeline(int packed)
{
    static id<MTLComputePipelineState> pipelines[2];
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        id<MTLLibrary> lib = [device newLibraryWithSource:@(WIRE_RESOLVE_SOURCE) options:nil error:&e];
        NSString *names[2] = { @"wire_resolve", @"wire_resolve_rgb9e5" };
        for (int i = 0; i < 2; i++) {
            id<MTLFunction> f = [lib newFunctionWithName:names[i]];
            if (f) pipelines[i] = [device newComputePipelineStateWithFunction:f error:&e];
            if (!pipelines[i]) fprintf(stderr, "victory_metal: wire overlay resolve (%s): %s\n", names[i].UTF8String, e.localizedDescription.UTF8String ?: "?");
        }
    });
    return pipelines[packed ? 1 : 0];
}

// K_WIRE_RESOLVE's operands `o`: coverage texture, output texture, width | height << 32, gain | 0, red | green,
// blue | 0 (float bits). Encoded on `compute`; 1 when dispatched.
static int wire_resolve(id<MTLComputeCommandEncoder> compute, id<MTLTexture> cov, id<MTLTexture> dst, const u64 *o)
{
    if (!cov || !dst) return 0;
    // The outputs it knows: RGB9E5 packed in R32Uint (the upscaler's with VICTORY_METAL_UPSCALER_PACK=bits), or a float format.
    const MTLPixelFormat f = dst.pixelFormat;
    // (Not RG11B10Float: the kernel opens the output read_write, which that format has no tier of.)
    if (f != MTLPixelFormatR32Uint && f != MTLPixelFormatRGBA16Float && f != MTLPixelFormatRGBA32Float) {
        static _Atomic int said;
        if (!atomic_exchange(&said, 1)) fprintf(stderr, "victory_metal: wire overlay resolve: an output of format %lu is left as it is\n", (unsigned long)f);
        return 0;
    }
    id<MTLComputePipelineState> pipeline = wire_resolve_pipeline(f == MTLPixelFormatR32Uint);
    if (!pipeline) return 0;
    struct wire_resolve_params wp = {
        { (uint32_t)(o[2] & 0xffffffffull), (uint32_t)(o[2] >> 32) },
        wire_f32(o[3] & 0xffffffffull), 0.0f,
        { wire_f32(o[4] & 0xffffffffull), wire_f32(o[4] >> 32), wire_f32(o[5] & 0xffffffffull), 0.0f },
    };
    [compute setComputePipelineState:pipeline];
    [compute setTexture:cov atIndex:0];
    [compute setTexture:dst atIndex:1];
    [compute setBytes:&wp length:sizeof(wp) atIndex:0];
    [compute dispatchThreadgroups:MTLSizeMake((wp.size[0] + 7) / 8, (wp.size[1] + 7) / 8, 1) threadsPerThreadgroup:MTLSizeMake(8, 8, 1)];
    [compute memoryBarrierWithScope:MTLBarrierScopeTextures];
    return 1;
}

static NTSTATUS make_graphics(void *p)
{
    struct graphics_args *a = p;
    // VICTORY_WIRE_OVERLAY: the title's first program with the coverage fragment program (kind bit 34).
    const int wire = (a->kind & WIRE_OVERLAY_KIND) != 0;
    a->kind &= ~WIRE_OVERLAY_KIND;
    // VICTORY_METAL_NOBOUNDS_PS: a second without the pixel program's bounds checks (kind bit 0x10).
    const int rb_second = (a->kind & 0x10) != 0;
    const u64 rb_of = rb_second ? a->handle : 0, rb_program = rb_second ? a->threads[0] : 0;
    a->kind &= ~(u64)0x10;
    if (rb_second && (!a->fragment || !(msc_compat_flags() & 1))) {
        SAY(a->err, a->fragment ? "the converter's mask has no bounds checks to leave out" : "no pixel program");
        return 0;
    }
    @autoreleasepool {
        u64 t = now_ns();
        NSString *json = nil;
        long vertex_output = 0;
        id<MTLFunction> first = a->kind == 3
            ? convert_as(a->first, a->first_len, EMULATED_VERTEX, &vertex_output, 0, 0, a->err, sizeof(a->err), NULL)
            : convert(a->first, a->first_len, 0, a->err, sizeof(a->err), &json);
        // VICTORY_WIRE_OVERLAY: the title's vertex or mesh program with the coverage fragment program.
        if (wire) {
            if (!first || (a->kind != 1 && a->kind != 2)) {
                if (first) SAY(a->err, "wire overlay: graphics kind %llu", a->kind);
                return 0;
            }
            if (a->kind == 2) three(json, "num_threads", a->threads);
            id<MTLRenderPipelineState> wire_pipeline = wire_overlay_pipeline(first, a->kind == 2, a->topology, a->threads, a->colors[0], a->blend[0], a->err, sizeof(a->err));
            a->convert_us = (now_ns() - t) / 1000;
            if (!wire_pipeline) return 0;
            a->handle = hand_out(wire_pipeline);
            a->ok = 1;
            return 0;
        }
        id<MTLFunction> geometry = first && a->kind == 3
            ? convert_as(a->geometry, a->geometry_len, EMULATED_GEOMETRY, &vertex_output, 0, 0, a->err, sizeof(a->err), &json)
            : nil;
        // Dual-source blending: the first target's blending reads the
        // second source (MTLBlendFactorSource1Color to
        // OneMinusSource1Alpha, 15 to 18).
        static const int factors_at[] = {1, 6, 14, 19};
        int dual = 0;
        for (int i = 0; i < 4 && (a->blend[0] & 1); i++) {
            u64 factor = a->blend[0] >> factors_at[i] & 31;
            dual |= factor >= 15 && factor <= 18;
        }
        id<MTLFunction> fragment = first && (a->kind != 3 || geometry) && a->fragment
            ? convert_as(a->fragment, a->fragment_len, PLAIN, NULL, dual, rb_second, a->err, sizeof(a->err), NULL) : nil;
        a->convert_us = (now_ns() - t) / 1000;
        if (!first || (a->kind == 3 && !geometry) || (a->fragment && !fragment)) return 0;
            t = now_ns();
            NSError *error = nil;
            id<MTLRenderPipelineState> pipeline = nil;
            void (^targets)(MTLRenderPipelineColorAttachmentDescriptorArray *) = ^(MTLRenderPipelineColorAttachmentDescriptorArray *colors) {
                for (int i = 0; i < 8; i++) {
                    if (!a->colors[i]) continue;
                    MTLRenderPipelineColorAttachmentDescriptor *c = colors[i];
                    u64 b = a->blend[i];
                    c.pixelFormat = (MTLPixelFormat)a->colors[i];
                    c.blendingEnabled = b & 1;
                    c.sourceRGBBlendFactor = (MTLBlendFactor)(b >> 1 & 31);
                    c.destinationRGBBlendFactor = (MTLBlendFactor)(b >> 6 & 31);
                    c.rgbBlendOperation = (MTLBlendOperation)(b >> 11 & 7);
                    c.sourceAlphaBlendFactor = (MTLBlendFactor)(b >> 14 & 31);
                    c.destinationAlphaBlendFactor = (MTLBlendFactor)(b >> 19 & 31);
                    c.alphaBlendOperation = (MTLBlendOperation)(b >> 24 & 7);
                    c.writeMask = (MTLColorWriteMask)(b >> 27 & 15);
                }
            };
            if (a->kind == 1) {
                MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
                d.vertexFunction = first;
                d.fragmentFunction = fragment;
                targets(d.colorAttachments);
                d.depthAttachmentPixelFormat = (MTLPixelFormat)a->depth;
                d.stencilAttachmentPixelFormat = (MTLPixelFormat)a->stencil;
                d.rasterSampleCount = a->samples ? a->samples : 1;
                d.alphaToCoverageEnabled = a->alpha_to_coverage != 0;
                d.inputPrimitiveTopology = (MTLPrimitiveTopologyClass)a->topology;
                // An input layout: Metal's vertex fetch, the converter's
                // stage-in attributes from 11, the title's slot s at buffer
                // 6 + s, strides given with each draw's buffers.
                if (a->inputs) {
                    MTLVertexDescriptor *v = [MTLVertexDescriptor vertexDescriptor];
                    for (u64 i = 0; i < a->inputs && i < 16; i++) {
                        const struct vertex_input *e = &a->input[i];
                        char name[41];
                        memcpy(name, e->name, 40);
                        name[40] = 0;
                        long index = vertex_input_index(json, name);
                        if (index < 0) continue;
                        MTLVertexAttributeDescriptor *at = v.attributes[11 + index];
                        at.format = (MTLVertexFormat)e->format;
                        at.offset = e->offset;
                        at.bufferIndex = 6 + e->slot;
                        MTLVertexBufferLayoutDescriptor *l = v.layouts[6 + e->slot];
                        l.stride = MTLBufferLayoutStrideDynamic;
                        if (!e->instanced) {
                            l.stepFunction = MTLVertexStepFunctionPerVertex;
                        } else if (e->step_rate) {
                            l.stepFunction = MTLVertexStepFunctionPerInstance;
                            l.stepRate = e->step_rate;
                        } else {
                            l.stepFunction = MTLVertexStepFunctionConstant;
                            l.stepRate = 0;
                        }
                    }
                    d.vertexDescriptor = v;
                }
                if (arc_with(fragment)) {
                    pthread_rwlock_rdlock(&archive_lock);
                    d.binaryArchives = arc_all;
                    pipeline = [device newRenderPipelineStateWithDescriptor:d options:MTLPipelineOptionFailOnBinaryArchiveMiss reflection:nil error:nil];
                    pthread_rwlock_unlock(&archive_lock);
                    arc_note(pipeline ? 0 : 1, nil);
                    if (!pipeline) {
                        d.binaryArchives = nil;
                        pipeline = [device newRenderPipelineStateWithDescriptor:d error:&error];
                        if (pipeline) {
                            NSError *ae = nil;
                            pthread_rwlock_wrlock(&archive_lock);
                            BOOL added = [binary_archive addRenderPipelineFunctionsWithDescriptor:d error:&ae];
                            arc_added(added, ae, d);
                            pthread_rwlock_unlock(&archive_lock);
                        }
                    }
                } else {
                    pipeline = [device newRenderPipelineStateWithDescriptor:d error:&error];
                }
            } else if (a->kind == 2) {
                three(json, "num_threads", a->threads);
                MTLMeshRenderPipelineDescriptor *d = [MTLMeshRenderPipelineDescriptor new];
                d.meshFunction = first;
                d.fragmentFunction = fragment;
                targets(d.colorAttachments);
                d.depthAttachmentPixelFormat = (MTLPixelFormat)a->depth;
                d.stencilAttachmentPixelFormat = (MTLPixelFormat)a->stencil;
                d.rasterSampleCount = a->samples ? a->samples : 1;
                d.alphaToCoverageEnabled = a->alpha_to_coverage != 0;
                u64 threads = a->threads[0] * (a->threads[1] ? a->threads[1] : 1) * (a->threads[2] ? a->threads[2] : 1);
                if (threads) d.maxTotalThreadsPerMeshThreadgroup = threads;
                if (arc_with(fragment)) {
                    pthread_rwlock_rdlock(&archive_lock);
                    d.binaryArchives = arc_all;
                    pipeline = [device newRenderPipelineStateWithMeshDescriptor:d options:MTLPipelineOptionFailOnBinaryArchiveMiss reflection:nil error:nil];
                    pthread_rwlock_unlock(&archive_lock);
                    arc_note(pipeline ? 0 : 1, nil);
                    if (!pipeline) {
                        d.binaryArchives = nil;
                        pipeline = [device newRenderPipelineStateWithMeshDescriptor:d options:MTLPipelineOptionNone reflection:nil error:&error];
                        if (pipeline) {
                            NSError *ae = nil;
                            pthread_rwlock_wrlock(&archive_lock);
                            BOOL added = [binary_archive addMeshRenderPipelineFunctionsWithDescriptor:d error:&ae];
                            arc_added(added, ae, d);
                            pthread_rwlock_unlock(&archive_lock);
                        }
                    }
                } else {
                    pipeline = [device newRenderPipelineStateWithMeshDescriptor:d options:MTLPipelineOptionNone reflection:nil error:&error];
                }
            } else if (a->kind == 3) {
                long payload = number(json, "max_payload_size_in_bytes", 0);
                long prims = number(json, "max_input_primitives_per_mesh_threadgroup", 0);
                if (vertex_output <= 0 || payload <= 0 || prims <= 0) {
                    SAY(a->err, "geometry emulation sizes: vertex output %ld, payload %ld, primitives %ld", vertex_output, payload, prims);
                    return 0;
                }
                MTLMeshRenderPipelineDescriptor *d = [MTLMeshRenderPipelineDescriptor new];
                d.objectFunction = first;
                d.meshFunction = geometry;
                d.fragmentFunction = fragment;
                targets(d.colorAttachments);
                d.depthAttachmentPixelFormat = (MTLPixelFormat)a->depth;
                d.stencilAttachmentPixelFormat = (MTLPixelFormat)a->stencil;
                d.rasterSampleCount = a->samples ? a->samples : 1;
                d.alphaToCoverageEnabled = a->alpha_to_coverage != 0;
                if (arc_with(fragment)) {
                    pthread_rwlock_rdlock(&archive_lock);
                    d.binaryArchives = arc_all;
                    pipeline = [device newRenderPipelineStateWithMeshDescriptor:d options:MTLPipelineOptionFailOnBinaryArchiveMiss reflection:nil error:nil];
                    pthread_rwlock_unlock(&archive_lock);
                    arc_note(pipeline ? 0 : 1, nil);
                    if (!pipeline) {
                        d.binaryArchives = nil;
                        pipeline = [device newRenderPipelineStateWithMeshDescriptor:d options:MTLPipelineOptionNone reflection:nil error:&error];
                        if (pipeline) {
                            NSError *ae = nil;
                            pthread_rwlock_wrlock(&archive_lock);
                            BOOL added = [binary_archive addMeshRenderPipelineFunctionsWithDescriptor:d error:&ae];
                            arc_added(added, ae, d);
                            pthread_rwlock_unlock(&archive_lock);
                        }
                    }
                } else {
                    pipeline = [device newRenderPipelineStateWithMeshDescriptor:d options:MTLPipelineOptionNone reflection:nil error:&error];
                }
                // Whole triangles: as many as the payload holds and an
                // object thread group runs.
                long most = pipeline ? (long)pipeline.maxTotalThreadsPerObjectThreadgroup : 0;
                long vertices = payload / vertex_output / 3 * 3;
                if (vertices > most / 3 * 3) vertices = most / 3 * 3;
                if (pipeline && vertices < 3) {
                    SAY(a->err, "geometry emulation: a %ld-byte vertex leaves no triangle in %ld payload bytes", vertex_output, payload);
                    return 0;
                }
                a->threads[0] = (u64)vertices;
                a->threads[1] = (u64)prims;
                a->threads[2] = (u64)number(json, "instance_count", 1);
            } else {
                SAY(a->err, "graphics kind %llu unknown", a->kind);
                return 0;
            }
            a->build_us = (now_ns() - t) / 1000;
            if (!pipeline) {
                SAY(a->err, "pipeline: %s", error.localizedDescription.UTF8String ?: "?");
                return 0;
            }
            if (rb_second) {
                // Never the checked one again, from whatever cache: that would measure nothing.
                if ((u64)(uintptr_t)(__bridge void *)pipeline == rb_of) { SAY(a->err, "the first pipeline came back"); return 0; }
                if (!rb_add(rb_of, pipeline, rb_program)) { SAY(a->err, "more than %d second render pipelines", RB_CAP / 4 * 3); return 0; }
                a->handle = 0;
                a->ok = 1;
                return 0;
            }
            a->handle = hand_out(pipeline);
            a->ok = 1;
        }
    return 0;
}

// 13: a depth-stencil state. Compares are MTLCompareFunction values, the
// stencil operations MTLStencilOperation values (front, then back face:
// fail, depth fail, pass, compare).
struct depth_args { u64 compare, write, stencil, front[4], back[4], read_mask, write_mask, ok, handle; };
static NTSTATUS make_depth(void *p)
{
    struct depth_args *a = p;
    @autoreleasepool {
        MTLDepthStencilDescriptor *d = [MTLDepthStencilDescriptor new];
        d.depthCompareFunction = (MTLCompareFunction)a->compare;
        d.depthWriteEnabled = a->write != 0;
        if (a->stencil) {
            MTLStencilDescriptor *faces[2] = {[MTLStencilDescriptor new], [MTLStencilDescriptor new]};
            const u64 *ops[2] = {a->front, a->back};
            for (int f = 0; f < 2; f++) {
                faces[f].stencilFailureOperation = (MTLStencilOperation)ops[f][0];
                faces[f].depthFailureOperation = (MTLStencilOperation)ops[f][1];
                faces[f].depthStencilPassOperation = (MTLStencilOperation)ops[f][2];
                faces[f].stencilCompareFunction = (MTLCompareFunction)ops[f][3];
                faces[f].readMask = (uint32_t)a->read_mask;
                faces[f].writeMask = (uint32_t)a->write_mask;
            }
            d.frontFaceStencil = faces[0];
            d.backFaceStencil = faces[1];
        }
        id<MTLDepthStencilState> state = [device newDepthStencilStateWithDescriptor:d];
        if (!state) return 0;
        a->handle = hand_out(state);
        a->ok = 1;
    }
    return 0;
}

// The command stream: 64-bit words, each command a header word (kind in
// bits 0-15, its length in words, header included, in bits 16-31) and its
// operands. Kinds (crates/victory-gpu/src/metal/stream.rs keeps the same):
enum {
    K_DISPATCH = 1,  // pipeline, resource heap, sampler heap, tlab address, tlab bytes, groups x y z, threads x y z
    K_BARRIER = 2,   // earlier writes are visible to later commands; operands: none, or one to eight textures (the
                     // barrier is for those alone); hints in the header's high half (K_BARRIER_*)
    K_COPY = 3,      // source buffer, source offset, destination buffer, destination offset, bytes
    K_FILL = 4,      // buffer, offset, bytes, byte value
    K_PASS = 5,      // a render pass: 8 colours (texture, level | slice << 16, load | store << 8,
                     // clear red | green << 32, clear blue | alpha << 32, as float bits), depth
                     // (texture, level | slice << 16, load | store << 8, clear depth bits), stencil
                     // (texture, level | slice << 16, load | store << 8, clear value), width,
                     // height, samples, layers. Load: 0 load, 1 clear, 2 don't care. Store: 0
                     // store, 1 don't care. Bit 16 of the depth's actions (K_PASS_DEPTH_READ_ONLY): the
                     // title's depth view is read-only (read by VICTORY_METAL_MERGE_PASSES alone).
    K_END_PASS = 6,  // (nothing)
    K_RENDER_PIPELINE = 7, // pipeline, depth-stencil state (0: none)
    K_RASTER = 8,    // cull, winding, fill, depth bias, slope, clamp (float bits), depth clip mode
    K_VIEWPORTS = 9, // count, then x | y << 32, width | height << 32, near | far << 32 (float bits) each
    K_SCISSORS = 10, // count, then x | y << 32, width | height << 32 each
    K_BLEND_COLOR = 11, // red | green << 32, blue | alpha << 32 (float bits)
    K_STENCIL_REF = 12, // front, back
    K_ARGS = 13,     // stage (0 vertex, 1 fragment, 2 mesh, 3 object), tlab address, tlab bytes, resource heap, sampler heap
    K_DRAW = 14,     // primitive, vertex start, vertex count, instances, base instance
    K_DRAW_INDEXED = 15, // primitive, index count, index type (0 16-bit, 1 32-bit), index buffer,
                     // index offset, instances, base vertex, base instance
    K_DRAW_MESH = 16, // groups x y z, threads per mesh group x y z
    K_UPLOAD = 17,   // buffer, offset, row bytes, image bytes, texture, level, slice, x, y, z, width, height, depth
    K_DOWNLOAD = 18, // texture, level, slice, x, y, z, width, height, depth, buffer, offset, row bytes, image bytes
    K_DRAW_GEOMETRY = 19, // through a kind 3 pipeline: index type (0 none, 1 16-bit, 2 32-bit), index
                     // buffer GPU address, count, instances, first vertex or index, base vertex,
                     // base instance, vertices per object group, triangles per mesh group, instances
                     // of the geometry program
    K_COPY_TEXTURE = 20, // source texture, slice, level, x, y, z, width, height, depth, destination
                     // texture, slice, level, x, y, z
    K_VERTEX_BUFFERS = 22, // count, then per buffer: the title's slot, buffer, offset, stride
    K_INDIRECT = 21, // ExecuteIndirect of one argument: kind (0 draw, 1 indexed draw, 2 dispatch, 3 mesh
                     // dispatch), records buffer, offset, stride, most records, count buffer (0: none),
                     // offset, the most groups in x; then a draw's primitive, an indexed draw's primitive,
                     // index type (0 16-bit, 1 32-bit), index buffer and offset, a dispatch's pipeline,
                     // resource heap, sampler heap, tlab address, tlab bytes, threads x y z, a mesh
                     // dispatch's threads x y z (16 operands in all)
    K_SYNC_DEPTH = 23, // mode (0 u16->d, 1 d->u16, 2 u32->d, 3 d->u32, 4 u8->s, 5 s->u8), src tex, dst tex, w, h
    K_AMBIENT = 24, // pass (0 keep..6 hold, 7 the open sky), uav tex, srv tex, sky tex, gx, gy, gz, const_ptr, const_len
    K_CLEAR_UAV = 25, // mode (0 buf, 1..9 tex), handle, p2, p3, p4, v0|v1, v2|v3
    K_EXPAND_RECTS_INDIRECT = 26, // slot, src_buf, src_off, stride, max_rects, elems_len, elems...
    K_MARGS = 27,    // a draw merge's arguments for the next indirect mesh draw (VICTORY_MERGE_DRAWS): stage, address,
                     // bytes, resource heap, sampler heap, user-data byte offset, user-data dwords, draw-table byte
                     // offset (~0: none), the merged pipeline
    K_PARGS = 28,    // the next mesh draw is a pulled one (VICTORY_METAL_MESH_PULL; the render pipeline set is its pull
                     // variant's, not a mesh pipeline): the compute form's arguments' address, bytes, resource heap,
                     // sampler heap, the byte offsets of the record's and of the scratch ring's address, the compute
                     // pipeline, the bytes of a vertex in the ring, threads x y z, the compute pipeline for a run of
                     // such draws (VICTORY_METAL_PULL_MERGE; 0: none), where the arguments hold the user data (bytes
                     // in, dwords), then for VICTORY_METAL_PULL_REPEATS (0 without it) a hash of the mesh program
                     // and one of its compute form
    K_UPSCALE = 29,  // one upscaling by MetalFX (VICTORY_METAL_UPSCALER=metalfx): colour, depth, motion vector,
                     // exposure (0: none) and output textures, const_ptr, const_len (16 dwords: render w h,
                     // output w h, jitter x y, motion-vector scale x y, flags, pre-exposure, sharpening, the
                     // context's number, largest render w h, largest output w h; then, for what follows the
                     // upscaler, the camera's near and far planes, vertical field of view and the frame's time
                     // in ms as float bits: 20 dwords, of which the upscaling reads the first 16)
    K_WIRE_RESOLVE = 30, // VICTORY_WIRE_OVERLAY (`wire_resolve` below): coverage texture, output texture,
                     // width | height << 32, gain | 0, red | green, blue | 0 (float bits)
};

// Hints in a K_BARRIER header (victory-gpu `Stream::BARRIER_*_BIT`; none: the barrier
// it always was): only textures, or only buffers, were written or are read; no barrier in a compute encoder; none
// in a render pass; in a render pass, before the fragment stage alone.
static const u64 K_BARRIER_TEXTURES = 1ull << 33, K_BARRIER_BUFFERS = 1ull << 34, K_BARRIER_NO_COMPUTE = 1ull << 35,
                 K_BARRIER_NO_RENDER = 1ull << 36, K_BARRIER_FRAGMENT = 1ull << 37;

// VICTORY_METAL_MERGE_PASSES=1 (from macbox-gdk c6b97b8, MACBOX_METAL_MERGE_PASSES there; off unless it is 1 or 2): a
// render pass that continues the one before it in its command buffer stays in that pass's encoder, in place of a
// store, a fence and a load of every target between the two. A pass continues the one before when nothing or only
// barriers lie between them, it has the same targets (textures, levels, slices, size, samples, layers), clears none
// of them and stores what the open one stores (`mp_continues`). The barriers between run in the open pass, as
// barriers recorded inside a pass do. Unlike the other fork's, these are not merged:
// - a pass that needs work of ours before it (indirect draws: their clamps, merged runs and rectangle expansions;
//   pulled mesh draws: their prep and kernels): that work needs a compute encoder, which ends the pass;
// - a pass whose first draw would inherit a viewport or scissor set in the open encoder (a new encoder starts with
//   the whole target; the recording sets both anew in every pass when the title has set any);
// - a pass whose depth view is read-only (K_PASS_DEPTH_READ_ONLY) after one that may write depth: such a pass may
//   sample the depth the pass before wrote, which is in the texture only once that pass's encoder has ended (a
//   memory barrier in a render pass is not one for its targets on Apple GPUs). 2 merges these too, as the other
//   fork does (a measurement: wrong where the pass does sample that depth).
// Counted per 5 s on the VICTORY_METAL_CPU_TIMES line, or on a line of its own without it (`mp_say`).
static const u64 K_PASS_DEPTH_READ_ONLY = 1ull << 16; // in a K_PASS's depth actions (victory-gpu `Stream::pass_reads_depth`)
static const u64 K_PASS_HALF_B = 1ull << 17; // there too, with a depth target or not: VICTORY_METAL_AB=clearpass, half B (`Stream::pass`)
static _Atomic u64 mp_merged, mp_prep, mp_store, mp_state, mp_depth, mp_said_ns;
static int merge_passes_level(void)
{
    static int level = -1;
    if (level < 0) {
        const char *e = getenv("VICTORY_METAL_MERGE_PASSES");
        level = e && !strcmp(e, "1") ? 1 : e && !strcmp(e, "2") ? 2 : 0;
        if (level)
            fprintf(stderr, "victory_metal: VICTORY_METAL_MERGE_PASSES=%d: a render pass continuing the one before (same targets, no "
                    "clear, only barriers between, no pass prep of ours) stays in its encoder%s\n", level,
                    level == 2 ? "; also one whose depth view turns read-only (a measurement)" : "");
    }
    return level;
}
// The light line, every 5 s while the light estimate runs (VICTORY_AMBIENT=estimate), from a completed handler: a
// mark of the time of day for comparing runs, read from the estimate's own buffer as it stands (shared memory the
// GPU writes; a value of a frame ago or a torn one is as good here). Three colours with their luma (0.2126, 0.7152,
// 0.0722): the slow mean of the light visible surfaces send out (`cells[CELLS]`, with its age in seconds); the
// sky dome's mean, 64 texels of it clamped to 8 (`cells[SKY_AT]`, written for this line; "none" until the title
// has drawn the dome with the floor following it, VICTORY_AMBIENT_SKY); the least light made of it
// (`cells[FLOOR_AT]`). With VICTORY_AMBIENT_OPEN also the measure of the open and the share of the picture that looks out
// into it now (`cells[OPEN_AT]`); the least light may be read before or after the open's light is added to it. Nothing
// of the title's is read and nothing changes what is drawn.
static _Atomic u64 light_said_ns;
static void light_say(void)
{
    if (!ambient_cells) return;
    u64 now = now_ns(), last = atomic_load(&light_said_ns);
    if (now - last < 5000000000ull || !atomic_compare_exchange_strong(&light_said_ns, &last, now)) return;
    enum { CELLS = 2304, FLOOR_AT = 2 * CELLS + 1, SKY_AT = 2 * CELLS + 2, OPEN_AT = 2 * CELLS + 3 };
    float mean[4], sky[4], least[4], open[4];
    const float *cells = ambient_cells.contents;
    memcpy(mean, cells + 4 * CELLS, sizeof mean);
    memcpy(least, cells + 4 * FLOOR_AT, sizeof least);
    memcpy(sky, cells + 4 * SKY_AT, sizeof sky);
    memcpy(open, cells + 4 * OPEN_AT, sizeof open);
    #define LUMA(c_) (0.2126 * (double)(c_)[0] + 0.7152 * (double)(c_)[1] + 0.0722 * (double)(c_)[2])
    char dome[96], out[96] = "";
    if (open[3] > 0) snprintf(out, sizeof out, "; the open's measure %.2f (%.0f%% of the picture looks out now)", open[0], 100.0 * open[1]);
    if (sky[3] > 0) snprintf(dome, sizeof dome, "%.4f %.4f %.4f (luma %.4f)", sky[0], sky[1], sky[2], LUMA(sky));
    else snprintf(dome, sizeof dome, "none");
    fprintf(stderr, "victory_metal: light (5 s): the scene's slow mean %.4f %.4f %.4f (luma %.4f, %.1f s old); the sky dome's mean %s; "
            "the least light %.4f %.4f %.4f (luma %.4f)%s\n", mean[0], mean[1], mean[2], LUMA(mean), mean[3], dome, least[0], least[1],
            least[2], LUMA(least), out);
    #undef LUMA
}
// VICTORY_METAL_BARRIER_FREE: the group of the title's dispatch at word `i` of the stream (a K_DISPATCH, or a K_INDIRECT
// of dispatches); 0 for any other command and for a program of no group.
static int bf_group_at(const u64 *w, u64 words, u64 i)
{
    if (i >= words) return 0;
    const u64 l = (w[i] >> 16) & 0xffff, k = w[i] & 0xffff;
    if (!l || i + l > words) return 0;
    if (k == K_DISPATCH && l == 12) return bf_group(w[i + 1]);
    if (k == K_INDIRECT && l == 17 && w[i + 1] == 2) return bf_group(w[i + 9]);
    return 0;
}
// Whether a barrier of the title's that stands after a dispatch of group `g`, with word `i` the command after it,
// is not to be sent: only barriers lie between it and a dispatch of the same group.
static int bf_free(const u64 *w, u64 words, u64 i, int g)
{
    if (!g) return 0;
    while (i < words && (w[i] & 0xffff) == K_BARRIER && ((w[i] >> 16) & 0xffff)) i += (w[i] >> 16) & 0xffff;
    return bf_group_at(w, words, i) == g;
}
static int bpx_same_targets(const u64 *o, const u64 *p, int *clear);
// Whether the pass after the K_END_PASS that ends before word `at` continues the open one (`cur`: its K_PASS
// operands; `vp_set`, `sc_set`: whether the open encoder has a viewport, a scissor set).
static int mp_continues(const u64 *w, u64 words, u64 at, const u64 *cur, int vp_set, int sc_set, int level)
{
    while (at < words) {
        const u64 h = w[at], l = (h >> 16) & 0xffff;
        if ((h & 0xffff) != K_BARRIER || !l || at + l > words) break;
        at += l;
    }
    if (at >= words) return 0;
    const u64 len = (w[at] >> 16) & 0xffff;
    if ((w[at] & 0xffff) != K_PASS || len != 53 || at + len > words) return 0;
    const u64 *o = w + at + 1;
    int clear = 0;
    if (!bpx_same_targets(o, cur, &clear) || clear) return 0;
    for (int q = 0; q < 10; q++) {
        const int i = q < 8 ? 5 * q : q == 8 ? 40 : 44;
        if (o[i] && ((o[i + 2] >> 8) & 0xff) % 2 != ((cur[i + 2] >> 8) & 0xff) % 2) { atomic_fetch_add(&mp_store, 1); return 0; }
    }
    if (level < 2 && o[40] && (o[42] & K_PASS_DEPTH_READ_ONLY) && !(cur[42] & K_PASS_DEPTH_READ_ONLY)) {
        atomic_fetch_add(&mp_depth, 1);
        return 0;
    }
    int vp = 0, sc = 0, drawn = 0;
    for (u64 i = at + len; i < words;) {
        const u64 h = w[i], l = (h >> 16) & 0xffff, k = h & 0xffff;
        if (!l || i + l > words || k == K_END_PASS || k == K_PASS) break;
        if (k == K_INDIRECT || k == K_PARGS || k == K_EXPAND_RECTS_INDIRECT) { atomic_fetch_add(&mp_prep, 1); return 0; }
        if (k == K_VIEWPORTS) vp = 1;
        else if (k == K_SCISSORS) sc = 1;
        else if (!drawn && (k == K_DRAW || k == K_DRAW_INDEXED || k == K_DRAW_MESH || k == K_DRAW_GEOMETRY)) {
            drawn = 1;
            if ((vp_set && !vp) || (sc_set && !sc)) { atomic_fetch_add(&mp_state, 1); return 0; }
        }
        i += l;
    }
    return 1;
}
// VICTORY_METAL_PASS_HOIST (series 3's C3; the plan of series 3, the rules agreed on 17 December): written
// 18 December as `ph_group` and its test entry alone, which the encoding does not call yet (it is to be put into
// K_PASS step by step, each step built and tested). A pass that continues the open one but for the work of ours it
// needs before it (indirect draws' clamps, pulled mesh draws' prep and kernels) ends the encoder today; done for a
// group of such passes at its first pass, the passes would stay in one encoder.
// What ended a group (`ph_found.why`): the stream (no K_END_PASS and K_PASS after it), a pass that does not continue
// the one before, the title's barrier before a pass (with `barriers` 1), the ring's limit, a pass of rectangle
// expansions (K_EXPAND_RECTS_INDIRECT; G1's vertex programs need none, so such a pass is rare and is let be).
enum { PH_STREAM, PH_NOT_CONTINUED, PH_BARRIER, PH_LIMIT, PH_RECTS, PH_WHYS };
// A group: the K_PASS word of its last pass with prep (0: none, no group), the passes it takes after the first, of
// them those with prep, and what ended it.
struct ph_found { u64 end; int passes, hoisted, why; };
// Whether pass `o` (K_PASS operands, its commands from word `at`) may continue the pass before it (`cur`; `vp_set`,
// `sc_set`: whether the encoder will have a viewport, a scissor set): as `mp_continues`, but prep of ours allowed
// (`*prep`: it has some), counting nothing, and a pass of rectangle expansions never (`*why` PH_RECTS).
static int ph_continues(const u64 *w, u64 words, u64 at, const u64 *o, const u64 *cur, int vp_set, int sc_set, int level, int *prep, int *why)
{
    int clear = 0;
    *prep = 0;
    if (!bpx_same_targets(o, cur, &clear) || clear) return 0;
    for (int q = 0; q < 10; q++) {
        const int i = q < 8 ? 5 * q : q == 8 ? 40 : 44;
        if (o[i] && ((o[i + 2] >> 8) & 0xff) % 2 != ((cur[i + 2] >> 8) & 0xff) % 2) return 0;
    }
    if (level < 2 && o[40] && (o[42] & K_PASS_DEPTH_READ_ONLY) && !(cur[42] & K_PASS_DEPTH_READ_ONLY)) return 0;
    int vp = 0, sc = 0, drawn = 0;
    for (u64 i = at; i < words;) {
        const u64 h = w[i], l = (h >> 16) & 0xffff, k = h & 0xffff;
        if (!l || i + l > words || k == K_END_PASS || k == K_PASS) break;
        if (k == K_EXPAND_RECTS_INDIRECT) { *why = PH_RECTS; return 0; }
        if (k == K_INDIRECT || k == K_PARGS) *prep = 1;
        if (k == K_VIEWPORTS) vp = 1;
        else if (k == K_SCISSORS) sc = 1;
        else if (!drawn && (k == K_DRAW || k == K_DRAW_INDEXED || k == K_DRAW_MESH || k == K_DRAW_GEOMETRY || k == K_INDIRECT)) {
            drawn = 1;
            if ((vp_set && !vp) || (sc_set && !sc)) return 0;
        }
        i += l;
    }
    return 1;
}
// The group the pass whose K_PASS operands are `first` and whose commands begin at word `at` would begin: the passes
// after it that continue the one before each (prep of ours allowed), up to the last of them with prep; a pass after
// that without prep continues as today (`mp_continues`). `first_prep`: whether the first pass has prep of its own.
// The group's prep takes one place in the ring, so it is closed before a pass with prep that would make the passes
// with prep times the largest pass of the drive (`pass_max` bytes of the ring; 0, not known yet: no group) more than a
// quarter of the ring (`ring` bytes). `barriers`: 1, a pass with a barrier of the title's before it ends the group;
// 2, the group goes on through it (with VICTORY_METAL_RR_FRAG_WAIT=3 a prep encoder does not wait for the pass
// before it either).
static struct ph_found ph_group(const u64 *w, u64 words, u64 at, const u64 *first, int level, int first_prep, int barriers,
                                u64 pass_max, u64 ring)
{
    struct ph_found f = {0, 0, 0, PH_STREAM};
    const u64 *cur = first;
    int vp = 0, sc = 0, preps = first_prep != 0, passes = 0;
    for (;;) {
        // To the open pass's end, with what it sets.
        while (at < words) {
            const u64 k = w[at] & 0xffff, l = (w[at] >> 16) & 0xffff;
            if (!l || at + l > words || k == K_END_PASS || k == K_PASS) break;
            if (k == K_VIEWPORTS) vp = 1;
            else if (k == K_SCISSORS) sc = 1;
            at += l;
        }
        if (at >= words || (w[at] & 0xffff) != K_END_PASS || !((w[at] >> 16) & 0xffff)) { f.why = PH_STREAM; break; }
        u64 nx = at + ((w[at] >> 16) & 0xffff);
        int barrier = 0;
        while (nx < words && (w[nx] & 0xffff) == K_BARRIER && ((w[nx] >> 16) & 0xffff)) { barrier = 1; nx += (w[nx] >> 16) & 0xffff; }
        if (nx >= words || (w[nx] & 0xffff) != K_PASS || ((w[nx] >> 16) & 0xffff) != 53 || nx + 53 > words) { f.why = PH_STREAM; break; }
        if (barrier && barriers < 2) { f.why = PH_BARRIER; break; }
        const u64 *o = w + nx + 1;
        int prep = 0, why = PH_NOT_CONTINUED;
        if (!ph_continues(w, words, nx + 53, o, cur, vp, sc, level, &prep, &why)) { f.why = why; break; }
        if (prep && (!pass_max || !ring || (u64)(preps + 1) * pass_max > ring / 4)) { f.why = PH_LIMIT; break; }
        passes++;
        if (prep) { preps++; f.end = nx; f.hoisted++; f.passes = passes; }
        cur = o;
        at = nx + 53;
    }
    return f;
}
// For the tests (`ph_test`): `ph_group` of stream `words` (`len` of them) from the K_PASS at word `pass`; with no
// stream (`words` 0), VICTORY_METAL_PASS_HOIST's counts since the start (`ph_all`): groups in `end`, the passes in them
// after the first in `passes`, of those with prep in `hoisted`, the passes the encoding took into a group's encoder
// in `why`; with no stream and `len` 1, in `end` the passes of a group found with the encoder closed (`ph_broken`).
struct ph_test_args { u64 words, len, pass, level, first_prep, barriers, pass_max, ring, end, passes, hoisted, why; };
static _Atomic u64 ph_all[5];
static NTSTATUS ph_test(void *p)
{
    struct ph_test_args *a = p;
    if (!a->words && a->len == 1) { a->end = atomic_load(&ph_all[4]); return 0; }
    if (!a->words) {
        a->end = atomic_load(&ph_all[0]); a->passes = atomic_load(&ph_all[1]); a->hoisted = atomic_load(&ph_all[2]); a->why = atomic_load(&ph_all[3]);
        return 0;
    }
    const u64 *w = (const u64 *)(uintptr_t)a->words;
    if (a->pass + 53 > a->len || (w[a->pass] & 0xffff) != K_PASS || ((w[a->pass] >> 16) & 0xffff) != 53) { a->why = ~0ull; return 0; }
    const struct ph_found f = ph_group(w, a->len, a->pass + 53, w + a->pass + 1, (int)a->level, (int)a->first_prep, (int)a->barriers,
                                       a->pass_max, a->ring);
    a->end = f.end; a->passes = (u64)f.passes; a->hoisted = (u64)f.hoisted; a->why = (u64)f.why;
    return 0;
}
// VICTORY_METAL_PASS_HOIST=1 or =2 (mac, off by default; series 6, C3 of series 3): at a pass that opens a render
// encoder, `ph_group`'s group of the passes after it; the clamps, the mesh pull prep and the kernels made there are
// for the draws of them all (one place in the ring, one fence), and the passes stay in the first one's encoder.
// `barriers` of `ph_group`: 1, a pass with a barrier of the title's before it ends the group; 2, it does not. Acts
// only with VICTORY_METAL_MERGE_PASSES, VICTORY_METAL_RR_FRAG_WAIT=3 and without VICTORY_MERGE_DRAWS (said once if
// not); with VICTORY_METAL_AB=hoist in half B alone (`ab_by_frames`).
// What it gives up: a later pass's prep runs before the earlier passes' draws. With VICTORY_METAL_RR_FRAG_WAIT=3 the
// base's prep encoder after a render pass waits for `gfence` alone (the compute and blit work before the pass before)
// already, not for that pass's draws, so no order the base kept is given up; that no pass of a group writes what a
// later pass's prep reads (indirect records, mesh inputs) is assumed as there, not shown by the commands.
// The ring: `ph_group`'s limit by the largest pass of the drive so far (`ph_largest`, bytes: the GPU's running
// maximum, kept by `pull_say` every 5 s in `ph_pass_max`; none yet: no group; a group's place counts as one pass, so
// the limit only tightens). A command buffer with no pulled draw has no limit: its prep is clamps, in its scratch. A window of `pull_say` with groups and an overflow turns the switch off for the rest of the run
// (`ph_off`, said with the frame and the sizes): such a run does not count.
static int pass_hoist_level(void)
{
    static int level = -1;
    if (level < 0) {
        const char *e = getenv("VICTORY_METAL_PASS_HOIST");
        level = e && !strcmp(e, "1") ? 1 : e && !strcmp(e, "2") ? 2 : 0;
        if (level)
            fprintf(stderr, "victory_metal: VICTORY_METAL_PASS_HOIST=%d: the clamps, mesh pull prep and kernels of the passes that continue a "
                    "pass that opens an encoder run before it, for them all, and the passes stay in its encoder (%s)\n", level,
                    level == 2 ? "through the title's barriers too" : "a barrier of the title's ends the group");
    }
    return level;
}
// Groups made, the passes in them after the first and of those the ones with prep; by what ended them (`ph_ended`),
// and by what kept a pass with prep out of a group that would have been the first's alone (`ph_none`: the limit, a
// barrier, a pass of rectangle expansions); the overflows of the windows with groups (`ph_overflowed`).
static _Atomic u64 ph_groups, ph_passes, ph_hoisted, ph_ended[PH_WHYS], ph_none[PH_WHYS], ph_overflowed, ph_window_groups;
// Passes of a group found with the encoder closed before them (a command inside the group that opens a compute or blit
// encoder, the review of C3): they and the group's passes after them make their prep again.
static _Atomic u64 ph_broken;
static _Atomic u64 ph_pass_max;
static _Atomic int ph_off;
// For the mesh pull line: the counters since the last line, as text (none without the switch).
static int ph_text(char *line, size_t size)
{
    if (!pass_hoist_level()) return 0;
    u64 e[PH_WHYS], n[PH_WHYS];
    for (int i = 0; i < PH_WHYS; i++) { e[i] = atomic_exchange(&ph_ended[i], 0); n[i] = atomic_exchange(&ph_none[i], 0); }
    return snprintf(line, size, "; VICTORY_METAL_PASS_HOIST%s: groups %llu, passes in them after the first %llu (with prep of ours %llu); "
                    "groups ended by the ring's limit %llu, a barrier %llu, a pass of rectangle expansions %llu, otherwise %llu; "
                    "no group for the ring's limit %llu, a barrier %llu, rectangle expansions %llu; the largest pass %.1f MiB; "
                    "overflows in windows with groups %llu; passes of a group whose encoder was closed before them (prep made again) %llu",
                    atomic_load(&ph_off) ? " (off: an overflow)" : "",
                    atomic_exchange(&ph_groups, 0), atomic_exchange(&ph_passes, 0), atomic_exchange(&ph_hoisted, 0),
                    e[PH_LIMIT], e[PH_BARRIER], e[PH_RECTS], e[PH_STREAM] + e[PH_NOT_CONTINUED], n[PH_LIMIT], n[PH_BARRIER], n[PH_RECTS],
                    (double)atomic_load(&ph_pass_max) / 1048576.0, atomic_load(&ph_overflowed), atomic_exchange(&ph_broken, 0));
}
// The counters since the last line, as text (" | " first on the VICTORY_METAL_CPU_TIMES line).
static int mp_text(char *line, size_t size, const char *lead)
{
    return snprintf(line, size, "%spasses merged into the one before %llu (not merged: pass prep of ours %llu, depth turning read-only %llu, "
                    "another store action %llu, a viewport or scissor kept %llu)", lead,
                    atomic_exchange(&mp_merged, 0), atomic_exchange(&mp_prep, 0), atomic_exchange(&mp_depth, 0),
                    atomic_exchange(&mp_store, 0), atomic_exchange(&mp_state, 0));
}
static u64 now_ns(void);
// Every 5 s, from a completed handler, without VICTORY_METAL_CPU_TIMES (with it the counters are on its line).
static void mp_say(void)
{
    static int own = -1;
    if (own < 0) own = merge_passes_level() && !getenv("VICTORY_METAL_CPU_TIMES");
    if (!own) return;
    u64 now = now_ns(), last = atomic_load(&mp_said_ns);
    if (now - last < 5000000000ull || !atomic_compare_exchange_strong(&mp_said_ns, &last, now)) return;
    if (!last) return; // the first window starts here
    char line[320];
    mp_text(line, sizeof line, "");
    fprintf(stderr, "victory_metal: VICTORY_METAL_MERGE_PASSES (5 s): %s\n", line);
}

// Indirect records are clamped on the GPU before they run, as the D3D12
// path clamps them (src/indirect-clamp.hlsl, the same rules): vertex and
// index counts to 2^24, instances to 2^26 vertex instances, groups to
// 65,535 a dimension (x up to `widest`) and 2^20 a dispatch, mesh
// dispatches one-dimensional, and a budget of 2^27 vertex instances or
// threads per command buffer past which records run empty. Records past
// the count run empty too. The clamped records go to the command buffer's
// scratch, 20 bytes each (a budget word first); indirect draws are clamped
// before their render pass, so that nothing comes between its draws.
static const char *CLAMP_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "static uint clamped(device const uint *a, device uint *d, uint kind, uint widest, uint vertices) {\n"
    "    if (kind <= 1 || kind >= 4) {\n"
    "        uint indexed = (kind == 1 || kind == 5) ? 1u : 0u;\n"
    "        uint count = min(a[0], 1u << 24);\n"
    // (Rectangles for a vertex program that makes six vertices of three: VICTORY_METAL_RECT_VERTEX.)
    "        if (kind == 0 && vertices == 1u) count = count / 3u * 6u;\n"
    "        uint instances = min(a[1], (1u << 26) / max(count, 1u));\n"
    "        d[0] = count; d[1] = instances; d[2] = a[2]; d[3] = a[3]; d[4] = indexed ? a[4] : 0;\n"
    "        if (kind >= 4) {\n"
    "            uint gx = (count && instances && vertices) ? (count + vertices - 1u) / vertices : 0u;\n"
    "            d[5] = gx; d[6] = gx ? instances : 0u; d[7] = gx ? 1u : 0u;\n"
    "        }\n"
    "        return count * instances;\n"
    "    }\n"
    "    uint3 g = uint3(a[0], a[1], a[2]);\n"
    "    if (kind == 2) {\n"
    "        g = uint3(g.x <= widest ? g.x : 65535u, min(g.y, 65535u), min(g.z, 65535u));\n"
    "        if ((g.y != 0 && g.x > (1u << 20) / g.y) || (g.z != 0 && g.x * g.y > (1u << 20) / g.z)) g = uint3(0);\n"
    "    } else {\n"
    "#ifdef MESH_N00\n"
    "        g = uint3(min(g.x, 65535u), g.x ? 1u : min(g.y, 1u), g.x ? 1u : min(g.z, 1u));\n"
    "#else\n"
    "        g = uint3(min(g.x, 65535u), min(g.y, 1u), min(g.z, 1u));\n"
    "#endif\n"
    "    }\n"
    "    d[0] = g.x; d[1] = g.y; d[2] = g.z; d[3] = 0; d[4] = 0;\n"
    "    return g.x * g.y * g.z * (kind == 2 ? 64u : 128u);\n"
    "}\n"
    "struct ClampJob {\n"
    "    ulong in_gpu;\n"
    "    ulong count_gpu;\n"
    "    uint out_off, kind, stride, records, counted, widest, vertices, _pad;\n"
    "};\n"
    "kernel void clamp_batch(device const ClampJob *jobs [[buffer(0)]], device atomic_uint *budget [[buffer(1)]],\n"
    "                        device uchar *dest_base [[buffer(2)]], uint tg [[threadgroup_position_in_grid]],\n"
    "                        uint lane [[thread_index_in_threadgroup]]) {\n"
    "    ClampJob r = jobs[tg];\n"
    "    device const uchar *args = (device const uchar *)r.in_gpu;\n"
    "    device const uint *count = (device const uint *)r.count_gpu;\n"
    "    device uint *dest = (device uint *)(dest_base + r.out_off);\n"
    "    threadgroup uint costs[64];\n"
    "    uint walked = r.counted ? min(r.records, count[0]) : r.records;\n"
    "    uint words = r.kind >= 4 ? 8u : 5u;\n"
    "    for (uint tile = 0; tile < (r.records + 63) / 64; tile++) {\n"
    "        uint record = tile * 64 + lane;\n"
    "        device uint *d = dest + record * words;\n"
    "        uint cost = 0;\n"
    "        if (record < walked) cost = clamped((device const uint *)(args + record * r.stride), d, r.kind, r.widest, r.vertices);\n"
    "        else if (record < r.records) {\n"
    "            for (uint j = 0; j < words; j++) d[j] = 0;\n"
    "        }\n"
    "        costs[lane] = cost;\n"
    "        threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "        if (lane == 0 && tile * 64 < walked) {\n"
    "            uint used = atomic_load_explicit(budget, memory_order_relaxed);\n"
    "            uint left = (1u << 27) - min(used, 1u << 27);\n"
    "            uint spent = 0;\n"
    "            for (uint i = 0; i < 64; i++) {\n"
    "                if (costs[i] > left) { costs[i] = 0xffffffffu; left = 0; } else { left -= costs[i]; spent += costs[i]; }\n"
    "            }\n"
    "            if (spent) atomic_fetch_add_explicit(budget, spent, memory_order_relaxed);\n"
    "        }\n"
    "        threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "        if (costs[lane] == 0xffffffffu) {\n"
    "            d[0] = 0;\n"
    "            if (r.kind >= 4) { d[5] = 0; d[6] = 0; d[7] = 0; }\n"
    "        }\n"
    "    }\n"
    "}\n";

// Compute kernels that sync a depth/stencil texture with its compute-writable twin
// (matching crates/victory-gpu/src/twin.rs, including the 16-bit 0x37800080 scale).
// Apple Silicon forbids compute `access::write` on depth/stencil pixel formats, so
// twin -> depth/stencil copies go through a scratch buffer + MTLBlitCommandEncoder
// (with `u16_to_f32_buf` converting R16_UINT -> float32 for upgraded D16 -> Depth32Float).
static const char *SYNC_DEPTH_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "kernel void u16_to_f32_buf(texture2d<uint, access::read> s [[texture(0)]], device float *d [[buffer(0)]], constant uint &stride [[buffer(1)]], uint2 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < s.get_width() && p.y < s.get_height()) d[p.y * stride + p.x] = float(s.read(p).x) * as_type<float>(0x37800080u);\n"
    "}\n"
    "kernel void depth_to_u16(texture2d<float, access::read> s [[texture(0)]], texture2d<uint, access::write> d [[texture(1)]], uint2 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < d.get_width() && p.y < d.get_height()) d.write(uint4(uint(saturate(s.read(p).x) * 65535.0f + 0.5f), 0, 0, 0), p);\n"
    "}\n"
    "kernel void depth_to_u32(texture2d<float, access::read> s [[texture(0)]], texture2d<uint, access::write> d [[texture(1)]], uint2 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < d.get_width() && p.y < d.get_height()) d.write(uint4(as_type<uint>(s.read(p).x), 0, 0, 0), p);\n"
    "}\n"
    "kernel void u8_copy(texture2d<uint, access::read> s [[texture(0)]], texture2d<uint, access::write> d [[texture(1)]], uint2 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < d.get_width() && p.y < d.get_height()) d.write(uint4(s.read(p).x, 0, 0, 0), p);\n"
    "}\n";

static id<MTLComputePipelineState> sync_depth_pipeline(u64 mode)
{
    static id<MTLComputePipelineState> made[4];
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:SYNC_DEPTH_SOURCE] options:nil error:&e];
        static NSString *names[4] = {@"u16_to_f32_buf", @"depth_to_u16", @"depth_to_u32", @"u8_copy"};
        for (int i = 0; i < 4; i++) {
            id<MTLFunction> f = [l newFunctionWithName:names[i]];
            made[i] = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
            if (!made[i]) fprintf(stderr, "victory_metal: sync_depth[%d] failed: %s\n", i, e.localizedDescription.UTF8String ?: "?");
        }
    });
    return mode < 4 ? made[mode] : nil;
}

static id<MTLBuffer> sync_depth_scratch_buf(u64 bytes)
{
    static id<MTLBuffer> buf;
    static u64 cap;
    if (bytes <= cap && buf) return buf;
    u64 want = (bytes + 65535ull) & ~65535ull;
    if (want < (1ull << 20)) want = 1ull << 20;
    id<MTLBuffer> next = lg_buffer(LG_HELPERS, want, MTLResourceStorageModePrivate | MTLResourceHazardTrackingModeUntracked);
    if (!next) return nil;
    lg_sub(LG_HELPERS, buf);
    // The one before may be in the command buffer being encoded (an earlier, smaller use) or in one in flight.
    if (buf) { say_scratch_grown("the depth sync's", buf, want); retire(buf); }
    buf = next;
    cap = want;
    return buf;
}

static id<MTLBuffer> rect_expand_scratch_buf(u64 bytes)
{
    static id<MTLBuffer> buf;
    static u64 cap;
    if (bytes <= cap && buf) return buf;
    u64 want = (bytes + 65535ull) & ~65535ull;
    if (want < (1ull << 20)) want = 1ull << 20;
    id<MTLBuffer> next = lg_buffer(LG_HELPERS, want, MTLResourceStorageModePrivate | MTLResourceHazardTrackingModeUntracked);
    if (!next) return nil;
    lg_sub(LG_HELPERS, buf);
    // The one before may be in the command buffer being encoded (an earlier, smaller use) or in one in flight.
    if (buf) { say_scratch_grown("the rectangles'", buf, want); retire(buf); }
    buf = next;
    cap = want;
    return buf;
}

// Compute kernels for ClearUnorderedAccessViewUint / Float (buffers & 2D/2DArray/3D textures).
static const char *CLEAR_UAV_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct ClearUavArgs { uint4 v; uint x0; uint y0; uint w; uint h; uint slices; uint channels; };\n"
    "kernel void clear_buf_u32(device uint *dst [[buffer(0)]], constant ClearUavArgs &a [[buffer(1)]], uint id [[thread_position_in_grid]]) {\n"
    "    if (id < a.w) { uint ch = max(a.channels, 1u); dst[id] = a.v[id % ch]; }\n"
    "}\n"
    "kernel void clear_tex2d_f(texture2d<float, access::write> d [[texture(0)]], constant ClearUavArgs &a [[buffer(0)]], uint2 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < a.w && p.y < a.h) d.write(as_type<float4>(a.v), uint2(a.x0 + p.x, a.y0 + p.y));\n"
    "}\n"
    "kernel void clear_tex2d_u(texture2d<uint, access::write> d [[texture(0)]], constant ClearUavArgs &a [[buffer(0)]], uint2 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < a.w && p.y < a.h) d.write(a.v, uint2(a.x0 + p.x, a.y0 + p.y));\n"
    "}\n"
    "kernel void clear_tex2d_i(texture2d<int, access::write> d [[texture(0)]], constant ClearUavArgs &a [[buffer(0)]], uint2 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < a.w && p.y < a.h) d.write(as_type<int4>(a.v), uint2(a.x0 + p.x, a.y0 + p.y));\n"
    "}\n"
    "kernel void clear_tex2da_f(texture2d_array<float, access::write> d [[texture(0)]], constant ClearUavArgs &a [[buffer(0)]], uint3 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < a.w && p.y < a.h && p.z < a.slices) d.write(as_type<float4>(a.v), uint2(a.x0 + p.x, a.y0 + p.y), p.z);\n"
    "}\n"
    "kernel void clear_tex2da_u(texture2d_array<uint, access::write> d [[texture(0)]], constant ClearUavArgs &a [[buffer(0)]], uint3 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < a.w && p.y < a.h && p.z < a.slices) d.write(a.v, uint2(a.x0 + p.x, a.y0 + p.y), p.z);\n"
    "}\n"
    "kernel void clear_tex2da_i(texture2d_array<int, access::write> d [[texture(0)]], constant ClearUavArgs &a [[buffer(0)]], uint3 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < a.w && p.y < a.h && p.z < a.slices) d.write(as_type<int4>(a.v), uint2(a.x0 + p.x, a.y0 + p.y), p.z);\n"
    "}\n"
    "kernel void clear_tex3d_f(texture3d<float, access::write> d [[texture(0)]], constant ClearUavArgs &a [[buffer(0)]], uint3 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < a.w && p.y < a.h && p.z < a.slices) d.write(as_type<float4>(a.v), uint3(a.x0 + p.x, a.y0 + p.y, p.z));\n"
    "}\n"
    "kernel void clear_tex3d_u(texture3d<uint, access::write> d [[texture(0)]], constant ClearUavArgs &a [[buffer(0)]], uint3 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < a.w && p.y < a.h && p.z < a.slices) d.write(a.v, uint3(a.x0 + p.x, a.y0 + p.y, p.z));\n"
    "}\n"
    "kernel void clear_tex3d_i(texture3d<int, access::write> d [[texture(0)]], constant ClearUavArgs &a [[buffer(0)]], uint3 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < a.w && p.y < a.h && p.z < a.slices) d.write(as_type<int4>(a.v), uint3(a.x0 + p.x, a.y0 + p.y, p.z));\n"
    "}\n"
    "kernel void scale_tex3d_f(texture3d<float, access::read_write> d [[texture(0)]], constant ClearUavArgs &a [[buffer(0)]], uint3 p [[thread_position_in_grid]]) {\n"
    "    if (p.x < a.w && p.y < a.h && p.z < a.slices) { uint3 c = uint3(a.x0 + p.x, a.y0 + p.y, p.z); d.write(d.read(c) * as_type<float>(a.v.x), c); }\n"
    "}\n";

struct clear_uav_args { uint32_t v[4]; uint32_t x0, y0, w, h, slices, channels; };

static id<MTLComputePipelineState> clear_uav_pipeline(u64 mode)
{
    static id<MTLComputePipelineState> made[11];
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:CLEAR_UAV_SOURCE] options:nil error:&e];
        static NSString *names[11] = {
            @"clear_buf_u32",
            @"clear_tex2d_f", @"clear_tex2d_u", @"clear_tex2d_i",
            @"clear_tex2da_f", @"clear_tex2da_u", @"clear_tex2da_i",
            @"clear_tex3d_f", @"clear_tex3d_u", @"clear_tex3d_i",
            @"scale_tex3d_f"
        };
        for (int i = 0; i < 11; i++) {
            id<MTLFunction> f = [l newFunctionWithName:names[i]];
            made[i] = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
            if (!made[i]) fprintf(stderr, "victory_metal: clear_uav[%d] failed: %s\n", i, e.localizedDescription.UTF8String ?: "?");
        }
    });
    return mode < 11 ? made[mode] : nil;
}

// Compute kernels for GPU-side indirect RECTANGLE_LIST vertex expansion (3 corners -> 6 triangle vertices).
static const char *EXPAND_RECTS_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct RectExpandParams {\n"
    "    uint stride; uint max_rects; uint elems_len; uint indexed; uint src_verts;\n"
    "    uint elem_off[16]; uint elem_kind[16]; uint elem_n[16];\n"
    "};\n"
    "struct RectRewriteParams { uint max_rects; uint is_indexed; };\n"
    "static inline uint elem_bytes(uint k) { return k == 0 ? 4u : ((k == 1 || k == 2 || k == 4) ? 2u : 1u); }\n"
    "static inline float read_comp(const device uchar *p, uint k) {\n"
    "    if (k == 0) { uint u = uint(p[0]) | (uint(p[1]) << 8) | (uint(p[2]) << 16) | (uint(p[3]) << 24); return as_type<float>(u); }\n"
    "    if (k == 1) { ushort u = ushort(p[0]) | (ushort(p[1]) << 8); return float(as_type<half>(u)); }\n"
    "    if (k == 2) { ushort u = ushort(p[0]) | (ushort(p[1]) << 8); return float(u) / 65535.0f; }\n"
    "    if (k == 3) { return float(p[0]) / 255.0f; }\n"
    "    if (k == 4) { short s = as_type<short>(ushort(uint(p[0]) | (uint(p[1]) << 8))); return max(float(s) / 32767.0f, -1.0f); }\n"
    "    char s = as_type<char>(p[0]); return max(float(s) / 127.0f, -1.0f);\n"
    "}\n"
    "static inline void write_comp(device uchar *p, uint k, float v) {\n"
    "    if (k == 0) { uint u = as_type<uint>(v); p[0]=u&255; p[1]=(u>>8)&255; p[2]=(u>>16)&255; p[3]=(u>>24)&255; }\n"
    "    else if (k == 1) { ushort u = as_type<ushort>(half(v)); p[0]=u&255; p[1]=(u>>8)&255; }\n"
    "    else if (k == 2) { ushort u = ushort(rint(clamp(v, 0.0f, 1.0f) * 65535.0f)); p[0]=u&255; p[1]=(u>>8)&255; }\n"
    "    else if (k == 3) { p[0] = uchar(rint(clamp(v, 0.0f, 1.0f) * 255.0f)); }\n"
    "    else if (k == 4) { ushort u = as_type<ushort>(short(rint(clamp(v, -1.0f, 1.0f) * 32767.0f))); p[0]=u&255; p[1]=(u>>8)&255; }\n"
    "    else { p[0] = as_type<uchar>(char(rint(clamp(v, -1.0f, 1.0f) * 127.0f))); }\n"
    "}\n"
    "static inline uint fetch_index(const device uchar *ib, uint idx, uint indexed, int base_v, uint max_v) {\n"
    "    uint raw = (indexed == 2u)\n"
    "        ? (uint(ib[idx*4u]) | (uint(ib[idx*4u+1u]) << 8) | (uint(ib[idx*4u+2u]) << 16) | (uint(ib[idx*4u+3u]) << 24))\n"
    "        : (uint(ib[idx*2u]) | (uint(ib[idx*2u+1u]) << 8));\n"
    "    int v = int(raw) + base_v;\n"
    "    return uint(clamp(v, 0, max(int(max_v) - 1, 0)));\n"
    "}\n"
    "kernel void expand_rects_indirect(\n"
    "    const device uint *args [[buffer(0)]],\n"
    "    const device uchar *src [[buffer(1)]],\n"
    "    device uchar *dst [[buffer(2)]],\n"
    "    constant RectExpandParams &p [[buffer(3)]],\n"
    "    const device uchar *ib [[buffer(4)]],\n"
    "    uint rid [[thread_position_in_grid]]\n"
    ") {\n"
    "    uint rects = min(args[0] / 3u, p.max_rects);\n"
    "    if (rid >= rects || p.stride == 0 || p.src_verts == 0) return;\n"
    "    uint start_i = args[2];\n"
    "    uint v0, v1, v2;\n"
    "    if (p.indexed == 0u) {\n"
    "        uint last = p.src_verts - 1u;\n"
    "        v0 = min(start_i + rid * 3u, last);\n"
    "        v1 = min(v0 + 1u, last);\n"
    "        v2 = min(v0 + 2u, last);\n"
    "    } else {\n"
    "        int bv = as_type<int>(args[3]);\n"
    "        v0 = fetch_index(ib, start_i + rid * 3u, p.indexed, bv, p.src_verts);\n"
    "        v1 = fetch_index(ib, start_i + rid * 3u + 1u, p.indexed, bv, p.src_verts);\n"
    "        v2 = fetch_index(ib, start_i + rid * 3u + 2u, p.indexed, bv, p.src_verts);\n"
    "    }\n"
    "    uint s0 = v0 * p.stride;\n"
    "    uint s1 = v1 * p.stride;\n"
    "    uint s2 = v2 * p.stride;\n"
    "    uint right = 1u;\n"
    "    for (uint e = 0; e < p.elems_len; e++) {\n"
    "        uint k = p.elem_kind[e], off = p.elem_off[e], n = p.elem_n[e];\n"
    "        uint eb = elem_bytes(k);\n"
    "        if (k <= 1u && n >= 2u && off + 2u * eb <= p.stride) {\n"
    "            float2 q0 = float2(read_comp(src + s0 + off, k), read_comp(src + s0 + off + eb, k));\n"
    "            float2 q1 = float2(read_comp(src + s1 + off, k), read_comp(src + s1 + off + eb, k));\n"
    "            float2 q2 = float2(read_comp(src + s2 + off, k), read_comp(src + s2 + off + eb, k));\n"
    "            float d0 = abs(dot(q1 - q0, q2 - q0));\n"
    "            float d1 = abs(dot(q0 - q1, q2 - q1));\n"
    "            float d2 = abs(dot(q0 - q2, q1 - q2));\n"
    "            right = (d0 <= d1 && d0 <= d2) ? 0u : ((d1 <= d2) ? 1u : 2u);\n"
    "            break;\n"
    "        }\n"
    "    }\n"
    "    uint a = (right + 2u) % 3u, b = (right + 1u) % 3u;\n"
    "    uint sv[3] = { s0, s1, s2 };\n"
    "    uint map[6] = { 0u, 1u, 2u, a, b, a };\n"
    "    uint db = rid * 6u * p.stride;\n"
    "    for (uint slot = 0; slot < 6u; slot++) {\n"
    "        uint sp = sv[map[slot]], dp = db + slot * p.stride;\n"
    "        for (uint i = 0; i < p.stride; i++) dst[dp + i] = src[sp + i];\n"
    "    }\n"
    "    uint d5 = db + 5u * p.stride;\n"
    "    for (uint e = 0; e < p.elems_len; e++) {\n"
    "        uint k = p.elem_kind[e], off = p.elem_off[e], n = p.elem_n[e];\n"
    "        uint eb = elem_bytes(k);\n"
    "        uint inside = (off < p.stride) ? ((p.stride - off) / eb) : 0u;\n"
    "        uint cnt = min(n, inside);\n"
    "        for (uint c = 0; c < cnt; c++) {\n"
    "            uint co = off + c * eb;\n"
    "            float va = read_comp(src + sv[a] + co, k);\n"
    "            float vb = read_comp(src + sv[b] + co, k);\n"
    "            float vr = read_comp(src + sv[right] + co, k);\n"
    "            write_comp(dst + d5 + co, k, va + vb - vr);\n"
    "        }\n"
    "    }\n"
    "}\n"
    "kernel void rewrite_rect_indirect(device uint *args [[buffer(0)]], constant RectRewriteParams &rw [[buffer(1)]]) {\n"
    "    uint rects = min(args[0] / 3u, rw.max_rects);\n"
    "    args[0] = rects * 6u;\n"
    "    args[2] = 0u;\n"
    "    if (rw.is_indexed != 0u) args[3] = args[4];\n"
    "}\n";

struct rect_expand_params {
    uint32_t stride, max_rects, elems_len, indexed, src_verts;
    uint32_t elem_off[16], elem_kind[16], elem_n[16];
};
struct rect_rewrite_params { uint32_t max_rects, is_indexed; };

static id<MTLComputePipelineState> expand_rects_pipeline(int rewrite)
{
    static id<MTLComputePipelineState> made[2];
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:EXPAND_RECTS_SOURCE] options:nil error:&e];
        static NSString *names[2] = {@"expand_rects_indirect", @"rewrite_rect_indirect"};
        for (int i = 0; i < 2; i++) {
            id<MTLFunction> f = [l newFunctionWithName:names[i]];
            made[i] = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
            if (!made[i]) fprintf(stderr, "victory_metal: expand_rects[%d] failed: %s\n", i, e.localizedDescription.UTF8String ?: "?");
        }
    });
    return made[rewrite ? 1 : 0];
}

// VICTORY_AMBIENT_KEEP=cell (off by default; E2 of the 17 December bundle, `set::SOURCE`'s KEEP_CELL): each cell of the
// light estimate is the mean of the whole cell, up to 24 x 24 of its texels, not of 25; a texel counts for no more than
// 4, not 20; and a cell goes 15 to 35 % of the way to its new light a frame. One lamp in 25 texels came and went with
// the camera by a pixel. Not in one run with VICTORY_METAL_LIGHT_EVERY=2: both change when the estimate's light moves.
static int ambient_keep_cell(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_AMBIENT_KEEP");
        on = v && strcmp(v, "cell") == 0;
    }
    return on;
}

// Compute kernels for VICTORY_AMBIENT=estimate (exact MSL mirror of ambient_estimate_set.rs::SOURCE).
static const char *AMBIENT_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "constant uint CX = 64u, CY = 36u, CELLS = 2304u, PX = 160u, PY = 90u, FLOOR_AT = 2u * 2304u + 1u, SKY_AT = 2u * 2304u + 2u;\n"
    "struct AmbientSet {\n"
    "    float level; float strength; float radius; float near_z;\n"
    "    float tan_y; float follow; float most; uint width;\n"
    "    uint height; uint flat; float air; uint slices;\n"
    "    float jump; float fresh; float dt; float held;\n"
    "    float mean_part; float turn; float least_part; float most_part;\n"
    "    float sky_gain; float sky_least; float sky_power; float floor_r;\n"
    "    float floor_g; float floor_b; uint sky_width; uint sky_height;\n"
    "    float reflect_least;\n"
    "};\n"
    "static inline float luma(float3 c) { return dot(c, float3(0.2126f, 0.7152f, 0.0722f)); }\n"
    "static inline float3 seen(texture2d<float, access::read> depth, int2 p, float2 size, float near_z, float tan_y) {\n"
    "    int2 c = clamp(p, int2(0, 0), int2(size) - 1);\n"
    "    float d = depth.read(uint2(c)).x;\n"
    "    float z = min(near_z / max(d, 1e-7f), 1000.0f);\n"
    "    float2 ndc = (float2(p) + 0.5f) / size * 2.0f - 1.0f;\n"
    "    return float3(ndc.x * tan_y * size.x / size.y * z, -ndc.y * tan_y * z, z);\n"
    "}\n"
    "static inline float3 unpack9995(uint v) {\n"
    "    return float3(v & 511u, (v >> 9u) & 511u, (v >> 18u) & 511u) * exp2(float(v >> 27u) - 24.0f);\n"
    "}\n"
    "static inline uint pack9995(float3 c) {\n"
    "    c = clamp(c, 0.0f, 65408.0f);\n"
    "    float top = max(c.x, max(c.y, c.z));\n"
    "    int e = clamp(int(floor(log2(max(top, 1e-9f)))) + 16, 0, 31);\n"
    "    float scale = exp2(float(24 - e));\n"
    "    if (top * scale >= 511.5f) { e = min(e + 1, 31); scale = exp2(float(24 - e)); }\n"
    "    uint3 m = min(uint3(c * scale + 0.5f), uint3(511u));\n"
    "    return m.x | (m.y << 9u) | (m.z << 18u) | (uint(e) << 27u);\n"
    "}\n"
    "kernel void ambient_keep(device float4 *cells [[buffer(0)]], constant AmbientSet &s [[buffer(2)]],\n"
    "                         texture2d<float, access::read> radiance [[texture(1)]], uint2 at [[thread_position_in_grid]]) {\n"
    "    if (at.x >= CX || at.y >= CY) return;\n"
    "    float3 sum = float3(0.0f);\n"
    "#if AMBIENT_KEEP_CELL\n"
    "    if (s.width == 0u || s.height == 0u) return;\n"
    "    uint x0 = min(at.x * s.width / CX, s.width - 1u), x1 = min(max(x0 + 1u, (at.x + 1u) * s.width / CX), s.width);\n"
    "    uint y0 = min(at.y * s.height / CY, s.height - 1u), y1 = min(max(y0 + 1u, (at.y + 1u) * s.height / CY), s.height);\n"
    "    uint across = max(1u, (x1 - x0 + 23u) / 24u), down = max(1u, (y1 - y0 + 23u) / 24u), count = 0u;\n"
    "    for (uint y = y0; y < y1; y += down)\n"
    "        for (uint x = x0; x < x1; x += across) {\n"
    "            float3 c = radiance.read(uint2(x, y)).xyz;\n"
    "            bool sane = c.x >= 0.0f && c.y >= 0.0f && c.z >= 0.0f && c.x < 65100.0f && c.y < 65100.0f && c.z < 65100.0f;\n"
    "            if (!sane) c = float3(0.0f);\n"
    "            float peak = max(luma(c), 0.5f * max(c.x, max(c.y, c.z)));\n"
    "            sum += c / max(1.0f, peak / 4.0f);\n"
    "            count++;\n"
    "        }\n"
    "    float3 now = sum / float(count);\n"
    "    float4 was = cells[at.y * CX + at.x];\n"
    "    bool kept = was.w > 0.0f && was.x >= 0.0f && was.y >= 0.0f && was.z >= 0.0f && was.x < 65100.0f && was.y < 65100.0f && was.z < 65100.0f;\n"
    "    if (kept && s.follow < 1.0f) {\n"
    "        float a = max(luma(now), 1e-5f), b = max(luma(was.xyz), 1e-5f);\n"
    "        if (!(s.jump > 0.0f && max(a / b, b / a) > s.jump)) now = mix(was.xyz, now, clamp(s.follow * 3.0f, 0.15f, 0.35f));\n"
    "    }\n"
    "    cells[at.y * CX + at.x] = float4(now, 1.0f);\n"
    "#else\n"
    "    for (uint y = 0; y < 5; y++)\n"
    "        for (uint x = 0; x < 5; x++) {\n"
    "            uint2 p = uint2((float2(at) + (float2(x, y) + 0.5f) / 5.0f) * float2(s.width, s.height) / float2(CX, CY));\n"
    "            p = min(p, uint2(s.width - 1, s.height - 1));\n"
    "            float3 c = radiance.read(p).xyz;\n"
    "            bool sane = c.x >= 0.0f && c.y >= 0.0f && c.z >= 0.0f && c.x < 65100.0f && c.y < 65100.0f && c.z < 65100.0f;\n"
    "            if (!sane) c = float3(0.0f);\n"
    "            sum += c / max(1.0f, luma(c) / 20.0f);\n"
    "        }\n"
    "    cells[at.y * CX + at.x] = float4(sum / 25.0f, 1.0f);\n"
    "#endif\n"
    "}\n"
    "kernel void ambient_mean(device float4 *cells [[buffer(0)]], constant AmbientSet &s [[buffer(2)]],\n"
    "                         texture2d<float, access::read> sky [[texture(2)]]) {\n"
    "    float3 sum = float3(0.0f);\n"
    "    for (uint i = 0; i < CELLS; i++) sum += cells[i].xyz;\n"
    "    float4 was = cells[CELLS];\n"
    "    float3 mean = sum / float(CELLS);\n"
    "    float a = max(luma(mean), 1e-5f), b = max(luma(was.xyz), 1e-5f);\n"
    "    bool jumped = s.jump > 0.0f && max(a / b, b / a) > s.jump;\n"
    "    float age = 0.001f;\n"
    "    if (was.w > 0.0f && !jumped) { age = was.w + s.dt; mean = mix(was.xyz, mean, s.follow); }\n"
    "    cells[CELLS] = float4(mean, age);\n"
    "    float3 least_light = float3(s.floor_r, s.floor_g, s.floor_b);\n"
    "    if (s.sky_gain > 0.0f && s.sky_width > 0 && s.sky_height > 0) {\n"
    "        float3 all = float3(0.0f);\n"
    "        const uint N = 8u;\n"
    "        for (uint y = 0; y < N; y++)\n"
    "            for (uint x = 0; x < N; x++) {\n"
    "                uint2 sp = uint2((x * 2u + 1u) * s.sky_width / (N * 2u), (y * 2u + 1u) * s.sky_height / (N * 2u));\n"
    "                all += clamp(sky.read(sp).xyz, 0.0f, 8.0f);\n"
    "            }\n"
    "        float3 dome = all / float(N * N);\n"
    "        float m = luma(dome);\n"
    // (For the light line, `light_say`, and VICTORY_AMBIENT_OPEN's pass.)
    "        cells[SKY_AT] = float4(dome, 1.0f);\n"
    "        const float3 NIGHT = float3(0.6f, 0.75f, 1.0f);\n"
    "        float3 hue = mix(NIGHT, mix(float3(1.0f), dome / max(m, 1e-6f), 0.5f), saturate(m / 0.05f));\n"
    "        least_light = hue * (s.sky_gain * pow(max(m, 0.0f), s.sky_power) + s.sky_least);\n"
    "    }\n"
    "    cells[FLOOR_AT] = float4(least_light, 1.0f);\n"
    "}\n"
    "kernel void ambient_place(device float4 *cells [[buffer(0)]], constant AmbientSet &s [[buffer(2)]],\n"
    "                          texture2d<float, access::read> depth [[texture(1)]], uint2 at [[thread_position_in_grid]]) {\n"
    "    if (at.x >= CX || at.y >= CY) return;\n"
    "    float2 size = float2(s.width, s.height);\n"
    "    float3 p = seen(depth, int2((float2(at) + 0.5f) * size / float2(CX, CY)), size, s.near_z, s.tan_y);\n"
    "    cells[CELLS + 1u + at.y * CX + at.x] = float4(p, p.z * p.z);\n"
    "}\n"
    // VICTORY_METAL_AMBIENT_OPT (macros; none without it: the code as before): AMBIENT_DEPTH_CACHE, the gather keeps
    // its points' depth for the shading pass; AMBIENT_UNROLL, the cells' loop unrolled by 6 (2,304 = 6 x 384, same
    // order); AMBIENT_RECIP, its two divides as a reciprocal and a reciprocal square root; AMBIENT_SHADE, the same
    // in the shading pass. From the WinMac port (GPL-3.0).
    "kernel void ambient_gather(device const float4 *cells [[buffer(0)]], device float4 *points [[buffer(1)]],\n"
    "#if AMBIENT_DEPTH_CACHE\n"
    "                           device float *sample_z [[buffer(3)]],\n"
    "#endif\n"
    "                           constant AmbientSet &s [[buffer(2)]], texture2d<float, access::read> depth [[texture(1)]],\n"
    "                           uint2 at [[thread_position_in_grid]]) {\n"
    "    if (at.x >= PX || at.y >= PY) return;\n"
    "    float2 size = float2(s.width, s.height);\n"
    "    float3 p = seen(depth, int2((float2(at) + 0.5f) * size / float2(PX, PY)), size, s.near_z, s.tan_y);\n"
    "#if AMBIENT_DEPTH_CACHE\n"
    "    sample_z[at.y * PX + at.x] = p.z;\n"
    "#endif\n"
    "    float r2 = 0.25f + 0.0025f * p.z * p.z;\n"
    "    float whole = 0.0f;\n"
    "    float3 toward = float3(0.0f), light = float3(0.0f), red = float3(0.0f), green = float3(0.0f), blue = float3(0.0f);\n"
    "#if AMBIENT_UNROLL\n"
    "#pragma clang loop unroll_count(6)\n"
    "#endif\n"
    "    for (uint i = 0; i < CELLS; i++) {\n"
    "        float4 c = cells[CELLS + 1u + i];\n"
    "        float3 L = cells[i].xyz;\n"
    "        float3 d = c.xyz - p;\n"
    "        float dd = dot(d, d);\n"
    "#if AMBIENT_RECIP\n"
    "        float w = c.w * fast::divide(1.0f, dd + r2);\n"
    "        float3 dir = d * rsqrt(dd + 0.25f * r2);\n"
    "#else\n"
    "        float w = c.w / (dd + r2);\n"
    "        float3 dir = d / sqrt(dd + 0.25f * r2);\n"
    "#endif\n"
    "        whole += w; toward += w * dir; light += w * L;\n"
    "        red += w * L.x * dir; green += w * L.y * dir; blue += w * L.z * dir;\n"
    "    }\n"
    "    whole = max(whole, 1e-6f); light /= whole; toward /= whole;\n"
    "    uint at0 = (at.y * PX + at.x) * 3u;\n"
    "    points[at0]      = float4(red / whole - light.x * toward, light.x);\n"
    "    points[at0 + 1u] = float4(green / whole - light.y * toward, light.y);\n"
    "    points[at0 + 2u] = float4(blue / whole - light.z * toward, light.z);\n"
    "}\n"
    "kernel void ambient_raise(device const float4 *cells [[buffer(0)]], device const float4 *points [[buffer(1)]],\n"
    "#if AMBIENT_DEPTH_CACHE\n"
    "                          device const float *sample_z [[buffer(3)]],\n"
    "#endif\n"
    "                          constant AmbientSet &s [[buffer(2)]], texture2d<uint, access::read_write> light [[texture(0)]],\n"
    "                          texture2d<float, access::read> depth [[texture(1)]], uint2 at [[thread_position_in_grid]]) {\n"
    "    if (at.x >= s.width || at.y >= s.height) return;\n"
    "    float2 size = float2(s.width, s.height);\n"
    "    int2 p = int2(at);\n"
    "    float4 around = cells[CELLS];\n"
    "    float3 found = around.xyz * s.level;\n"
    "    float open = 1.0f;\n"
    "    if (s.flat == 0u) {\n"
    "        float3 c = seen(depth, p, size, s.near_z, s.tan_y);\n"
    "        float3 l = seen(depth, p + int2(-1, 0), size, s.near_z, s.tan_y);\n"
    "        float3 r = seen(depth, p + int2(1, 0), size, s.near_z, s.tan_y);\n"
    "        float3 u = seen(depth, p + int2(0, -1), size, s.near_z, s.tan_y);\n"
    "        float3 d = seen(depth, p + int2(0, 1), size, s.near_z, s.tan_y);\n"
    "        float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;\n"
    "        float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;\n"
    "        float3 n = normalize(cross(dy, dx) + float3(0.0f, 0.0f, -1e-9f));\n"
    "        if (dot(n, c) > 0.0f) n = -n;\n"
    "        float px = min(s.radius * size.y / (2.0f * s.tan_y * c.z), 128.0f);\n"
    "        float noise = fract(52.9829189f * fract(dot(float2(p), float2(0.06711056f, 0.00583715f))));\n"
    "        if (s.strength > 0.0f && px >= 1.5f && c.z < 400.0f) {\n"
    "            float shut = 0.0f;\n"
    "#if AMBIENT_SHADE\n"
    "            float2 invSize = 1.0f / size;\n"
    "            float xScale = s.tan_y * size.x / size.y;\n"
    "            float invRadius2 = 1.0f / (s.radius * s.radius);\n"
    "#endif\n"
    "            const int N = 12;\n"
    "            for (int i = 0; i < N; i++) {\n"
    "                float a = float(i) * 2.399963f + noise * 6.2831853f;\n"
    "                float2 o = float2(cos(a), sin(a)) * (sqrt((float(i) + 0.5f) / float(N)) * px);\n"
    "#if AMBIENT_SHADE\n"
    "                int2 q = p + int2(round(o));\n"
    "                float raw = depth.read(uint2(clamp(q, int2(0), int2(size) - 1))).x;\n"
    "                float z = min(fast::divide(s.near_z, max(raw, 1e-7f)), 1000.0f);\n"
    "                float2 ndc = (float2(q) + 0.5f) * invSize * 2.0f - 1.0f;\n"
    "                float3 v = float3(ndc.x * xScale * z, -ndc.y * s.tan_y * z, z) - c;\n"
    "#else\n"
    "                float3 v = seen(depth, p + int2(round(o)), size, s.near_z, s.tan_y) - c;\n"
    "#endif\n"
    "                float vv = dot(v, v);\n"
    "                float over = dot(v, n) - 0.004f * c.z - 0.005f;\n"
    "#if AMBIENT_SHADE\n"
    "                shut += max(over, 0.0f) * rsqrt(vv + 1e-6f) * saturate(1.0f - vv * invRadius2);\n"
    "#else\n"
    "                shut += max(over, 0.0f) / sqrt(vv + 1e-6f) * saturate(1.0f - vv / (s.radius * s.radius));\n"
    "#endif\n"
    "            }\n"
    "            open = saturate(1.0f - s.strength * 2.0f * shut / float(N));\n"
    "        }\n"
    "        float2 g = (float2(p) + 0.5f) / size * float2(PX, PY) - 0.5f + (noise - 0.5f) * 0.5f;\n"
    "        int2 g0 = int2(floor(g));\n"
    "        float2 f = g - float2(g0);\n"
    "        float4 sr = float4(0.0f), sg = float4(0.0f), sb = float4(0.0f);\n"
    "#if AMBIENT_SHADE\n"
    "        float invZ = 1.0f / c.z;\n"
    "#endif\n"
    "        float sum = 0.0f;\n"
    "        for (int k = 0; k < 4; k++) {\n"
    "            int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX - 1, PY - 1));\n"
    "#if AMBIENT_DEPTH_CACHE\n"
    "            float z = sample_z[uint(q.y) * PX + uint(q.x)];\n"
    "#else\n"
    "            float z = seen(depth, int2((float2(q) + 0.5f) * size / float2(PX, PY)), size, s.near_z, s.tan_y).z;\n"
    "#endif\n"
    "            float bx = (k & 1) != 0 ? f.x : 1.0f - f.x;\n"
    "            float by = (k >> 1) != 0 ? f.y : 1.0f - f.y;\n"
    "#if AMBIENT_SHADE\n"
    "            float w = fast::divide(bx * by + 1e-3f, 0.02f + abs(z - c.z) * invZ);\n"
    "#else\n"
    "            float w = (bx * by + 1e-3f) / (0.02f + abs(z - c.z) / c.z);\n"
    "#endif\n"
    "            uint at0 = uint(q.y * int(PX) + q.x) * 3u;\n"
    "            sr += w * points[at0]; sg += w * points[at0 + 1u]; sb += w * points[at0 + 2u]; sum += w;\n"
    "        }\n"
    "#if AMBIENT_SHADE\n"
    "        float invSum = 1.0f / sum;\n"
    "        float3 all = float3(sr.w, sg.w, sb.w) * invSum;\n"
    "        float3 lit = all + s.turn * float3(dot(sr.xyz, n), dot(sg.xyz, n), dot(sb.xyz, n)) * invSum;\n"
    "#else\n"
    "        float3 all = float3(sr.w, sg.w, sb.w) / sum;\n"
    "        float3 lit = all + s.turn * float3(dot(sr.xyz, n), dot(sg.xyz, n), dot(sb.xyz, n)) / sum;\n"
    "#endif\n"
    "        lit = clamp(lit, s.least_part * all, s.most_part * all);\n"
    "        found = mix(lit, around.xyz, s.mean_part) * s.level * open;\n"
    "    }\n"
    "    found = max(found, cells[FLOOR_AT].xyz * open);\n"
    "    float3 written = found;\n"
    "    if (s.most > 0.0f) {\n"
    "        float3 was = unpack9995(light.read(at).x);\n"
    "        float bound = s.most;\n"
    "        if (s.fresh > 0.0f) bound = mix(1.0f, s.most, saturate(around.w / s.fresh));\n"
    "        float top = max(luma(found) * bound, 1e-6f);\n"
    "        was *= min(1.0f, top / max(luma(was), 1e-6f));\n"
    "        written = max(was, found);\n"
    "    }\n"
    "    light.write(uint4(pack9995(written), 0u, 0u, 0u), at);\n"
    "}\n"
    "kernel void ambient_air(device const float4 *cells [[buffer(0)]], device const float4 *points [[buffer(1)]],\n"
    "                        constant AmbientSet &s [[buffer(2)]], texture3d<float, access::read_write> scattered [[texture(0)]],\n"
    "                        uint3 at [[thread_position_in_grid]]) {\n"
    "    if (at.x >= s.width || at.y >= s.height || at.z >= s.slices) return;\n"
    "    uint2 q = min(uint2((float2(at.xy) + 0.5f) / float2(s.width, s.height) * float2(PX, PY)), uint2(PX - 1u, PY - 1u));\n"
    "    uint at0 = (q.y * PX + q.x) * 3u;\n"
    "    float3 seen_there = float3(points[at0].w, points[at0 + 1u].w, points[at0 + 2u].w);\n"
    "    float away = float(at.z) / float(s.slices);\n"
    "    float cap = s.air * max(mix(luma(cells[CELLS].xyz), luma(seen_there), away), luma(cells[FLOOR_AT].xyz));\n"
    "    float4 c = scattered.read(at);\n"
    "    float has = luma(c.xyz);\n"
    "    if (has > cap) scattered.write(float4(c.xyz * (cap / has), c.w), at);\n"
    "}\n"
    "kernel void ambient_hold(device const float4 *cells [[buffer(0)]], device const float4 *points [[buffer(1)]],\n"
    "                         constant AmbientSet &s [[buffer(2)]], texture2d<uint, access::read_write> light [[texture(0)]],\n"
    "                         uint2 at [[thread_position_in_grid]]) {\n"
    "    if (at.x >= s.width || at.y >= s.height) return;\n"
    "    uint2 q = min(uint2((float2(at) + 0.5f) / float2(s.width, s.height) * float2(PX, PY)), uint2(PX - 1u, PY - 1u));\n"
    "    uint at0 = (q.y * PX + q.x) * 3u;\n"
    "    float3 seen_there = float3(points[at0].w, points[at0 + 1u].w, points[at0 + 2u].w);\n"
    "    float cap = max(luma(mix(seen_there, cells[CELLS].xyz, s.mean_part)) * s.level, luma(cells[FLOOR_AT].xyz)) * s.held;\n"
    "    float3 there = unpack9995(light.read(at).x);\n"
    "    float has = luma(there);\n"
    "    if (has > cap) {\n"
    "        light.write(uint4(pack9995(there * (cap / has)), 0u, 0u, 0u), at);\n"
    "    } else if (s.reflect_least > 0.0f) {\n"
    "        float3 around = mix(seen_there, cells[CELLS].xyz, s.mean_part) * s.level;\n"
    "        if (luma(around) < luma(cells[FLOOR_AT].xyz)) around = cells[FLOOR_AT].xyz;\n"
    "        float3 least = around * s.reflect_least;\n"
    "        if (has < luma(least)) light.write(uint4(pack9995(least), 0u, 0u, 0u), at);\n"
    "    }\n"
    "}\n";

// VICTORY_AMBIENT_OPEN (off by default; `ambient_estimate.rs` puts pass 7 into the stream only with it): the open sky's
// light. The floor follows the sky by levels chosen in rooms, and by day out of doors it leaves what the sun does not
// reach near black. One thread looks at 24 x 12 points of the scene's depth (reversed), counts those nothing was drawn
// at or that lie further off than `far` metres, and moves a measure between 0 (a room) and 1 (out of doors): up by a
// share of the way, down by a step at most. gain * measure * the dome's mean is then added to the floor's light
// (`cells[FLOOR_AT]`), once for each floor the mean's pass wrote (it writes 1 behind it, this one 2), so that the
// shading, the air's bound and the reflections' hold have it with no change of their own. A source of its own: the
// other passes' is as without the switch. From larp-macos 53ccf413 (crates/larp-gpu/src/ambient_set.rs `open_source`,
// GPL-3.0-or-later; there it is a term beside the estimate and the floor, here a part of the floor).
static const char *AMBIENT_OPEN_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "constant uint CELLS = 2304u, FLOOR_AT = 2u * CELLS + 1u, SKY_AT = 2u * CELLS + 2u, OPEN_AT = 2u * CELLS + 3u;\n"
    "struct OpenSet { uint width; uint height; float near_z; float least; float full; float far; float up; float down; float gain; };\n"
    // (By comparisons: what is no number counts as 0.)
    "static inline float above(float v) { return v > 0.0f ? v : 0.0f; }\n"
    "kernel void ambient_open(device float4 *cells [[buffer(0)]], constant OpenSet &s [[buffer(2)]],\n"
    "                         texture2d<float, access::read> depth [[texture(1)]]) {\n"
    "    const uint NX = 24u, NY = 12u;\n"
    "    uint out = 0u;\n"
    "    for (uint y = 0; y < NY; y++)\n"
    "        for (uint x = 0; x < NX; x++) {\n"
    "            float d = depth.read(uint2((x * 2u + 1u) * s.width / (NX * 2u), (y * 2u + 1u) * s.height / (NY * 2u))).x;\n"
    "            if (s.near_z / max(d, 1e-7f) > s.far) out++;\n"
    "        }\n"
    "    float want = saturate((float(out) / float(NX * NY) - s.least) / max(s.full - s.least, 1e-3f));\n"
    "    float was = min(above(cells[OPEN_AT].x), 1.0f);\n"
    "    float now = want > was ? was + (want - was) * s.up : max(want, was - s.down);\n"
    "    cells[OPEN_AT] = float4(now, float(out) / float(NX * NY), 0.0f, 1.0f);\n"
    "    float4 least_light = cells[FLOOR_AT], sky = cells[SKY_AT];\n"
    "    if (least_light.w != 1.0f || !(sky.w > 0.0f)) return;\n"
    "    float3 dome = float3(above(sky.x), above(sky.y), above(sky.z));\n"
    "    float m = dot(dome, float3(0.2126f, 0.7152f, 0.0722f));\n"
    "    float3 hue = mix(float3(1.0f), dome / max(m, 1e-6f), 0.5f);\n"
    "    cells[FLOOR_AT] = float4(least_light.xyz + hue * (s.gain * now * m), 2.0f);\n"
    "}\n";
static id<MTLComputePipelineState> ambient_open_pipeline(void)
{
    static id<MTLComputePipelineState> made;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:AMBIENT_OPEN_SOURCE] options:nil error:&e];
        id<MTLFunction> f = [l newFunctionWithName:@"ambient_open"];
        made = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
        if (!made) fprintf(stderr, "victory_metal: VICTORY_AMBIENT_OPEN: NOT applied, its pass did not build: %s\n", e.localizedDescription.UTF8String ?: "?");
    });
    return made;
}

// VICTORY_METAL_AMBIENT_OPT=<recip,shade,unroll,large,depth,g84 or all> (off by default; VICTORY_AMBIENT=estimate's
// kernels): recip, shade, unroll, depth: the macros of AMBIENT_SOURCE (depth: the gather keeps its points' depth in
// `ambient_depth` and the shading pass right after it reads them there); large: the shading pass in 32x32 groups
// (where the pipeline allows 1024 threads); g84: the gather in 8x4 groups, not 8x2 (16 threads: half a SIMD). The
// first five from the WinMac port (GPL-3.0); g84 ours. Read once.
enum { AO_RECIP = 1, AO_SHADE = 2, AO_UNROLL = 4, AO_LARGE = 8, AO_DEPTH = 16, AO_G84 = 32 };
static int light_every(void);
static unsigned ambient_opt(void)
{
    static int v = -1;
    if (v < 0) {
        const char *e = getenv("VICTORY_METAL_AMBIENT_OPT");
        unsigned bits = 0;
        if (e && *e) {
            static const char *const names[] = {"recip", "shade", "unroll", "large", "depth", "g84"};
            if (strcmp(e, "all") == 0) bits = 63;
            else
                for (int i = 0; i < 6; i++) {
                    const char *at = strstr(e, names[i]);
                    const size_t n = strlen(names[i]);
                    if (at && (at == e || at[-1] == ',') && (at[n] == 0 || at[n] == ',')) bits |= 1u << i;
                }
        }
        // (VICTORY_METAL_LIGHT_EVERY=2 weighs a frame's points by the depth they were gathered at: kept in every
        // frame, so that the halves of its A/B differ by the gathering alone.)
        if (light_every()) bits |= AO_DEPTH;
        v = (int)bits;
    }
    return (unsigned)v;
}
static id<MTLComputePipelineState> ambient_pipeline(u64 pass)
{
    static id<MTLComputePipelineState> made[7];
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        ambient_cells = lg_buffer(LG_HELPERS, (2 * 2304 + 4) * 16, MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked);
        ambient_points = lg_buffer(LG_HELPERS, 160 * 90 * 48, MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked);
        if (ambient_cells) memset(ambient_cells.contents, 0, ambient_cells.length);
        if (ambient_points) memset(ambient_points.contents, 0, ambient_points.length);
        NSError *e = nil;
        // VICTORY_METAL_AMBIENT_OPT: the macros (options of the default math mode, as nil gives); without it nil.
        const unsigned opt = ambient_opt();
        MTLCompileOptions *co = nil;
        if ((opt & (AO_RECIP | AO_SHADE | AO_UNROLL)) || ambient_keep_cell()) {
            co = [MTLCompileOptions new];
            co.preprocessorMacros = @{@"AMBIENT_RECIP": @((opt & AO_RECIP) ? 1 : 0), @"AMBIENT_SHADE": @((opt & AO_SHADE) ? 1 : 0),
                                      @"AMBIENT_UNROLL": @((opt & AO_UNROLL) ? 1 : 0), @"AMBIENT_KEEP_CELL": @(ambient_keep_cell())};
        }
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:AMBIENT_SOURCE] options:co error:&e];
        if (!l) fprintf(stderr, "victory_metal: ambient library failed: %s\n", e.localizedDescription.UTF8String ?: "?");
        static NSString *names[7] = {@"ambient_keep", @"ambient_mean", @"ambient_place", @"ambient_gather", @"ambient_raise", @"ambient_air", @"ambient_hold"};
        for (int i = 0; i < 7; i++) {
            id<MTLFunction> f = [l newFunctionWithName:names[i]];
            made[i] = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
            if (!made[i]) fprintf(stderr, "victory_metal: ambient[%d] failed: %s\n", i, e.localizedDescription.UTF8String ?: "?");
        }
        if ((opt & AO_LARGE) && made[4]) ambient_large_groups = made[4].maxTotalThreadsPerThreadgroup >= 1024;
        if ((opt & AO_DEPTH) && made[3] && made[4]) {
            MTLCompileOptions *cc = [MTLCompileOptions new];
            NSMutableDictionary *macros = co ? [co.preprocessorMacros mutableCopy] : [NSMutableDictionary dictionary];
            macros[@"AMBIENT_DEPTH_CACHE"] = @1;
            cc.preprocessorMacros = macros;
            id<MTLLibrary> cached = [device newLibraryWithSource:[NSString stringWithUTF8String:AMBIENT_SOURCE] options:cc error:&e];
            id<MTLFunction> gather = [cached newFunctionWithName:names[3]];
            id<MTLFunction> raise = [cached newFunctionWithName:names[4]];
            if (gather && raise) {
                ambient_cached_gather = [device newComputePipelineStateWithFunction:gather error:&e];
                ambient_cached_raise = [device newComputePipelineStateWithFunction:raise error:&e];
                if (ambient_cached_gather && ambient_cached_raise &&
                    (!ambient_large_groups || ambient_cached_raise.maxTotalThreadsPerThreadgroup >= 1024))
                    ambient_depth = lg_buffer(LG_HELPERS, 160 * 90 * sizeof(float), MTLResourceStorageModePrivate);
            }
            if (!ambient_depth) fprintf(stderr, "victory_metal: VICTORY_METAL_AMBIENT_OPT: no depth cache, the passes as before\n");
        }
        if (opt)
            fprintf(stderr, "victory_metal: VICTORY_METAL_AMBIENT_OPT:%s%s%s%s%s%s\n", (opt & AO_RECIP) ? " recip" : "",
                    (opt & AO_SHADE) ? " shade" : "", (opt & AO_UNROLL) ? " unroll" : "",
                    ambient_large_groups ? " large (shading 32x32)" : (opt & AO_LARGE) ? " large refused (8x8)" : "",
                    ambient_depth ? " depth (cache)" : "", (opt & AO_G84) ? " g84 (gather 8x4)" : "");
    });
    return pass < 7 ? made[pass] : pass == 7 ? ambient_open_pipeline() : nil;
}

// VICTORY_METAL_UPSCALER=metalfx (K_UPSCALE): MetalFX's temporal upscaler in place of the title's FidelityFX one, then
// a sharpening pass from the upscaler's picture (RGBA16Float) into the title's output. The sharpening is AMD's RCAS with the taps
// taken through a hue-preserving Reinhard curve for linear HDR, as vodka-macos has it (mathiash98/vodka-macos e64c6ae,
// crates/larp-gpu/src/sharpen.rs, GPL-3). up_made: what the upscaler was made for (colour size, output size, the four
// formats, exposure found by itself, input content sizes). Command buffers do not retain what they use, so an
// upscaler and a picture replaced are held until the GPU is past them (`retire`; before, they were kept for good, one
// more with every change of a size or format).
// Making an upscaler takes seconds (about 4 on an M1 Max under Rosetta), so it is made on another thread (up_state: 0
// none asked for, 1 being made, 2 made, 3 refused; up_lock guards these); until it is there, and if MetalFX
// refuses, the title's picture is enlarged by a plain bilinear pass, so the output is always written.
static id<MTLFXTemporalScaler> up_scaler;
static id<MTLTexture> up_scratch;
static u64 up_ledger; // what the ledger counts for up_scaler and up_scratch (under up_lock)
static u64 up_made[10], up_context;
static int up_content, up_state;
static void *up_last;
static os_unfair_lock up_lock = OS_UNFAIR_LOCK_INIT;

static const char *UPSCALE_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "struct K { uint w; uint h; float strength; uint hdr; float sx; float sy; };\n"
    "static float3 sane(float3 c) { return select(float3(0.0f), min(c, float3(65000.0f)), c > float3(0.0f)); }\n"
    "static float max3(float3 v) { return max(v.r, max(v.g, v.b)); }\n"
    "static float luma(float3 c) { return 0.25f * c.r + 0.5f * c.g + 0.25f * c.b; }\n"
    "static float3 to_work(float3 c, bool hdr) {\n"
    "    if (!hdr) return saturate(c);\n"
    "    float m = max3(c);\n"
    "    float tm = sqrt(m / (1.0f + m));\n"
    "    return m > 1e-6f ? c * (tm / m) : float3(0.0f);\n"
    "}\n"
    "static float3 from_work(float3 t, float max_linear, bool hdr) {\n"
    "    if (!hdr) return saturate(t);\n"
    "    t = max(t, float3(0.0f));\n"
    "    float tm = max3(t);\n"
    "    if (tm <= 1e-6f) return float3(0.0f);\n"
    "    float u = min(tm, 0.9999f);\n"
    "    float u2 = u * u;\n"
    "    float m = u2 / max(1.0f - u2, 1e-4f);\n"
    "    m = min(m, max_linear * 1.25f + 0.25f);\n"
    "    return t * (m / tm);\n"
    "}\n"
    "static inline uint pack9995_log(float3 c) {\n"
    "    c = clamp(c, 0.0f, 65408.0f);\n"
    "    float top = max(c.x, max(c.y, c.z));\n"
    "    int e = clamp(int(floor(log2(max(top, 1e-9f)))) + 16, 0, 31);\n"
    "    float scale = exp2(float(24 - e));\n"
    "    if (top * scale >= 511.5f) { e = min(e + 1, 31); scale = exp2(float(24 - e)); }\n"
    "    uint3 m = min(uint3(c * scale + 0.5f), uint3(511u));\n"
    "    return m.x | (m.y << 9u) | (m.z << 18u) | (uint(e) << 27u);\n"
    "}\n"
    // VICTORY_METAL_UPSCALER_PACK=bits (off by default; a review's finding): the same word with the exponent read
    // from the number's own bits and the scale made of bits, where pack9995_log takes a logarithm and two powers for
    // every pixel. (max(top, 1e-9) is a normal number, so its exponent field less 127 is floor(log2) of it; the
    // scale's exponent, 24 - e, is -7 to 24.) The words differ only where the logarithm's rounding put a power of
    // two under the exponent below its own.
    "static inline uint pack9995_bits(float3 c) {\n"
    "    c = clamp(c, 0.0f, 65408.0f);\n"
    "    float top = max(c.x, max(c.y, c.z));\n"
    "    int e = clamp(int((as_type<uint>(max(top, 1e-9f)) >> 23u) & 255u) - 127 + 16, 0, 31);\n"
    "    float scale = as_type<float>(uint(127 + 24 - e) << 23u);\n"
    "    if (top * scale >= 511.5f) { e = min(e + 1, 31); scale = as_type<float>(uint(127 + 24 - e) << 23u); }\n"
    "    uint3 m = min(uint3(c * scale + 0.5f), uint3(511u));\n"
    "    return m.x | (m.y << 9u) | (m.z << 18u) | (uint(e) << 27u);\n"
    "}\n"
    "#ifdef PACK_BITS\n"
    "static inline uint pack9995(float3 c) { return pack9995_bits(c); }\n"
    "#else\n"
    "static inline uint pack9995(float3 c) { return pack9995_log(c); }\n"
    "#endif\n"
    // Tests (`present_test`): both words for each of `n` colours.
    "kernel void pack_test(const device packed_float3 *in [[buffer(0)]], device uint *out [[buffer(1)]],\n"
    "                      constant uint &n [[buffer(2)]], uint tid [[thread_position_in_grid]])\n"
    "{\n"
    "    if (tid >= n) return;\n"
    "    out[2 * tid] = pack9995_log(float3(in[tid]));\n"
    "    out[2 * tid + 1] = pack9995_bits(float3(in[tid]));\n"
    "}\n"
    "static float4 sharpened(texture2d<float, access::read> src, K k, uint2 tid)\n"
    "{\n"
    "    float4 center = src.read(tid);\n"
    "    if (!(k.strength > 0.0f)) return center;\n"
    "    int2 p = int2(tid), hi = int2(int(k.w) - 1, int(k.h) - 1);\n"
    "    bool hdr = k.hdr != 0u;\n"
    "    float3 bl = sane(src.read(uint2(clamp(p + int2(0, -1), int2(0), hi))).rgb);\n"
    "    float3 dl = sane(src.read(uint2(clamp(p + int2(-1, 0), int2(0), hi))).rgb);\n"
    "    float3 el = sane(center.rgb);\n"
    "    float3 fl = sane(src.read(uint2(clamp(p + int2(1, 0), int2(0), hi))).rgb);\n"
    "    float3 hl = sane(src.read(uint2(clamp(p + int2(0, 1), int2(0), hi))).rgb);\n"
    "    float3 b = to_work(bl, hdr), d = to_work(dl, hdr), e = to_work(el, hdr), f = to_work(fl, hdr), h = to_work(hl, hdr);\n"
    "    float max_lin = max(max(max(max3(bl), max3(dl)), max(max3(fl), max3(hl))), max3(el));\n"
    "    float s = saturate(k.strength);\n"
    "    float bL = luma(b), dL = luma(d), eL = luma(e), fL = luma(f), hL = luma(h);\n"
    "    float nz = 0.25f * (bL + dL + fL + hL) - eL;\n"
    "    float maxL = max(max(max(bL, dL), max(fL, hL)), eL);\n"
    "    float minL = min(min(min(bL, dL), min(fL, hL)), eL);\n"
    "    nz = saturate(abs(nz) / max(maxL - minL, 1e-5f));\n"
    "    nz = -0.5f * nz + 1.0f;\n"
    "    float3 mn4 = min(min(b, d), min(f, h));\n"
    "    float3 mx4 = max(max(b, d), max(f, h));\n"
    "    float3 hit_min = min(mn4, e) / max(4.0f * mx4, float3(1e-5f));\n"
    "    float3 hit_max = (float3(1.0f) - max(mx4, e)) / min(4.0f * mn4 - float3(4.0f), float3(-1e-5f));\n"
    "    float3 lobe3 = max(-hit_min, hit_max);\n"
    "    float lobe = max(-0.1875f, min(max3(lobe3), 0.0f)) * s * nz;\n"
    "    float3 sharp = (lobe * (b + d + f + h) + e) / (4.0f * lobe + 1.0f);\n"
    "    return float4(from_work(sharp, max_lin, hdr), center.a);\n"
    "}\n"
    "kernel void upscale_sharpen(texture2d<float, access::read> src [[texture(0)]],\n"
    "                            texture2d<float, access::write> dst [[texture(1)]],\n"
    "                            constant K &k [[buffer(0)]],\n"
    "                            uint2 tid [[thread_position_in_grid]])\n"
    "{\n"
    "    if (tid.x >= k.w || tid.y >= k.h) return;\n"
    "    dst.write(sharpened(src, k, tid), tid);\n"
    "}\n"
    "kernel void upscale_sharpen_packed(texture2d<float, access::read> src [[texture(0)]],\n"
    "                                   texture2d<uint, access::write> dst [[texture(1)]],\n"
    "                                   constant K &k [[buffer(0)]],\n"
    "                                   uint2 tid [[thread_position_in_grid]])\n"
    "{\n"
    "    if (tid.x >= k.w || tid.y >= k.h) return;\n"
    "    dst.write(uint4(pack9995(sane(sharpened(src, k, tid).rgb)), 0u, 0u, 0u), tid);\n"
    "}\n"
    "static float4 enlarged(texture2d<float, access::sample> src, K k, uint2 tid)\n"
    "{\n"
    "    constexpr sampler lin(coord::normalized, address::clamp_to_edge, filter::linear);\n"
    "    return src.sample(lin, (float2(tid) + 0.5f) / float2(k.w, k.h) * float2(k.sx, k.sy), level(0.0f));\n"
    "}\n"
    "kernel void upscale_plain(texture2d<float, access::sample> src [[texture(0)]],\n"
    "                          texture2d<float, access::write> dst [[texture(1)]],\n"
    "                          constant K &k [[buffer(0)]],\n"
    "                          uint2 tid [[thread_position_in_grid]])\n"
    "{\n"
    "    if (tid.x >= k.w || tid.y >= k.h) return;\n"
    "    dst.write(enlarged(src, k, tid), tid);\n"
    "}\n"
    "kernel void upscale_plain_packed(texture2d<float, access::sample> src [[texture(0)]],\n"
    "                                 texture2d<uint, access::write> dst [[texture(1)]],\n"
    "                                 constant K &k [[buffer(0)]],\n"
    "                                 uint2 tid [[thread_position_in_grid]])\n"
    "{\n"
    "    if (tid.x >= k.w || tid.y >= k.h) return;\n"
    "    dst.write(uint4(pack9995(sane(enlarged(src, k, tid).rgb)), 0u, 0u, 0u), tid);\n"
    "}\n";

// The pass that writes the title's output of this format: the sharpening of the upscaler's picture, or (plain) the
// bilinear enlargement of the title's own picture while there is no upscaler. Floats are written as they are; a
// 32-bit integer texture holds the picture packed as 9-9-9-5 shared-exponent words (the title's upscaler output:
// written as R32_UINT, read as RGB9E5), as the ambient light's passes write the title's light. nil, said once, for
// any other format.
static id<MTLComputePipelineState> upscale_pipeline(MTLPixelFormat format, int plain)
{
    static id<MTLComputePipelineState> made[4];
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        // VICTORY_METAL_UPSCALER_PACK=bits: the packed passes' words made from the number's bits (pack9995_bits).
        const char *pack = getenv("VICTORY_METAL_UPSCALER_PACK");
        MTLCompileOptions *options = [MTLCompileOptions new];
        if (pack && strcmp(pack, "bits") == 0) {
            options.preprocessorMacros = @{@"PACK_BITS": @1};
            fprintf(stderr, "victory_metal: VICTORY_METAL_UPSCALER_PACK=bits: the upscaler's packed passes take the exponent from the number's bits, with no logarithm\n");
        }
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:UPSCALE_SOURCE] options:options error:&e];
        static NSString *names[4] = {@"upscale_sharpen", @"upscale_sharpen_packed", @"upscale_plain", @"upscale_plain_packed"};
        for (int i = 0; i < 4; i++) {
            id<MTLFunction> f = [l newFunctionWithName:names[i]];
            made[i] = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
            if (!made[i]) fprintf(stderr, "victory_metal: the upscaler's pass %d did not build: %s\n", i, e.localizedDescription.UTF8String ?: "?");
        }
    });
    switch (format) {
        case MTLPixelFormatRGBA16Float: case MTLPixelFormatRGBA32Float: case MTLPixelFormatRG11B10Float:
        case MTLPixelFormatRGBA8Unorm: case MTLPixelFormatBGRA8Unorm: case MTLPixelFormatRGB10A2Unorm:
            return made[plain ? 2 : 0];
        case MTLPixelFormatR32Uint:
            return made[plain ? 3 : 1];
        default: {
            static atomic_int said;
            if (!atomic_exchange(&said, 1))
                fprintf(stderr, "victory_metal: the upscaler's output is of format %lu, which its passes do not write; the upscaled picture is not written\n", (unsigned long)format);
            return nil;
        }
    }
}

static int up_clamp_on(void);
static int up_clamp_counts(void);
static id<MTLComputePipelineState> up_clamp_pipeline(int count);
// The upscaler for these textures and constants (c: K_UPSCALE's) and the picture it writes (*scratch), or nil while
// it is being made or after MetalFX refused it. A size or a format that changes asks for a new one, made on another
// thread; what it was made for, or that it was not, is said once for each.
static id<MTLFXTemporalScaler> upscale_scaler(id<MTLTexture> color, id<MTLTexture> depth, id<MTLTexture> motion,
                                              id<MTLTexture> out, const uint32_t *c, id<MTLTexture> __strong *scratch)
{
    if (c[0] != color.width || c[1] != color.height) up_content = 1;
    struct { u64 v[10]; } want = {{ color.width, color.height, c[2], c[3], color.pixelFormat, depth.pixelFormat,
                                    motion.pixelFormat, out.pixelFormat, (c[8] & 4) != 0, (u64)up_content }};
    os_unfair_lock_lock(&up_lock);
    if (!memcmp(want.v, up_made, sizeof up_made)) {
        id<MTLFXTemporalScaler> s = up_state == 2 ? up_scaler : nil;
        *scratch = s ? up_scratch : nil;
        os_unfair_lock_unlock(&up_lock);
        return s;
    }
    memcpy(up_made, want.v, sizeof up_made);
    // (K_UPSCALE asks, while its command buffer is encoded: the one replaced may be in that one or in one in flight.)
    retire(up_scaler);
    retire(up_scratch);
    if (up_ledger) { atomic_fetch_sub(&lg_v[LG_UPSCALE], up_ledger); up_ledger = 0; }
    up_scaler = nil;
    up_scratch = nil;
    up_state = 1;
    os_unfair_lock_unlock(&up_lock);
    unsigned long mw = motion.width, mh = motion.height, ow = out.width, oh = out.height;
    unsigned long usages[4] = { color.usage, depth.usage, motion.usage, out.usage };
    unsigned long u0 = usages[0], u1 = usages[1], u2 = usages[2], u3 = usages[3];
    uint32_t rw = c[0], rh = c[1];
    int content = up_content;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        if (up_clamp_on() || up_clamp_counts()) up_clamp_pipeline(0); // (built here, not in the first upscaled frame)
        uint64_t t0 = mach_absolute_time();
        id<MTLFXTemporalScaler> s = nil;
        id<MTLTexture> picture = nil;
        if (![MTLFXTemporalScalerDescriptor supportsDevice:device]) {
            fprintf(stderr, "victory_metal: MetalFX's temporal upscaler is not supported on this device\n");
        } else {
            MTLFXTemporalScalerDescriptor *d = [MTLFXTemporalScalerDescriptor new];
            d.colorTextureFormat = (MTLPixelFormat)want.v[4];
            d.depthTextureFormat = (MTLPixelFormat)want.v[5];
            d.motionTextureFormat = (MTLPixelFormat)want.v[6];
            d.outputTextureFormat = MTLPixelFormatRGBA16Float;
            d.inputWidth = want.v[0];
            d.inputHeight = want.v[1];
            d.outputWidth = want.v[2];
            d.outputHeight = want.v[3];
            d.autoExposureEnabled = want.v[8] != 0;
            if (content) {
                d.inputContentPropertiesEnabled = YES;
                d.inputContentMinScale = [MTLFXTemporalScalerDescriptor supportedInputContentMinScaleForDevice:device];
                d.inputContentMaxScale = [MTLFXTemporalScalerDescriptor supportedInputContentMaxScaleForDevice:device];
            }
            lg_up_seq = atomic_load(&lg_seq);
            lg_up_dev = lg_on() ? device.currentAllocatedSize : 0;
            @try {
                s = [d newTemporalScalerWithDevice:device];
            } @catch (NSException *x) {
                fprintf(stderr, "victory_metal: MetalFX refused the upscaler: %s\n", x.reason.UTF8String ?: "?");
            }
            if (s) {
                MTLTextureDescriptor *td = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA16Float
                                                                                              width:want.v[2] height:want.v[3] mipmapped:NO];
                td.usage = s.outputTextureUsage | MTLTextureUsageShaderRead;
                td.storageMode = MTLStorageModePrivate;
                picture = [device newTextureWithDescriptor:td];
            }
        }
        mach_timebase_info_data_t tb;
        mach_timebase_info(&tb);
        double ms = (double)(mach_absolute_time() - t0) * tb.numer / tb.denom / 1e6;
        // One upscaling of textures of our own, run to its end here: what MetalFX builds at its first use (in the
        // first game run with a background-made upscaler the first scene window still held about 1.8 s more CPU time
        // in submit calls than the windows after it) is built on this thread, not in a frame. What it leaves in the
        // picture and in the upscaler's history is dropped: a new upscaler's first real use resets it.
        double warm_ms = 0;
        if (s && picture) {
            uint64_t w0 = mach_absolute_time();
            @try {
                MTLTextureDescriptor *wd = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:(MTLPixelFormat)want.v[4]
                                                                                              width:want.v[0] height:want.v[1] mipmapped:NO];
                wd.usage = MTLTextureUsageShaderRead;
                wd.storageMode = MTLStorageModePrivate;
                id<MTLTexture> wc = [device newTextureWithDescriptor:wd];
                wd.pixelFormat = (MTLPixelFormat)want.v[5];
                id<MTLTexture> wz = [device newTextureWithDescriptor:wd];
                wd.pixelFormat = (MTLPixelFormat)want.v[6];
                id<MTLTexture> wm = [device newTextureWithDescriptor:wd];
                if (wc && wz && wm) {
                    s.colorTexture = wc;
                    s.depthTexture = wz;
                    s.motionTexture = wm;
                    s.outputTexture = picture;
                    if (content) { s.inputContentWidth = want.v[0]; s.inputContentHeight = want.v[1]; }
                    s.motionVectorScaleX = 1.0f;
                    s.motionVectorScaleY = 1.0f;
                    s.reset = YES;
                    id<MTLCommandBuffer> wb = [queue commandBuffer];
                    [s encodeToCommandBuffer:wb];
                    [wb commit];
                    [wb waitUntilCompleted];
                    if (wb.error) fprintf(stderr, "victory_metal: the upscaler's first run on textures of our own failed: %s\n", wb.error.localizedDescription.UTF8String ?: "?");
                    s.colorTexture = nil;
                    s.depthTexture = nil;
                    s.motionTexture = nil;
                    s.outputTexture = nil;
                }
            } @catch (NSException *x) {
                fprintf(stderr, "victory_metal: the upscaler's first run on textures of our own was refused: %s\n", x.reason.UTF8String ?: "?");
            }
            warm_ms = (double)(mach_absolute_time() - w0) * tb.numer / tb.denom / 1e6;
        }
        int made = s && picture;
        // VICTORY_MEMORY_LEDGER: the device's growth from the upscaler's making to the end of its first run (its picture,
        // what MetalFX made for itself, the run's textures gone again), if nothing of ours was made or let go meanwhile;
        // the picture alone otherwise; taken off again when the upscaler is replaced (`up_ledger`).
        u64 counted = 0;
        if (lg_on() && s) {
            const u64 d1 = device.currentAllocatedSize;
            const int clean = atomic_load(&lg_seq) == lg_up_seq && d1 >= lg_up_dev;
            counted = clean ? d1 - lg_up_dev : (picture ? picture.allocatedSize : 0);
            atomic_fetch_add(&lg_v[LG_UPSCALE], counted);
            atomic_fetch_add(&lg_v[LG_UPSCALE_N], 1);
            if (clean) atomic_fetch_add(&lg_v[LG_UPSCALE_CLEAN], 1);
        }
        os_unfair_lock_lock(&up_lock);
        int current = !memcmp(want.v, up_made, sizeof up_made);
        if (current) {
            up_scaler = made ? s : nil;
            up_scratch = made ? picture : nil;
            up_state = made ? 2 : 3;
            up_ledger = counted;
        } else if (counted) {
            // Another was asked for meanwhile: this one goes here, never used by the title's work.
            atomic_fetch_sub(&lg_v[LG_UPSCALE], counted);
        }
        os_unfair_lock_unlock(&up_lock);
        fprintf(stderr, "victory_metal: MetalFX temporal upscaler %s in %.0f ms and first run in %.0f ms%s: colour %llux%llu format %llu, depth format %llu, "
                        "motion vectors %lux%lu format %llu, its picture %llux%llu RGBA16Float for the title's output of format %llu "
                        "(%lux%lu), render %ux%u, exposure %s, input content sizes %s, usages colour %#lx depth %#lx motion %#lx "
                        "output %#lx (the textures' %#lx %#lx %#lx %#lx)\n",
                made ? "made" : "NOT made (the title's picture is enlarged by a plain bilinear pass instead)", ms, warm_ms,
                current ? "" : " (for sizes or formats that changed meanwhile: not used)",
                want.v[0], want.v[1], want.v[4], want.v[5], mw, mh, want.v[6], want.v[2], want.v[3], want.v[7], ow, oh, rw, rh,
                want.v[8] ? "found by the upscaler" : "the title's texture", content ? "on" : "off",
                (unsigned long)(s ? s.colorTextureUsage : 0), (unsigned long)(s ? s.depthTextureUsage : 0),
                (unsigned long)(s ? s.motionTextureUsage : 0), (unsigned long)(s ? s.outputTextureUsage : 0), u0, u1, u2, u3);
    });
    *scratch = nil;
    return nil;
}

// VICTORY_METAL_UPSCALER_CLAMP=1: what is below zero or not a number in the title's colour is made 0 before MetalFX's
// temporal upscaler reads it: one pass at the render size, into a texture of our own. A very dark half float can be
// rounded to just below zero, and the upscaler's history makes green and magenta fringes at edges of it in dark scenes.
// From WinMac 72c1ccb (with 97d3794, 722b6dd, 29ce1ba and 7a35ca2, by Julian and dartersfloss; GPL-3.0). Ours differs in
// this: the test is on the number's bits, since the compiler's fast math may take a test for infinity or no number
// away; and the texture is made once for a size and held until the GPU is past it when that changes (`retire`).
// Half floats alone (RGBA16Float): a format without a sign has nothing below zero, and none is said to be clamped.
// VICTORY_METAL_UPSCALER_CLAMP_COUNT=1 (a diagnostic, with the switch or without it): the pass counts the points as well,
// said every 5 s. Without the switch the upscaler reads the title's own colour as before, and the pass only counts.
static const char *UP_CLAMP_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "static bool3 kept(ushort3 b) { return b < ushort3(0x7c00); }\n" // (no sign, and neither infinity nor no number)
    "kernel void up_clamp(texture2d<half, access::read> src [[texture(0)]], texture2d<half, access::write> dst [[texture(1)]],\n"
    "                     uint2 p [[thread_position_in_grid]]) {\n"
    "    ushort4 b = as_type<ushort4>(src.read(p));\n"
    "    b.rgb = select(ushort3(0), b.rgb, kept(b.rgb));\n"
    "    dst.write(as_type<half4>(b), p);\n"
    "}\n"
    // n: points with a channel below zero; with one that is infinite or no number; the bits of the lowest channel
    // without their sign; passes.
    "kernel void up_clamp_count(texture2d<half, access::read> src [[texture(0)]], texture2d<half, access::write> dst [[texture(1)]],\n"
    "                           device atomic_uint *n [[buffer(0)]], uint2 p [[thread_position_in_grid]]) {\n"
    "    ushort4 b = as_type<ushort4>(src.read(p));\n"
    "    ushort3 size = b.rgb & ushort3(0x7fff);\n"
    "    bool3 odd = size >= ushort3(0x7c00);\n"
    "    ushort3 low = select(ushort3(0), size, b.rgb > ushort3(0x8000) && !odd);\n" // (0x8000 is a zero with a sign: not below it)
    "    ushort lowest = max(low.r, max(low.g, low.b));\n"
    "    if (lowest) {\n"
    "        atomic_fetch_add_explicit(&n[0], 1u, memory_order_relaxed);\n"
    "        atomic_fetch_max_explicit(&n[2], uint(lowest), memory_order_relaxed);\n"
    "    }\n"
    "    if (any(odd)) atomic_fetch_add_explicit(&n[1], 1u, memory_order_relaxed);\n"
    "    if (all(p == uint2(0))) atomic_fetch_add_explicit(&n[3], 1u, memory_order_relaxed);\n"
    "    b.rgb = select(ushort3(0), b.rgb, kept(b.rgb));\n"
    "    dst.write(as_type<half4>(b), p);\n"
    "}\n";
static id<MTLTexture> up_clamp_picture; // (it and the counts: the encoding of K_UPSCALE alone, as up_last; or the test)
static u64 up_clamp_ledger, up_clamp_made;
static int up_clamp_on(void) { static int on = -1; if (on < 0) { const char *v = getenv("VICTORY_METAL_UPSCALER_CLAMP"); on = v && strcmp(v, "1") == 0; } return on; }
static int up_clamp_counts(void) { static int on = -1; if (on < 0) { const char *v = getenv("VICTORY_METAL_UPSCALER_CLAMP_COUNT"); on = v && strcmp(v, "1") == 0; } return on; }
static id<MTLComputePipelineState> up_clamp_pipeline(int count)
{
    static id<MTLComputePipelineState> made[2];
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:UP_CLAMP_SOURCE] options:nil error:&e];
        static NSString *names[2] = {@"up_clamp", @"up_clamp_count"};
        for (int i = 0; i < 2; i++) {
            id<MTLFunction> f = [l newFunctionWithName:names[i]];
            made[i] = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
            if (!made[i]) fprintf(stderr, "victory_metal: the upscaler's clamp %d did not build: %s\n", i, e.localizedDescription.UTF8String ?: "?");
        }
    });
    return made[count];
}
// The pass over the whole of `color` in `e` (counting into `counts`, if any), and the picture it writes; nil, with
// nothing encoded, where there is nothing to clamp or no pass. What wrote `color` is waited for by the caller.
static id<MTLTexture> up_clamped(id<MTLComputeCommandEncoder> e, id<MTLTexture> color, id<MTLBuffer> counts)
{
    id<MTLComputePipelineState> cp = up_clamp_pipeline(counts != nil);
    if (!cp || color.pixelFormat != MTLPixelFormatRGBA16Float || color.textureType != MTLTextureType2D) return nil;
    if (!up_clamp_picture || up_clamp_picture.width != color.width || up_clamp_picture.height != color.height) {
        MTLTextureDescriptor *d = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA16Float
                                                                                      width:color.width height:color.height mipmapped:NO];
        d.usage = MTLTextureUsageShaderRead | MTLTextureUsageShaderWrite;
        d.storageMode = MTLStorageModePrivate;
        retire(up_clamp_picture);
        if (up_clamp_ledger) { atomic_fetch_sub(&lg_v[LG_UPSCALE], up_clamp_ledger); up_clamp_ledger = 0; }
        up_clamp_picture = [device newTextureWithDescriptor:d];
        if (!up_clamp_picture) return nil;
        up_clamp_made++;
        if (lg_on()) { up_clamp_ledger = up_clamp_picture.allocatedSize; atomic_fetch_add(&lg_v[LG_UPSCALE], up_clamp_ledger); }
    }
    [e setComputePipelineState:cp];
    [e setTexture:color atIndex:0];
    [e setTexture:up_clamp_picture atIndex:1];
    if (counts) [e setBuffer:counts offset:0 atIndex:0];
    [e dispatchThreads:MTLSizeMake(color.width, color.height, 1) threadsPerThreadgroup:MTLSizeMake(8, 8, 1)]; // (none past the edge: they would be counted)
    return up_clamp_picture;
}
static double up_half(uint32_t b) // (a finite half float without its sign)
{
    const int e = (int)(b >> 10 & 31);
    return e ? ldexp(1024 + (b & 1023), e - 25) : ldexp(b & 1023, -24);
}
// Every 5 s what the GPU has counted since the line before (the command buffers in flight are in the next one; the
// lowest value starts anew with each line, so one of theirs may be missed or said twice).
static id<MTLBuffer> up_clamp_counter(id<MTLTexture> color, id<MTLTexture> out)
{
    static id<MTLBuffer> counts;
    static u64 said_at;
    static uint32_t was[4];
    if (!up_clamp_counts()) return nil;
    if (!counts) {
        counts = [device newBufferWithLength:16 options:MTLResourceStorageModeShared];
        if (counts) memset(counts.contents, 0, 16);
        said_at = now_ns();
        return counts;
    }
    const u64 t = now_ns();
    if (t - said_at >= 5000000000ull) {
        uint32_t *n = counts.contents;
        const uint32_t v[4] = { n[0], n[1], n[2], n[3] };
        fprintf(stderr, "victory_metal: VICTORY_METAL_UPSCALER_CLAMP_COUNT=1: the upscaler's colour %lux%lu for an output of %lux%lu, %u frames: "
                        "points below zero %u, infinite or no number %u; the lowest value %.3g (%s)\n",
                (unsigned long)color.width, (unsigned long)color.height, (unsigned long)out.width, (unsigned long)out.height, v[3] - was[3], v[0] - was[0], v[1] - was[1], 0.0 - up_half(v[2]), up_clamp_on() ? "made 0" : "left as they are: VICTORY_METAL_UPSCALER_CLAMP is off");
        memcpy(was, v, sizeof was);
        n[2] = 0;
        said_at = t;
    }
    return counts;
}
static void up_clamp_say(id<MTLTexture> color, int done)
{
    static int said = -1;
    if (said == done) return;
    said = done;
    if (done) fprintf(stderr, "victory_metal: VICTORY_METAL_UPSCALER_CLAMP=%d: the upscaler's colour, %lux%lu of format %lu, goes through the pass; the upscaler reads %s\n",
                      up_clamp_on(), (unsigned long)color.width, (unsigned long)color.height, (unsigned long)color.pixelFormat,
                      up_clamp_on() ? "the clamped picture" : "the title's own (the pass only counts)");
    else fprintf(stderr, "victory_metal: VICTORY_METAL_UPSCALER_CLAMP: not applied: the upscaler's colour is of format %lu, not RGBA16Float (115), or the pass did not build\n",
                 (unsigned long)color.pixelFormat);
}

// up_clamp_test (tests; ABI 52): the pass over `w` x `h` half floats (4 a point) from `in`, its picture to `out`; by the
// counting pass too, whose picture is compared (`differ`: bytes) and whose counts are given (`below`, `odd`, `lowest`).
// `made`: the textures made for `turns` passes in a row, each in its own command buffer; `ns`: one of them, the least
// time on the GPU.
struct up_clamp_test_args { u64 ok, w, h, in, out, turns, differ, below, odd, lowest, made, ns; };
static NTSTATUS up_clamp_test(void *p)
{
    struct up_clamp_test_args *a = p;
    a->ok = 0;
    pthread_mutex_lock(&present_tests);
    @autoreleasepool {
        const NSUInteger row = a->w * 8, all = row * a->h;
        id<MTLTexture> color = pt_texture(a->w, a->h, MTLPixelFormatRGBA16Float, NULL, 0);
        id<MTLBuffer> counts = [device newBufferWithLength:16 options:MTLResourceStorageModeShared];
        id<MTLBuffer> back[2] = { [device newBufferWithLength:all options:MTLResourceStorageModeShared], [device newBufferWithLength:all options:MTLResourceStorageModeShared] };
        if (color && counts && back[0] && back[1]) {
            memset(counts.contents, 0, 16);
            [color replaceRegion:MTLRegionMake2D(0, 0, a->w, a->h) mipmapLevel:0 withBytes:(const void *)a->in bytesPerRow:row];
            const u64 made = up_clamp_made;
            int good = 1;
            a->ns = ~0ull;
            for (u64 i = 0; i < a->turns + 2 && good; i++) {
                // (The timed ones first, then one of each kind whose picture is read.)
                const int last = i >= a->turns, counting = i == a->turns + 1;
                id<MTLCommandBuffer> commands = [queue commandBuffer];
                id<MTLComputeCommandEncoder> e = [commands computeCommandEncoder];
                id<MTLTexture> done = up_clamped(e, color, counting ? counts : nil);
                [e endEncoding];
                if (last && done) {
                    id<MTLBlitCommandEncoder> b = [commands blitCommandEncoder];
                    [b copyFromTexture:done sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(a->w, a->h, 1)
                              toBuffer:back[counting] destinationOffset:0 destinationBytesPerRow:row destinationBytesPerImage:all];
                    [b endEncoding];
                }
                [commands commit];
                [commands waitUntilCompleted];
                good = done != nil && !commands.error;
                const double s = commands.GPUEndTime - commands.GPUStartTime;
                if (!last && s > 0 && s * 1e9 < (double)a->ns) a->ns = (u64)(s * 1e9);
            }
            if (good) {
                memcpy((void *)a->out, back[0].contents, all);
                const uint8_t *x = back[0].contents, *y = back[1].contents;
                a->differ = 0;
                for (NSUInteger i = 0; i < all; i++) a->differ += x[i] != y[i];
                const uint32_t *n = counts.contents;
                a->below = n[0]; a->odd = n[1]; a->lowest = n[2];
                a->made = up_clamp_made - made;
                a->ok = n[3] == 1;
            }
        }
    }
    pthread_mutex_unlock(&present_tests);
    return 0;
}

static id<MTLComputePipelineState> clamp_batch_pipeline(void)
{
    static id<MTLComputePipelineState> made;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:CLAMP_SOURCE] options:mesh_n00_options() error:&e];
        id<MTLFunction> f = [l newFunctionWithName:@"clamp_batch"];
        made = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
        if (!made) fprintf(stderr, "victory_metal: indirect clamp did not build: %s\n", e.localizedDescription.UTF8String ?: "?");
    });
    return made;
}

struct clamp_job {
    u64 in_gpu;
    u64 count_gpu;
    uint32_t out_off, kind, stride, records, counted, widest, vertices, _pad;
};
_Static_assert(sizeof(struct clamp_job) == 48, "clamp_job must match MSL ClampJob (48 bytes)");

// Dispatches `n_jobs` clamp_job entries written at `scratch + jobs_off`.
static void dispatch_clamp_batch_with(id<MTLComputeCommandEncoder> compute, id<MTLBuffer> scratch, u64 jobs_off, u64 n_jobs, u64 budget_off);
static void dispatch_clamp_batch(id<MTLComputeCommandEncoder> compute, id<MTLBuffer> scratch, u64 jobs_off, u64 n_jobs)
{
    dispatch_clamp_batch_with(compute, scratch, jobs_off, n_jobs, 0);
}
// (`budget_off`: where in the scratch the budget's word is: 0, the command buffer's, for every clamp that counts;
// VICTORY_METAL_BARRIER_FREE_CHECK's second look has one of its own, so that it spends none of the buffer's.)
static void dispatch_clamp_batch_with(id<MTLComputeCommandEncoder> compute, id<MTLBuffer> scratch, u64 jobs_off, u64 n_jobs, u64 budget_off)
{
    id<MTLComputePipelineState> p = clamp_batch_pipeline();
    if (!p || !scratch || !n_jobs) return;
    // VICTORY_METAL_ERROR_DETAIL=1: our clamp reads the title's indirect arguments at their GPU address, with no
    // length: named in a failed buffer's report like the pipelines an encoder sets.
    if (error_detail()) [compute insertDebugSignpost:[NSString stringWithFormat:@"indirect clamp of ours, %llu jobs", (unsigned long long)n_jobs]];
    [compute setComputePipelineState:p];
    [compute setBuffer:scratch offset:jobs_off atIndex:0];
    [compute setBuffer:scratch offset:budget_off atIndex:1];
    [compute setBuffer:scratch offset:0 atIndex:2];
    [compute dispatchThreadgroups:MTLSizeMake(n_jobs, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
}

// VICTORY_METAL_MESH_PULL (victory-gpu `pipeline::mesh_pull`, victory-shader `Options::mesh_pull`). An M1 or M2 runs a
// mesh program in a hidden compute pass of the driver's before the rasteriser (about 120 us a pass and 4 us a draw,
// tools/macos/mesh-probe.sh). A mesh draw recorded with K_PARGS (direct with groups in x alone, or indirect with one
// record and no count) runs instead as the mesh program's compute form before its pass, which writes each thread's
// vertex (its output elements, `stride` bytes) and its primitive's three indices to the scratch ring, and as an
// indexed indirect draw in the pass of the pull variant's render pipeline, whose vertex program (converted like any
// other; its one root argument is the ring's address) reads the vertex at SV_VertexID. The indices count vertices from
// the ring's start and the base vertex is 0: the converter's SV_VertexID leaves a base vertex out.
// Before the pass: `pull_prep` (one thread a draw, in the pass's prep encoder) reads the draw's groups, takes its
// place in the ring and writes, into 64 bytes of the command buffer's scratch, the record the compute form reads
// (the byte of its first vertex, of its first index, its first vertex's number), its groups (the kernel's indirect
// dispatch, at 16) and its indexed draw's arguments (at 32). Then a concurrent compute encoder runs the kernels, a
// dispatch a draw (an encoder of its own: an indirect dispatch's groups are fetched in fence order, not barrier
// order, as for the clamp).
// The ring is 512 MiB of private memory, taken round and round. A pass's draws take one contiguous place together
// (`pull_prep` sums them: one thread group, a prefix sum a tile of 64 draws, no atomics to wait on), which starts
// again at 0 where it would run past the end. What a pass's kernels wrote is read by that pass's vertex stage alone,
// and the next kernels wait for that stage's end (`pfence`), so the ring must hold one pass. Draws past the ring's
// size in their pass draw nothing and are counted (overflows); `pull_say` gives the most a pass took.
//
// VICTORY_METAL_MESH_PULL_AHEAD=1 (off until measured): the ring is 1 GiB, and a pass's kernels wait for the vertex
// stage of the pulled pass before the last one (`pfence`), not of the last, so they run beside that one. `pull_prep`
// then keeps the place of the pass before (the header's `prev_start`, `prev_end`; with the switch every prep writes them, an empty
// place for a pass of empty draws) out of the new one: at the cursor if the pass fits there, else after the place
// before, else at the ring's start, else in the larger of the two free parts with the draws past its end left out
// (overflows), so what that pass's vertex stage may still read is never written. The prep itself reads and writes
// only the header and the command buffer's scratch, never the ring, and waits for no `pfence`.
// VICTORY_METAL_MESH_PULL_SORT=1 (off until measured): a pass's kernels run by compute pipeline, in the order the
// pipelines first come: each dispatch reads its own record and arguments by address and writes its own place, which
// the prep gave by the draw's place among the jobs, not by the order of the dispatches.
static int pull_ahead(void)
{
    static int on = -1;
    if (on < 0) { const char *v = getenv("VICTORY_METAL_MESH_PULL_AHEAD"); on = v && strcmp(v, "1") == 0; }
    return on;
}
// VICTORY_METAL_N00_COUNT=1 (a measure, off by default; the picture is the same): the mesh pull kernel counts the
// indirect draws it gives no group whose arguments have x above 0 and y or z 0, e.g. (n, 0, 0), which the clamp
// (`min(y,1)*min(z,1)`) turns into nothing; the mesh pull line says how many a present and their x.
static int n00_count(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_N00_COUNT");
        on = v && strcmp(v, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_N00_COUNT=1: the mesh pull line counts indirect draws of (x, 0, 0) and the like\n");
    }
    return on;
}
// VICTORY_METAL_PULL_CULL=1 (off by default until measured; with VICTORY_METAL_MESH_PULL=1): a pull variant's
// compute form leaves out the triangles that cannot show (victory-shader `Options::mesh_pull_cull`, made with the
// same switch by victory-gpu `pipeline::pull_cull`): at its end each thread reads its primitive's three positions
// from the group's shared memory and writes the indices of a triangle wholly outside one side of the clip volume, or
// facing away where the draw culls that face, as the group's first vertex thrice (no area), as a primitive the
// title culled is written. How a draw culls is this draw's alone, so the bridge says it in dword 3 of the draw's
// record (`pull_cull_mode`; 0: nothing is left out), from the pass's K_RASTER and K_VIEWPORTS before the draw.
// With VICTORY_METAL_AB=cull the word is 0 in half A: one set of programs for both halves.
// VICTORY_METAL_PULL_CULL=count (a measure, programs of their own): the forms also count, in three cells past the
// ring's end (the ring is 64 bytes shorter), the triangles they looked at, those left out as outside and those as
// facing away; the mesh pull line says them. 0 off, 1 on, 2 on and counted.
static int pull_cull(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_PULL_CULL");
        on = !v ? 0 : strcmp(v, "1") == 0 ? 1 : strcmp(v, "count") == 0 ? 2 : 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_PULL_CULL=%s: pulled draws' kernels leave out the triangles outside the clip "
                        "volume and those facing away%s\n", v, on == 2 ? "; the mesh pull line counts them" : "");
    }
    return on;
}
// VICTORY_METAL_MESH_PULL_SORT=1 (off by default): a pass's mesh pull kernels run by compute pipeline, not in the draws'
// order (`pull_next` in `submit`). With VICTORY_METAL_AB=sort (C6 of series 3), in every other AB_FRAMES presents; the
// "ab frames" line then has the compute pipelines the kernels set, by half.
static _Atomic u64 pull_psets_ab[2];
static int pull_sort(void)
{
    static int on = -1;
    if (on < 0) { const char *v = getenv("VICTORY_METAL_MESH_PULL_SORT"); on = v && strcmp(v, "1") == 0; }
    return on;
}
// VICTORY_METAL_AB=<pad|tile16|merge|bounds|rcp|loops;
// not by these windows: clearpass and rects, `ab_clearpass`, and nofence, slots, slots_all, light2, one_enc, copies, barriers, bounds_all, sort, skip, `ab_by_frames`> (a measure, off by default): the switch named works only in every other mesh pull
// window (`pull_say`), so one drive gives both halves at the same time of day and place; the mesh pull line says
// "ab A" (without) or "ab B" (with) for the window it closes.
static const char *ab_name(void);
// Those of VICTORY_METAL_AB whose halves are blocks of AB_FRAMES presents, not the mesh pull windows (5 s each): a
// line of 5 s then has both, beside each other in time and place. A command buffer is of the half it is encoded in
// (`ab_now` in `submit`; the half turns in `present`, both under the submit lock). Every 5 s "ab frames <name>" says
// by half what "ab clearpass" does (`cp_note`).
static int ab_by_frames(void)
{
    static int on = -1;
    if (on < 0) {
        static const char *const names[] = {"nofence", "slots", "slots_all", "light2", "one_enc", "copies", "bounds_all", "sort", "skip", "barrier_free", "bounds_ps", "hoist", "cull"};
        const char *v = ab_name();
        on = 0;
        for (size_t i = 0; v && i < sizeof names / sizeof *names; i++) on |= strcmp(v, names[i]) == 0;
    }
    return on;
}
static const char *ab_name(void)
{
    static const char *v = (const char *)1;
    if (v == (const char *)1) { v = getenv("VICTORY_METAL_AB"); if (v && !*v) v = NULL; }
    return v;
}
static _Atomic u64 ab_gpu_ns; // the GPU time of the command buffers done in the mesh pull window (as `gpu_word` sums them)
// Whether switch `name` works now: always, unless VICTORY_METAL_AB names it.
static int ab_for(const char *name)
{
    const char *v = ab_name();
    return !v || strcmp(v, name) != 0 || atomic_load(&ab_b);
}
// VICTORY_METAL_TILE16=<pixels> (off by default; R3 of the 16 December GPU plan; =1: 65536): a render pass whose
// area is at most that many pixels gets 16x16 tiles in place of the driver's 32x32. A tile is one GPU core's: a
// small target has fewer tiles than the GPU has cores (40x23: 2, 120x68: 12). Out of the game on the M1 Max
// (miron_tools/bench/tbench.m), a heavy additive pass a pass: 40x23 0.632 -> 0.333 ms, 120x68 0.644 -> 0.179,
// 240x136 0.646 -> 0.549, 640x360 0.888 -> 0.807, 1280x720 0.568 -> 0.564 (32x32 as unset at every size).
static u64 tile16_max(void)
{
    static long long v = -1;
    if (v < 0) {
        const char *e = getenv("VICTORY_METAL_TILE16");
        v = e ? atoll(e) : 0;
        if (v == 1) v = 65536;
        if (v < 0) v = 0;
        if (v) fprintf(stderr, "victory_metal: VICTORY_METAL_TILE16=%lld: render passes of at most that many pixels take 16x16 tiles "
                       "(the mesh pull line counts them)\n", v);
    }
    return (u64)v;
}
static _Atomic u64 tile16_passes; // in the mesh pull window
// VICTORY_METAL_AB=clearpass (with VICTORY_METAL_CLEAR_PAST_PASS=1) and =rects (with VICTORY_METAL_RECT_VERTEX=1), which
// need VICTORY_METAL_GPU_TIMES: the halves are
// victory-gpu's (`HALF_FRAMES`, 64 each), and not the mesh pull windows: every pass says its own (K_PASS_HALF_B), and a
// command buffer is of its passes' half. Every 5 s a line with, for each half: the frames, its command buffers and
// their GPU time, the time of their compute encoders, the passes' vertex and fragment stages, the gaps between
// encoders, the passes, those of them with no draw and the time of those (from their vertex stage's start, or where
// they have none their fragment stage's; "timed": how many had a time). Left out: command buffers with passes of both halves
// ("mixed"), and those with no pass, or not timed. Under gt_lock.
static int ab_clearpass(void)
{
    static int on = -1;
    if (on < 0) on = ab_name() && (strcmp(ab_name(), "clearpass") == 0 || strcmp(ab_name(), "rects") == 0 || strcmp(ab_name(), "lean") == 0);
    return on;
}
// (`prep`: its compute encoders of pass prep and mesh pull kernels, with VICTORY_METAL_PULL_ONE_ENC one encoder for
// both; `ring`: 64-byte units of the scratch ring its command buffers took, `cp_ring`.)
static struct cp_half { double gpu, compute, vertex, fragment, gaps, gaps_pull, gaps_blit, gaps_pass, empty_ms, prep; u64 cbs, passes, empty, empty_timed, ring; } cp[2];
static u64 cp_mixed, cp_none, cp_said_ns;
// VICTORY_METAL_LIGHT_EVERY=2 (off by default; C6 of the 17 December plan): the light estimate's cells are placed and
// gathered (`ambient_place`, `ambient_gather`) every second frame; the frame between shades (`ambient_raise`) with the
// points gathered the frame before, against the depth they were gathered at (VICTORY_METAL_AMBIENT_OPT's depth cache,
// which this turns on; without it nothing is left out). The light of the estimate is then a frame late half the time,
// also over a cut. Left out only where the last gathering was in the present right before (`present_no`: not two in a
// row, not after a menu, not a second estimate of one frame), and not where the picture's size, near plane or field of
// view changed. With VICTORY_METAL_AB=light2, in every other AB_FRAMES presents. Under the submit lock.
static int light_every(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_LIGHT_EVERY");
        on = v && strcmp(v, "2") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_LIGHT_EVERY=2: the light estimate is gathered every second frame\n");
    }
    return on;
}
// The last gathering's near plane, field of view, width and height (words 3, 4, 7 and 8 of its constants), the present
// it was in, whether its depth was kept (else there is nothing to shade a later frame with), and whether the one being
// encoded is left out.
static struct { uint32_t of[4]; u64 in; int depth, now; } light_last;
static _Atomic u64 light_n[2]; // gatherings run and left out since the mesh pull line before
static _Atomic u64 rect_n[2]; // indirect draws of rectangle lists since then: through the geometry emulation, by their vertex program (VICTORY_METAL_RECT_VERTEX)
// VICTORY_METAL_PULL_ONE_ENC=1 (off by default; G4 of the 17 December gap review, R4 of 16 December's, from eed3c3ac of
// arch/gpu): a pass's mesh pull kernels go into the encoder of its prep, after a buffer and texture memory barrier, not
// into one of their own after it (one encoder boundary less before the pass). The barrier orders the prep's writes
// before the kernels' indirect fetches, as with VICTORY_METAL_CLAMP_NO_SPLIT=1 for the clamps. Only where the prep opened
// its encoder itself: in one that holds the title's dispatches the kernels' wait for `pfence` would hold those back too.
// And only where that encoder dispatches concurrently. Its time and the gap before it are then counted as the kernels'
// (cause "mesh pull"). With VICTORY_METAL_AB=one_enc, in every other AB_FRAMES presents.
static int pull_one_enc(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_PULL_ONE_ENC");
        on = v && strcmp(v, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: mesh pull: VICTORY_METAL_PULL_ONE_ENC=1: a pass's kernels go into its prep's own encoder, after a memory barrier\n");
    }
    return on;
}
static _Atomic u64 pull_one; // passes whose kernels went into their prep's encoder, in the mesh pull window
// VICTORY_METAL_PULL_IN_TITLE=1 (off by default): as VICTORY_METAL_PULL_ONE_ENC=1, for the passes whose prep went into an
// open compute encoder of the title's: the kernels go into it too, after the same barrier, and not into an encoder of
// their own (one encoder boundary less). That encoder waited for `fence` when it was opened, which every pass
// updates after all its stages: the vertex stages of the passes before have read the ring, so the wait for `pfence`
// (which stays) holds none of the title's dispatches back for longer. Hence only an encoder that did wait for it (not
// one that waited for `gfence` alone, `prep_gonly`), and only one that dispatches concurrently. The encoder keeps the
// title's name in the lines of the GPU's time, which leave it out where they go by program (`gt_rec.kern`): its time is
// said in a line of its own, "title encoders with mesh pull kernels". With VICTORY_METAL_AB2=pull_title, in every other
// AB2_FRAMES presents.
static int pull_in_title(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_PULL_IN_TITLE");
        on = v && strcmp(v, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: mesh pull: VICTORY_METAL_PULL_IN_TITLE=1: a pass's kernels go into the title's own encoder where its prep did, after a memory barrier\n");
    }
    return on;
}
static _Atomic u64 pull_titled; // passes whose kernels went into an encoder of the title's, in the mesh pull window
// VICTORY_METAL_COPIES_IN_COMPUTE=1 (off by default; G3 of the 17 December gap review): a run of buffer to buffer copies
// beside compute work (an open compute encoder, or a dispatch next after them) is made by a kernel of ours in that
// encoder, not in a blit encoder between two others: two encoder boundaries less. Only a run of copies of whole 4-byte
// words, 1 MiB at most each, with nothing but barriers between. In order as a blit encoder makes them: a memory barrier
// before the run and after it, where the title has one, and between two where one touches what the other writes. With VICTORY_METAL_AB=copies, in
// every other AB_FRAMES presents. Under the submit lock.
static const char *const COPY_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    "kernel void copy_words(device const uint *from [[buffer(0)]], device uint *to [[buffer(1)]], constant uint &n [[buffer(2)]],\n"
    "                       uint i [[thread_position_in_grid]]) { if (i < n) to[i] = from[i]; }\n";
static id<MTLComputePipelineState> copy_pipeline(void)
{
    static int made = -1;
    static id<MTLComputePipelineState> pipeline;
    if (made < 0) {
        const char *v = getenv("VICTORY_METAL_COPIES_IN_COMPUTE");
        made = 0;
        if (v && strcmp(v, "1") == 0) {
            NSError *e = nil;
            id<MTLLibrary> lib = [device newLibraryWithSource:@(COPY_SOURCE) options:nil error:&e];
            id<MTLFunction> f = [lib newFunctionWithName:@"copy_words"];
            if (f) pipeline = [device newComputePipelineStateWithFunction:f error:&e];
            made = pipeline != nil;
            fprintf(stderr, "victory_metal: VICTORY_METAL_COPIES_IN_COMPUTE=1: buffer copies beside compute work are made in its encoder%s%s\n",
                    made ? "" : ": NOT MADE: ", made ? "" : e.localizedDescription.UTF8String ?: "?");
        }
    }
    return pipeline;
}
// The K_COPYs from word `at` with only barriers between: how many, if a kernel may make them all (else 0), the word
// after the last of them, and whether a dispatch of the title's comes next.
static u64 copy_run(const u64 *w, u64 words, u64 at, u64 *end, int *dispatch)
{
    u64 n = 0;
    int plain = 1;
    *end = at;
    *dispatch = 0;
    while (at < words) {
        const u64 h = w[at], k = h & 0xffff, l = (h >> 16) & 0xffff;
        if (!l || at + l > words) break;
        if (k == K_COPY && l == 6) {
            const u64 *o = w + at + 1;
            plain &= !((o[1] | o[3] | o[4]) & 3) && o[4] && o[4] <= 1 << 20;
            n++;
            *end = at + l;
        } else if (k != K_BARRIER) {
            *dispatch = k == K_DISPATCH || (k == K_INDIRECT && l == 17 && w[at + 1] == 2);
            break;
        }
        at += l;
    }
    return plain ? n : 0;
}
static _Atomic u64 copies_made, copy_runs; // copies a kernel made, and their runs, since the mesh pull line before
static u64 pull_ring_bytes(void) { return pull_ahead() ? 1024ull << 20 : 512ull << 20; }
#define PULL_RING_BYTES pull_ring_bytes()
enum { PH_CURSOR, PH_UNITS, PH_WRAPS, PH_OVERFLOWS, PH_DRAWS, PH_GROUPS, PH_EMPTY, PH_PASS_MOST, PH_PREV_START, PH_PREV_END, PH_N00, PH_N00_X,
       PH_CULL_SEEN, PH_CULL_OUTSIDE, PH_CULL_BACK,
       PH_WORDS = 16 };
static id<MTLBuffer> pull_ring_buf, pull_head_buf;
// VICTORY_METAL_MESH_PULL with VICTORY_MEMORY_LEDGER=1: the ring's bytes the GPU took from one present to the next
// (the header's unit count as it stands at each, 64 bytes a unit), their sum, and the most of them since the ledger
// call before (under the submit lock).
static void lg_present_ring(void)
{
    static uint32_t seen;
    static int started;
    if (!lg_on() || !pull_head_buf) return;
    const uint32_t units = ((volatile const uint32_t *)pull_head_buf.contents)[PH_UNITS];
    if (started) {
        const u64 b = (u64)(uint32_t)(units - seen) * 64;
        atomic_fetch_add(&lg_v[LG_RING_UNITS], b);
        atomic_fetch_add(&lg_v[LG_RING_FRAMES], 1);
        u64 most = atomic_load(&lg_v[LG_RING_FRAME_MOST]);
        while (b > most && !atomic_compare_exchange_weak(&lg_v[LG_RING_FRAME_MOST], &most, b)) {}
    }
    seen = units;
    started = 1;
}
// VICTORY_METAL_PASS_HOIST: the largest pass of the drive so far, for `ph_group`'s limit: the most `pull_say` took
// from the GPU's running maximum, or that maximum as it stands since (the header is shared memory; a value a pass
// old is as good: it only grows within a window).
static u64 ph_largest(void)
{
    u64 most = atomic_load(&ph_pass_max);
    if (pull_head_buf) {
        const u64 now = ((volatile const uint32_t *)pull_head_buf.contents)[PH_PASS_MOST];
        if (now > most) most = now;
    }
    return most;
}
static _Atomic u64 pull_passes, pull_cmds, pull_encs, pull_unplaced, pull_said_ns, pull_none, pull_waits, pull_psets;
// Log only: runs of pulled passes one after another in a command buffer with no compute encoder of the title's
// (dispatches, depth syncs, clears) and no blit encoder opened between two of them: what one prep and one kernels'
// encoder could serve. By length (1, 2, 3, 4-7, 8-15, 16 or more): the runs and their passes. A run is counted when
// it ends (`pull_run_len`, `pull_run_broken` under the submit lock).
#define PR_BUCKETS 6
static const char *const pr_name[PR_BUCKETS] = {"1", "2", "3", "4-7", "8-15", "16+"};
static _Atomic u64 pull_run_hist[PR_BUCKETS], pull_run_passes[PR_BUCKETS];
static u64 pull_run_len;
static int pull_run_broken;
static void pull_run_close(void)
{
    if (!pull_run_len) return;
    const int b = pull_run_len == 1 ? 0 : pull_run_len == 2 ? 1 : pull_run_len == 3 ? 2 : pull_run_len < 8 ? 3 : pull_run_len < 16 ? 4 : 5;
    atomic_fetch_add(&pull_run_hist[b], 1);
    atomic_fetch_add(&pull_run_passes[b], pull_run_len);
    pull_run_len = 0;
}
static os_unfair_lock pull_lock = OS_UNFAIR_LOCK_INIT;
static uint32_t pull_seen[PH_WORDS];
// With VICTORY_METAL_GPU_TIMES: the kernels' encoders, and the render passes with pull draws (whole, and their
// vertex and fragment stages), under `pull_lock`.
static double pull_kernel_ms, pull_pass_ms, pull_pass_vms, pull_pass_fms;
static u64 pull_kernel_n, pull_pass_n;
struct pull_job { u64 args_gpu; uint32_t groups, threads, vertex_bytes, out_off; };
_Static_assert(sizeof(struct pull_job) == 24, "pull_job must match MSL PullJob (24 bytes)");
struct pull_params { uint32_t jobs, ring_bytes, ahead, n00; };
_Static_assert(sizeof(struct pull_params) == 16, "pull_params must match MSL PullParams (16 bytes)");
// A pulled draw of the command buffer: its K_PARGS operands, its 64 bytes in the scratch, its arguments in the
// argument ring, and its groups (an indirect draw's at `args_gpu`).
// VICTORY_METAL_PULL_MERGE: `run` is 0 for a draw with a kernel of its own, the draws of the run it begins, or
// PULL_IN_RUN for one after that (the run's kernel does its work); `run_off` the run's groups in the scratch.
// `mode`: how the draw culls (`pull_cull_mode`; VICTORY_METAL_PULL_CULL).
struct pull_draw { const u64 *pa; u64 out_off, toff, args_gpu, groups, run_off; uint32_t run, mode; };
#define PULL_IN_RUN (~0u)
// VICTORY_METAL_PULL_MERGE=1 (victory-gpu `pipeline::pull_merge`; off until measured): neighbouring pulled draws of a
// pass that run one compute pipeline with the same heaps and the same arguments but for their user data run as one
// dispatch of its merged form (victory-shader `Options::mesh_pull_merged`), 2 to 128 draws a run. Only the kernels
// are merged: each draw keeps its record, its place in the ring and its indexed draw in the pass, and the ring's
// contents are the same. A draw of no group takes none of the run's. After `pull_prep` has written each record's
// groups, `pull_runs` sums them to each draw's first group in the run and the run's groups; the first record's dword
// 13 (PULL_TABLE_DWORD) says where the run's table is. With VICTORY_METAL_AB=merge only every other mesh pull window
// merges. The mesh pull line counts the runs, their draws, the kernels run and what ended runs.
#define PULL_TABLE_DWORD 13
#define PULL_RUN_MAX 128
static int pull_merge_on(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_PULL_MERGE");
        on = v && strcmp(v, "1") == 0;
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_PULL_MERGE=1: runs of pulled draws of one pipeline run as one kernel (the mesh pull line counts them)\n");
    }
    return on;
}
enum { PM_RUNS, PM_DRAWS, PM_KERNELS, PM_PIPELINE, PM_HEAPS, PM_ARGS, PM_NO_FORM, PM_SPLIT, PM_NO_ROOM, PM_COUNTERS };
static _Atomic u64 pull_merge_n[PM_COUNTERS];
struct pull_run_job { uint32_t rec_off, table_off, args_off, n; };
_Static_assert(sizeof(struct pull_run_job) == 16, "pull_run_job must match MSL PullRun (16 bytes)");
// Why pulled draw `b` cannot go on the run draw `a` begins (their K_PARGS operands): a PM_* counter, -1 if it can.
// The arguments are compared as recorded, before the addresses of the record and the ring are written into them.
static int pull_run_breaks(const u64 *a, const u64 *b)
{
    if (a[6] != b[6] || a[11] != b[11]) return PM_PIPELINE;
    if (!a[11]) return PM_NO_FORM;
    if (a[2] != b[2] || a[3] != b[3]) return PM_HEAPS;
    if (a[1] != b[1] || a[4] != b[4] || a[5] != b[5]) return PM_ARGS;
    for (int i = 7; i < 14; i++) if (a[i] != b[i]) return PM_ARGS;
    const uint8_t *x = (const uint8_t *)(uintptr_t)a[0], *y = (const uint8_t *)(uintptr_t)b[0];
    const u64 len = a[1], u0 = a[12], u1 = a[12] + 4 * a[13];
    if (u1 > len || u0 > u1) return PM_ARGS;
    if (memcmp(x, y, u0) || memcmp(x + u1, y + u1, len - u1)) return PM_ARGS;
    return -1;
}
static const char *PULL_SOURCE =
    "#include <metal_stdlib>\n"
    "using namespace metal;\n"
    // `threads`: the threads of a group in its low 8 bits (128 at most), and above them the draw's cull word
    // (VICTORY_METAL_PULL_CULL, `pull_cull_mode`), which goes to dword 3 of its record. `n00`: bit 0
    // VICTORY_METAL_N00_COUNT, bit 1 VICTORY_METAL_PULL_CULL=count.
    "struct PullJob { ulong args_gpu; uint groups, threads, vertex_bytes, out_off; };\n"
    "struct PullParams { uint jobs, ring_bytes, ahead, n00; };\n"
    // The place to take next (bytes) and counters: 64-byte units taken, wraps, overflows, draws, groups, empty draws,
    // the most bytes a pass took. One prep runs at a time (encoders are in fence order): the first four and the last
    // are its first thread's alone, and so are the last two: the place of the pass before
    // (VICTORY_METAL_MESH_PULL_AHEAD). With VICTORY_METAL_N00_COUNT (`p.n00`): the indirect draws of no group whose
    // arguments are (x, 0, 0) or (x, 0, 1) or (x, 1, 0) with x above 0, and their x in all.
    // With VICTORY_METAL_PULL_CULL=count: the three cells the compute forms count in, past the ring's end, as they
    // stood when this prep ran.
    "struct PullHead { atomic_uint cursor, units, wraps, overflows, draws, groups, empty, pass_most, prev_start, prev_end, n00, n00_x,\n"
    "                  cull_seen, cull_outside, cull_back; };\n"
    "static uint groups_of(PullJob j) {\n"
    "    if (j.args_gpu == 0ul) return j.groups;\n"
    "    device const uint *a = (device const uint *)j.args_gpu;\n"
    "#ifdef MESH_N00\n"
    "    return min(a[0], 65535u);\n"
    "#else\n"
    "    return min(a[0], 65535u) * min(a[1], 1u) * min(a[2], 1u);\n"
    "#endif\n"
    "}\n"
    // The vertices, the indices, and a vertex of slack: the first vertex is a whole number of vertices from the ring's start.
    "static ulong need_of(PullJob j, uint groups) {\n"
    "    uint stride = max(j.vertex_bytes & ~3u, 4u);\n"
    "    return groups == 0u ? 0ul : ulong(groups) * ulong(j.threads & 0xffu) * ulong(stride + 12u) + ulong(stride);\n"
    "}\n"
    "kernel void pull_prep(device const PullJob *jobs [[buffer(0)]], device uchar *base [[buffer(1)]],\n"
    "                      device PullHead &head [[buffer(2)]], constant PullParams &p [[buffer(3)]],\n"
    "                      device const uint *ring [[buffer(4)]],\n"
    "                      uint lane [[thread_index_in_threadgroup]]) {\n"
    "    threadgroup ulong sums[64];\n"
    "    threadgroup ulong run[3];\n"
    // VICTORY_METAL_PULL_REPEATS=2 or 3: the header's units once this pass has its place, for dword 15 of its records.
    "#ifdef PULL_UNITS\n"
    "    threadgroup uint units_after;\n"
    "#endif\n"
    "    const uint tiles = (p.jobs + 63u) / 64u;\n"
    "    const ulong limit = ulong(p.ring_bytes);\n"
    // 1: the pass's bytes, and its place.
    "    ulong mine = 0ul;\n"
    "    for (uint t = 0u; t < tiles; t++) {\n"
    "        uint i = t * 64u + lane;\n"
    "        if (i < p.jobs) { PullJob j = jobs[i]; mine += need_of(j, groups_of(j)); }\n"
    "    }\n"
    "    sums[lane] = mine;\n"
    "    threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "    if (lane == 0u) {\n"
    "        ulong total = 0ul;\n"
    "        for (uint k = 0u; k < 64u; k++) total += sums[k];\n"
    "        uint cur = atomic_load_explicit(&head.cursor, memory_order_relaxed);\n"
    "        uint take, from, cap;\n"
    "        if (p.ahead == 0u) {\n"
    "            take = uint(min(total, limit));\n"
    "            from = cur > p.ring_bytes - take ? 0u : cur;\n"
    "            cap = p.ring_bytes;\n"
    "            if (from == 0u && cur != 0u && take != 0u) atomic_fetch_add_explicit(&head.wraps, 1u, memory_order_relaxed);\n"
    "        } else {\n"
    // The place of the pass before, [ps, pe), may still be read: the new place is outside it. An empty one (no
    // pass yet, or one of empty draws) leaves the whole ring: ps = pe = 0. The free parts are [pe, ring) and
    // [0, ps); `c` is the cursor, moved past the place before if it lies inside (it is that place's end otherwise),
    // and `room_c` what is free from it on. The first of these that holds the pass takes it: at the cursor, after
    // the place before, at the ring's start; if none does, the larger free part, and `cap` leaves the draws past
    // its end out (overflows): nothing is written outside [from, from + cap).
    "            uint ring = p.ring_bytes;\n"
    "            uint pe = min(atomic_load_explicit(&head.prev_end, memory_order_relaxed), ring);\n"
    "            uint ps = min(atomic_load_explicit(&head.prev_start, memory_order_relaxed), pe);\n"
    "            if (ps >= pe) { ps = 0u; pe = 0u; }\n"
    "            uint want = uint(min(total, limit));\n"
    "            uint c = min(cur, ring);\n"
    "            if (c >= ps && c < pe) c = pe;\n"
    "            uint room_c = c >= pe ? ring - c : ps - c;\n"
    "            uint room_hi = ring - pe;\n"
    "            uint room_lo = ps;\n"
    "            if (want <= room_c) { from = c; cap = room_c; }\n"
    "            else if (want <= room_hi) { from = pe; cap = room_hi; }\n"
    "            else if (want <= room_lo) { from = 0u; cap = room_lo; }\n"
    "            else if (room_hi >= room_lo) { from = pe; cap = room_hi; }\n"
    "            else { from = 0u; cap = room_lo; }\n"
    "            take = min(want, cap);\n"
    "            if (from < cur && take != 0u) atomic_fetch_add_explicit(&head.wraps, 1u, memory_order_relaxed);\n"
    "            atomic_store_explicit(&head.prev_start, from, memory_order_relaxed);\n"
    "            atomic_store_explicit(&head.prev_end, from + take, memory_order_relaxed);\n"
    "        }\n"
    "        atomic_store_explicit(&head.cursor, from + take, memory_order_relaxed);\n"
    "        atomic_fetch_add_explicit(&head.units, (take + 63u) / 64u, memory_order_relaxed);\n"
    "#ifdef PULL_UNITS\n"
    "        units_after = atomic_load_explicit(&head.units, memory_order_relaxed);\n"
    "#endif\n"
    "        if (take > atomic_load_explicit(&head.pass_most, memory_order_relaxed)) atomic_store_explicit(&head.pass_most, take, memory_order_relaxed);\n"
    "        run[0] = 0ul;\n"
    "        run[1] = ulong(from);\n"
    "        run[2] = ulong(cap);\n"
    "        if ((p.n00 & 2u) != 0u) {\n"
    "            device const uint *cells = ring + p.ring_bytes / 4u;\n"
    "            atomic_store_explicit(&head.cull_seen, cells[0], memory_order_relaxed);\n"
    "            atomic_store_explicit(&head.cull_outside, cells[1], memory_order_relaxed);\n"
    "            atomic_store_explicit(&head.cull_back, cells[2], memory_order_relaxed);\n"
    "        }\n"
    "    }\n"
    "    threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    // 2: each draw's place: the pass's, plus the bytes of the draws before it.
    "    for (uint t = 0u; t < tiles; t++) {\n"
    "        uint i = t * 64u + lane;\n"
    "        bool has = i < p.jobs;\n"
    "        PullJob j = jobs[has ? i : 0u];\n"
    "        uint groups = has ? groups_of(j) : 0u;\n"
    "        ulong need = has ? need_of(j, groups) : 0ul;\n"
    "        sums[lane] = need;\n"
    "        threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "        for (uint step = 1u; step < 64u; step <<= 1u) {\n"
    "            ulong add = lane >= step ? sums[lane - step] : 0ul;\n"
    "            threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "            sums[lane] += add;\n"
    "            threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "        }\n"
    "        ulong end = run[0] + sums[lane];\n"
    "        ulong tile_end = run[0] + sums[63];\n"
    "        threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "        if (lane == 0u) run[0] = tile_end;\n"
    "        threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "        if (!has) continue;\n"
    "        bool placed = groups != 0u && end <= run[2];\n"
    // (With VICTORY_METAL_MESH_N00 such a record has groups: counted all the same, the records the switch gave life.)
    "#ifdef MESH_N00\n"
    "        if ((p.n00 & 1u) != 0u && j.args_gpu != 0ul) {\n"
    "#else\n"
    "        if (groups == 0u && (p.n00 & 1u) != 0u && j.args_gpu != 0ul) {\n"
    "#endif\n"
    "            device const uint *a = (device const uint *)j.args_gpu;\n"
    "            if (a[0] != 0u && (a[1] == 0u || a[2] == 0u)) {\n"
    "                atomic_fetch_add_explicit(&head.n00, 1u, memory_order_relaxed);\n"
    "                atomic_fetch_add_explicit(&head.n00_x, min(a[0], 65535u), memory_order_relaxed);\n"
    "            }\n"
    "        }\n"
    "        if (groups == 0u) atomic_fetch_add_explicit(&head.empty, 1u, memory_order_relaxed);\n"
    "        else if (!placed) {\n"
    "            atomic_fetch_add_explicit(&head.overflows, 1u, memory_order_relaxed);\n"
    "            groups = 0u;\n"
    "        } else {\n"
    "            atomic_fetch_add_explicit(&head.draws, 1u, memory_order_relaxed);\n"
    "            atomic_fetch_add_explicit(&head.groups, groups, memory_order_relaxed);\n"
    "        }\n"
    "        uint slots = groups * (j.threads & 0xffu);\n"
    "        uint stride = max(j.vertex_bytes & ~3u, 4u);\n"
    "        uint start = placed ? uint(run[1] + end - need) : 0u;\n"
    "        uint first = (start + stride - 1u) / stride;\n"
    "        uint vertices_at = first * stride;\n"
    "        uint indices_at = vertices_at + slots * stride;\n"
    "        device uint *out = (device uint *)(base + j.out_off);\n"
    "        out[0] = vertices_at; out[1] = indices_at; out[2] = first; out[3] = j.threads >> 8u;\n"
    "        out[4] = groups; out[5] = groups != 0u ? 1u : 0u; out[6] = out[5]; out[7] = 0u;\n"
    "        out[8] = slots * 3u; out[9] = out[5]; out[10] = indices_at / 4u; out[11] = 0u; out[12] = 0u;\n"
    // VICTORY_METAL_PULL_CULL=count: the byte in the ring of the cells the compute form counts in.
    "        out[14] = p.ring_bytes;\n"
    "#ifdef PULL_UNITS\n"
    "        out[15] = units_after;\n"
    "#endif\n"
    "    }\n"
    "}\n"
    // VICTORY_METAL_PULL_MERGE, a thread group a run and a thread a draw: each draw's first group in the run's grid
    // and then the grid's end (from dword 8 of the run's table), and the run's groups, {all, 1, 1} or zeros. A
    // draw's groups are the first of the three `pull_prep` wrote in its record (dword 4). Their sum is not cut at
    // 65535 as a merged mesh draw's is (`merge_runs`): a compute grid has no such limit.
    "struct PullRun { uint rec_off, table_off, args_off, n; };\n"
    "kernel void pull_runs(device const PullRun *runs [[buffer(0)]], device uchar *base [[buffer(1)]],\n"
    "                      uint tg [[threadgroup_position_in_grid]], uint lane [[thread_index_in_threadgroup]]) {\n"
    "    threadgroup uint sums[128];\n"
    "    PullRun r = runs[tg];\n"
    "    device uint *table = (device uint *)(base + r.table_off);\n"
    "    uint groups = lane < r.n ? *(device const uint *)(base + r.rec_off + 64u * lane + 16u) : 0u;\n"
    "    sums[lane] = groups;\n"
    "    threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "    for (uint step = 1u; step < 128u; step <<= 1u) {\n"
    "        uint add = lane >= step ? sums[lane - step] : 0u;\n"
    "        threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "        sums[lane] += add;\n"
    "        threadgroup_barrier(mem_flags::mem_threadgroup);\n"
    "    }\n"
    "    if (lane < r.n) table[8u + lane] = sums[lane] - groups;\n"
    "    if (lane == 0u) {\n"
    "        uint end = sums[r.n - 1u];\n"
    "        table[8u + r.n] = end;\n"
    "        device uint *g = (device uint *)(base + r.args_off);\n"
    "        g[0] = end; g[1] = end != 0u ? 1u : 0u; g[2] = g[1]; g[3] = 0u;\n"
    "    }\n"
    "}\n";
static int pull_repeats(void);
static MTLCompileOptions *pull_prep_options(void)
{
    MTLCompileOptions *co = mesh_n00_options();
    if (pull_repeats() < 2) return co;
    if (!co) co = [MTLCompileOptions new];
    NSMutableDictionary *macros = [NSMutableDictionary dictionaryWithDictionary:co.preprocessorMacros ?: @{}];
    macros[@"PULL_UNITS"] = @1;
    co.preprocessorMacros = macros;
    return co;
}
static id<MTLComputePipelineState> pull_prep_pipeline(void)
{
    static id<MTLComputePipelineState> made;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:PULL_SOURCE] options:pull_prep_options() error:&e];
        id<MTLFunction> f = [l newFunctionWithName:@"pull_prep"];
        made = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
        if (!made) fprintf(stderr, "victory_metal: mesh pull: the prep compute did not build: %s\n", e.localizedDescription.UTF8String ?: "?");
    });
    return made;
}
// VICTORY_METAL_PULL_MERGE's sums; nil where they do not build (then no run is merged).
static id<MTLComputePipelineState> pull_runs_pipeline(void)
{
    static id<MTLComputePipelineState> made;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSError *e = nil;
        id<MTLLibrary> l = [device newLibraryWithSource:[NSString stringWithUTF8String:PULL_SOURCE] options:mesh_n00_options() error:&e];
        id<MTLFunction> f = [l newFunctionWithName:@"pull_runs"];
        made = f ? [device newComputePipelineStateWithFunction:f error:&e] : nil;
        if (made && made.maxTotalThreadsPerThreadgroup < PULL_RUN_MAX) made = nil;
        if (!made) fprintf(stderr, "victory_metal: VICTORY_METAL_PULL_MERGE: the runs' sums did not build; no run is merged: %s\n", e.localizedDescription.UTF8String ?: "?");
    });
    return made;
}
// The scratch ring and its header (the place to take next and the counters, which the GPU keeps), made at the first
// pulled draw; nil where that fails (pulled draws then draw nothing, and are counted).
static id<MTLBuffer> pull_ring(void)
{
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        if (!pull_prep_pipeline()) return;
        // (VICTORY_METAL_PULL_REPEATS=2 and 3 read vertices there.)
        const MTLResourceOptions ring_kept = pull_repeats() >= 2 ? MTLResourceStorageModeShared : MTLResourceStorageModePrivate;
        id<MTLBuffer> ring = lg_buffer(LG_RING, PULL_RING_BYTES, ring_kept | MTLResourceHazardTrackingModeUntracked);
        id<MTLBuffer> head = lg_buffer(LG_RING, 4 * PH_WORDS, MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked);
        if (!ring || !head) {
            fprintf(stderr, "victory_metal: mesh pull: NO %llu MiB SCRATCH RING: pulled draws draw nothing (run without VICTORY_METAL_MESH_PULL)\n", PULL_RING_BYTES >> 20);
            return;
        }
        memset(head.contents, 0, 4 * PH_WORDS);
        ring.label = @"mesh pull scratch ring";
        make_resident_now(ring);
        make_resident_now(head);
        pfence[0] = [device newFence];
        pfence[1] = [device newFence];
        pfence_armed[0] = pfence_armed[1] = 0;
        pull_head_buf = head;
        pull_ring_buf = ring;
        fprintf(stderr, "victory_metal: mesh pull (VICTORY_METAL_MESH_PULL): a %llu MiB scratch ring; kernels %s; their dispatches %s\n",
                PULL_RING_BYTES >> 20,
                pull_ahead() ? "wait for the vertex stage of the pulled pass before the last (VICTORY_METAL_MESH_PULL_AHEAD=1)"
                             : "wait for the vertex stage of the last pulled pass",
                pull_sort() ? "by compute pipeline (VICTORY_METAL_MESH_PULL_SORT=1)" : "in the draws' order");
    });
    return pull_ring_buf;
}
// VICTORY_METAL_GPU_TIMES: an encoder with pulled draws (`gt_rec.pull`): the kernels' compute encoder (kind 0), or a
// render pass (kind 1) with its vertex and fragment stages (`vms` below 0: no stage timestamps).
static void pull_gpu_note(int kind, double ms, double vms, double fms)
{
    os_unfair_lock_lock(&pull_lock);
    if (kind == 0) { pull_kernel_ms += ms; pull_kernel_n++; }
    else if (kind == 1) { pull_pass_ms += ms; pull_pass_n++; if (vms >= 0) { pull_pass_vms += vms; pull_pass_fms += fms; } }
    os_unfair_lock_unlock(&pull_lock);
}

// VICTORY_METAL_PULL_REPEATS=1, 2 or 3 (off by default; log only, with VICTORY_METAL_MESH_PULL=1): how many pulled draws
// of a frame prepare what an earlier draw of the same frame prepared already, and what that is of the kernels' time.
// The submitting thread notes a line a pulled draw (`pr_note`: a hash of its mesh program, heaps and root arguments,
// its compute form, and how many of the title's dispatches, copies, clears and uploads were encoded before it); when
// the command buffer is done, a queue of its own reads each draw's groups from the scratch, where `pull_prep` wrote
// them (an indirect draw's too), and looks for an earlier draw in the frame's table (`pr_take`). So a draw of no group
// neither is a repeat nor has any, and equal draws whose groups differ are none. In the order looked for:
//   as it is: the same program, heaps, arguments, groups and compute form: that draw's vertices would do;
//   another form: the same but for the compute form (VICTORY_METAL_PULL_LEAN makes one a set of channels read);
//   same user data, other root views: the same program, user data and groups, other root arguments. The user data are
//   the title's root constants and, with them, where in the view heap its tables begin and a root view's index and
//   offset there: so a draw whose tables or root views the title put at a new place is NOT found, equal or not. None
//   in these three lines says only that no two draws had the same arguments, not that no two made the same vertices
//   (=3 looks at that).
// The earlier draw is the last such one. In the same pass it is safe to use: a pass's kernels all run before it. In
// an earlier pass: "nothing between" is no dispatch, copy, clear or upload of the title's encoded between the two;
// otherwise the data may have changed, and the line says what was between. Not seen at all: what the title's own
// threads write into memory, and what a pixel or mesh program writes.
// The kernels' time (VICTORY_METAL_GPU_TIMES=1; with VICTORY_METAL_PULL_ONE_ENC the prep's is in it) is shared out in
// each pass by vertices, and by bytes written: two estimates, neither knows how long a program is.
// =2: a few of the "as it is" repeats a frame are compared vertex by vertex in the ring, which is then shared memory
// and not private (so the kernels' time is not to be compared with other runs'); `pr_check`.
// =3 (the ring shared as well): of every 8th frame, what the kernels wrote, whatever the arguments were: `pr_output`.
static int pull_repeats(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_PULL_REPEATS");
        on = v && v[0] >= '1' && v[0] <= '3' && !v[1] ? v[0] - '0' : 0;
        if (v && v[0] && !on && strcmp(v, "0")) fprintf(stderr, "victory_metal: VICTORY_METAL_PULL_REPEATS=%s: unknown (1, 2, 3), off\n", v);
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_PULL_REPEATS=%d: pulled draws that prepare what the frame has already are counted%s\n", on,
                        on >= 2 ? "; =2 and =3: THE SCRATCH RING IS SHARED MEMORY: do not compare the kernels' time with other runs'" : "");
    }
    return on;
}
enum { PR_COMPUTE, PR_COPIES, PR_CLEARS, PR_UPLOADS, PR_EPOCHS };
static uint32_t pr_epoch[PR_EPOCHS], pr_pass_no; // so far (under the submit lock)
enum { PR_INDIRECT = 1, PR_OTHERS = 2, PR_CLEARING = 4 }; // the draw is indirect; its pass has other draws; clears a target
struct pr_draw { u64 full, loose, form, program; uint32_t pass, out_off, threads, stride, flags, epoch[PR_EPOCHS]; int32_t enc; float ms; };
enum { PR_AS_IS, PR_FORM, PR_ADDRESSES, PR_NEW, PR_CLASSES };
enum { PR_SAME_PASS, PR_NOTHING, PR_ONE, PR_MORE_COMPUTE = PR_ONE + PR_EPOCHS, PR_MORE, PR_STATES }; // PR_ONE + k: epoch k alone
struct pr_sum { u64 draws, indirect, groups, vertices; double by_vertices, by_bytes; };
// What a comparison gave: the same, not, its place in the ring perhaps taken again, no budget left.
enum { PR_SAME, PR_DIFFERS, PR_TAKEN, PR_BUDGET, PR_CHECKS };
// =3: what a draw wrote, against the frame's earlier draws: all of it the same; the first four dwords of each vertex
// alone, by the same mesh program or by another; neither; no triangle left to look at; the ring's place taken again.
enum { PR_OUT_WHOLE, PR_OUT_FOUR, PR_OUT_FOUR_OTHER, PR_OUT_NEW, PR_OUT_BLANK, PR_OUT_UNREAD, PR_OUTS };
struct pr_counts {
    struct pr_sum sum[PR_CLASSES][PR_STATES];
    u64 frames, empty, bytes, passes, empty_passes, alone_passes, idle_passes, untimed, unplaced, late, most;
    u64 check[PR_STATES][PR_CHECKS], check_bytes, note_ns, take_ns, check_ns; // the repeats compared, by what was between
    u64 out[PR_OUTS], out_frames, pairs[2], differ[2]; // =3 (`pr_output`): draws by what they wrote; pairs and their dwords
    double out_ms[PR_OUTS];
    u64 thinner; // draws of "another form" whose earlier one wrote fewer bytes a vertex: its vertices would not do
    double ms, empty_ms;
};
// The frame's draws by key (a place of another frame is free), used by `pr_queue` alone, as all below.
enum { PR_PLACE_BITS = 16, PR_PLACES = 1 << PR_PLACE_BITS, PR_PLACES_MOST = PR_PLACES / 4 * 3, PR_KEYS = 3 };
struct pr_place { u64 key, frame, program, out; uint32_t kept, pass, epoch[PR_EPOCHS], vertices_at, indices_at, first, units, stride; };
static struct pr_place *pr_places;
static struct pr_counts pr_now, pr_all;
static u64 pr_frame, pr_used, pr_said_ns;
static _Atomic u64 pr_note_ns, pr_kept; // pr_kept: scratches made anew as one that was free had records still to be read
static dispatch_queue_t pr_queue(void)
{
    static dispatch_queue_t made;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        pr_places = calloc(PR_PLACES, sizeof *pr_places);
        made = dispatch_queue_create("victory.pull-repeats", dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_UTILITY, 0));
    });
    return made;
}
static u64 pr_mix(u64 h, const void *bytes, u64 n)
{
    const uint8_t *b = bytes;
    while (n) {
        u64 v = 0;
        const u64 k = n < 8 ? n : 8;
        memcpy(&v, b, k);
        h = (h ^ v) * 0x9e3779b97f4a7c15ull;
        h ^= h >> 32;
        b += k; n -= k;
    }
    return h;
}
static u64 pr_mix2(u64 h, u64 a, u64 b) { const u64 v[2] = {a, b}; return pr_mix(h, v, sizeof v); }
// One pulled draw's line (under the submit lock). `pa`: its K_PARGS operands; its record's and the ring's address are
// still 0 in the arguments there.
static struct pr_draw pr_note(const struct pull_draw *pd, int indirect, uint32_t flags)
{
    const u64 *pa = pd->pa;
    const uint8_t *args = (const uint8_t *)(uintptr_t)pa[0];
    struct pr_draw d = { .pass = pr_pass_no, .out_off = (uint32_t)pd->out_off, .threads = (uint32_t)(pa[8] * pa[9] * pa[10]),
                         .stride = (uint32_t)pa[7], .flags = flags | (indirect ? PR_INDIRECT : 0), .enc = -1, .ms = -1 };
    d.full = pr_mix(pr_mix(pr_mix2(1, pa[14], pa[1]), pa + 2, 16), args, pa[1]);
    const u64 user = pa[12] <= pa[1] ? pa[12] : pa[1], user_bytes = 4 * pa[13] <= pa[1] - user ? 4 * pa[13] : pa[1] - user;
    d.loose = pr_mix(pr_mix2(2, pa[14], pa[1]), args + user, user_bytes);
    d.form = pr_mix2(3, pa[15], pd->mode); // (VICTORY_METAL_PULL_CULL: what a form leaves out goes by the draw's mode)
    d.program = pa[14];
    memcpy(d.epoch, pr_epoch, sizeof d.epoch);
    return d;
}
// The place of `key` in the frame's table, or the free one where it would go.
static struct pr_place *pr_find(u64 key)
{
    uint32_t i = (uint32_t)(key >> (64 - PR_PLACE_BITS));
    while (pr_places[i].frame == pr_frame && pr_places[i].key != key) i = (i + 1) & (PR_PLACES - 1);
    return &pr_places[i];
}
// =2: whether what a pass wrote in the ring may have been written over since; `units`: the header's count before that
// pass took its place. The place goes round, so it may once the bytes taken since (that pass's own with them) come to
// the ring's size less what a wrap can skip (the largest pass) and what the command buffers still running may have
// taken unseen (two of the largest seen so far).
static u64 pr_buffer_most;
static int pr_taken_again(uint32_t units)
{
    const uint32_t now = ((volatile const uint32_t *)pull_head_buf.contents)[PH_UNITS];
    return (u64)(uint32_t)(now - units) * 64 + ph_largest() + 2 * pr_buffer_most >= PULL_RING_BYTES;
}
// =2: at most so many repeats a frame are compared, by what was between (those in the same pass check the check: they
// must be the same), and so many bytes of the ring read for it.
static const u64 PR_CHECK_PAIRS[PR_STATES] = {4, 6, 8, 2, 2, 2, 4, 2}, PR_CHECK_BYTES = 4ull << 20;
static u64 pr_pairs[PR_STATES], pr_pairs_before[PR_STATES], pr_checked[PR_STATES], pr_frame_bytes;
static int pr_check(const struct pr_place *was, const struct pr_place *is, u64 vertices, uint32_t stride)
{
    static uint64_t seen[1024];
    const u64 bytes = 2 * vertices * (stride + 12);
    if (vertices > 64 * 1024 || pr_frame_bytes + bytes > PR_CHECK_BYTES) return PR_BUDGET;
    if (pr_taken_again(was->units)) return PR_TAKEN;
    pr_frame_bytes += bytes;
    pr_now.check_bytes += bytes;
    memset(seen, 0, sizeof seen);
    const uint8_t *ring = pull_ring_buf.contents;
    const uint32_t *ia = (const uint32_t *)(const void *)(ring + was->indices_at), *ib = (const uint32_t *)(const void *)(ring + is->indices_at);
    int same = 1;
    // (By the indices: a vertex none names may never have been written.)
    for (u64 i = 0; same && i < 3 * vertices; i++) {
        const uint32_t a = ia[i] - was->first, b = ib[i] - is->first;
        if (a != b) same = 0;
        else if (a < vertices && !(seen[a >> 6] >> (a & 63) & 1)) {
            seen[a >> 6] |= 1ull << (a & 63);
            same = memcmp(ring + was->vertices_at + (u64)a * stride, ring + is->vertices_at + (u64)a * stride, stride) == 0;
        }
    }
    atomic_thread_fence(memory_order_seq_cst);
    return pr_taken_again(was->units) ? PR_TAKEN : same ? PR_SAME : PR_DIFFERS;
}
// =3: whether two draws made the same vertices, by the ring and not by their arguments: 64 of a draw's triangles, evenly
// spread, their indices and their vertices, bit for bit. Two draws whose arguments differ in an address alone and whose
// data are equal write the same; so where no two write the same no two could share their vertices, whatever address or
// offset is left out of a comparison. (The other way round "the same" is of the triangles looked at.) Then what hides
// or tells such draws from each other: of a draw and the last earlier one with its output, and of a draw and the last
// earlier one of its program and groups whose output differs, which dwords of the root arguments differ. A dword of the
// user data is called u<number>, one outside them b<its byte>; what each is the runtime's "pull words" lines say, by
// program (a root constant, a table's place in the view heap, a root view's index or offset).
enum { PR_WORDS = 96, PR_KEPT = 8192, PR_PROGRAMS = 256, PR_EVERY = 8, PR_TRIANGLES = 64 };
struct pr_args { uint32_t n, user, user_n, words[PR_WORDS]; };
struct pr_program { u64 program; uint32_t user, user_n, pairs[2], differ[2], times[2][PR_WORDS], example[2][PR_WORDS][2][2]; };
static struct pr_args *pr_kept_args;     // of the frame looked at, PR_KEPT of them
static struct pr_program *pr_programs;   // since the last line
static uint32_t pr_kept_n, pr_programs_n;
static u64 pr_out_frame, pr_kept_none, pr_programs_none;
// (Under the submit lock, beside `pr_note`.)
static void pr_note_args(struct pr_args *to, const u64 *pa)
{
    const u64 n = pa[1] / 4 < PR_WORDS ? pa[1] / 4 : PR_WORDS, user = pa[12] / 4 < n ? pa[12] / 4 : n;
    to->n = (uint32_t)n; to->user = (uint32_t)user; to->user_n = (uint32_t)(pa[13] < n - user ? pa[13] : n - user);
    memcpy(to->words, (const void *)(uintptr_t)pa[0], n * 4);
}
static void pr_pair(u64 program, int other, const struct pr_args *was, const struct pr_args *is)
{
    struct pr_program *p = NULL;
    for (uint32_t i = 0; i < pr_programs_n && !p; i++) if (pr_programs[i].program == program) p = &pr_programs[i];
    if (!p) {
        if (pr_programs_n == PR_PROGRAMS) { pr_programs_none++; return; }
        p = &pr_programs[pr_programs_n++];
        memset(p, 0, sizeof *p);
        p->program = program; p->user = is->user; p->user_n = is->user_n;
    }
    p->pairs[other]++; pr_now.pairs[other]++;
    for (uint32_t k = 0; k < is->n && k < was->n; k++) {
        if (is->words[k] == was->words[k]) continue;
        const uint32_t t = p->times[other][k]++;
        if (t < 2) { p->example[other][k][t][0] = was->words[k]; p->example[other][k][t][1] = is->words[k]; }
        p->differ[other]++; pr_now.differ[other]++;
    }
}
// Finds `key`'s earlier draw, if the frame has one (copied to `was`), and puts `is` in its place.
static int pr_swap(u64 key, const struct pr_place *is, struct pr_place *was)
{
    struct pr_place *at = pr_find(key);
    const int found = at->frame == pr_frame;
    if (found) *was = *at;
    else if (pr_used >= PR_PLACES_MOST) { pr_now.unplaced++; return 0; }
    else pr_used++;
    *at = *is;
    at->key = key;
    return found;
}
static void pr_output(struct pr_place is, const struct pr_args *args, u64 program, u64 groups, u64 v, double ms)
{
    struct pr_counts *c = &pr_now;
    const uint8_t *ring = pull_ring_buf.contents;
    const uint32_t *index = (const uint32_t *)(const void *)(ring + is.indices_at);
    const uint32_t stride = is.stride & ~3u, four = stride < 16 ? stride : 16;
    u64 whole = pr_mix2(5, groups, v), first = pr_mix2(6, groups, v), live = 0;
    int class = PR_OUT_UNREAD;
    if (!pr_taken_again(is.units)) {
        const u64 looked = v < PR_TRIANGLES ? v : PR_TRIANGLES;
        for (u64 k = 0; k < looked; k++) {
            const uint32_t *t = index + 3 * (k * v / looked);
            const uint32_t a[3] = { t[0] - is.first, t[1] - is.first, t[2] - is.first };
            whole = pr_mix(whole, a, sizeof a); first = pr_mix(first, a, sizeof a);
            // (A triangle left out has one vertex three times; a vertex it names may never have been written.)
            if (a[0] == a[1] || a[1] == a[2] || a[0] == a[2] || a[0] >= v || a[1] >= v || a[2] >= v) continue;
            live++;
            for (int q = 0; q < 3; q++) {
                const uint8_t *at = ring + is.vertices_at + (u64)a[q] * stride;
                first = pr_mix(first, at, four);
                whole = pr_mix(whole, at, stride);
            }
        }
        atomic_thread_fence(memory_order_seq_cst);
        if (!pr_taken_again(is.units)) class = live ? PR_OUT_NEW : PR_OUT_BLANK;
    }
    if (class == PR_OUT_NEW) {
        if (pr_kept_n == PR_KEPT) { pr_kept_none++; return; }
        is.kept = pr_kept_n++;
        pr_kept_args[is.kept] = *args;
        is.program = program; is.out = whole;
        struct pr_place was;
        // (Every key gets this draw, so the earlier draw is always the last one with it.)
        const int same = pr_swap(pr_mix(pr_mix2(7, program, stride), &whole, 8), &is, &was);
        if (same) { class = PR_OUT_WHOLE; pr_pair(program, 0, &pr_kept_args[was.kept], args); }
        if (pr_swap(pr_mix2(8, first, 0), &is, &was) && !same) class = was.program == program ? PR_OUT_FOUR : PR_OUT_FOUR_OTHER;
        if (pr_swap(pr_mix(pr_mix2(9, program, groups), &v, 8), &is, &was) && was.out != whole) pr_pair(program, 1, &pr_kept_args[was.kept], args);
    }
    c->out[class]++;
    c->out_ms[class] += ms;
}
static void pr_say_output(void)
{
    static const char *const name[PR_OUTS] = {"the same vertices as an earlier draw of the program", "the same first four dwords of each vertex, the same program",
                                              "the same first four dwords, another mesh program", "neither", "no triangle left among those looked at",
                                              "not read, the ring's place perhaps taken again"};
    struct pr_counts *c = &pr_now;
    const double f = c->out_frames ? (double)c->out_frames : 1.0;
    char line[2400];
    int n = 0;
    #define PR_ADD(...) do { if (n < (int)sizeof line - 1) n += snprintf(line + n, sizeof line - (size_t)n, __VA_ARGS__); } while (0)
    PR_ADD("victory_metal: pull output (VICTORY_METAL_PULL_REPEATS=3; %llu frames looked at, one in %d; %d triangles a draw; a frame: draws/kernel ms by vertices):",
           c->out_frames, PR_EVERY, PR_TRIANGLES);
    for (int k = 0; k < PR_OUTS; k++) PR_ADD("%s %s %.1f/%.2f", k ? ";" : "", name[k], (double)c->out[k] / f, c->out_ms[k] / f);
    PR_ADD("; dwords of the arguments that differ from the earlier draw's: with the same vertices %.1f (%.1f pairs), same program and groups but other vertices %.1f (%.1f)",
           c->pairs[0] ? (double)c->differ[0] / (double)c->pairs[0] : 0.0, (double)c->pairs[0] / f,
           c->pairs[1] ? (double)c->differ[1] / (double)c->pairs[1] : 0.0, (double)c->pairs[1] / f);
    if (pr_kept_none | pr_programs_none) PR_ADD("; NO ROOM: draws %llu, programs' pairs %llu", pr_kept_none, pr_programs_none);
    fprintf(stderr, "%s\n", line);
    // The programs with the most pairs of the same vertices, then the most of other ones: four of each at most.
    uint64_t said[PR_PROGRAMS / 64] = {0};
    for (int lines = 0; lines < 8; lines++) {
        const int other = lines >= 4;
        int best = -1;
        for (uint32_t i = 0; i < pr_programs_n; i++)
            if (pr_programs[i].pairs[other] && !(said[i >> 6] >> (i & 63) & 1) && (best < 0 || pr_programs[i].pairs[other] > pr_programs[best].pairs[other])) best = (int)i;
        if (best < 0) continue;
        said[best >> 6] |= 1ull << (best & 63);
        struct pr_program *p = &pr_programs[best];
        n = 0;
        PR_ADD("victory_metal: pull words, program %016llx (user data: %u dwords from byte %u):", p->program, p->user_n, 4 * p->user);
        for (int o = 0; o < 2; o++) {
            PR_ADD("%s %s %u pairs, %.1f dwords differ:", o ? ";" : "", o ? "OTHER vertices" : "the SAME vertices", p->pairs[o],
                   p->pairs[o] ? (double)p->differ[o] / p->pairs[o] : 0.0);
            // (The dwords that differ the most often; `times` is used up by it.)
            for (int m = 0; m < 10; m++) {
                int k = -1;
                for (int q = 0; q < PR_WORDS; q++) if (p->times[o][q] && (k < 0 || p->times[o][q] > p->times[o][k])) k = q;
                if (k < 0) break;
                const uint32_t t = p->times[o][k], w = (uint32_t)k;
                if (w >= p->user && w < p->user + p->user_n) PR_ADD(" u%u", w - p->user);
                else PR_ADD(" b%u", 4 * w);
                PR_ADD(" x%u (%x>%x", t, p->example[o][k][0][0], p->example[o][k][0][1]);
                if (t > 1) PR_ADD(", %x>%x", p->example[o][k][1][0], p->example[o][k][1][1]);
                PR_ADD(")");
                p->times[o][k] = 0;
            }
        }
        fprintf(stderr, "%s\n", line);
    }
    #undef PR_ADD
    pr_programs_n = 0; pr_kept_none = pr_programs_none = 0;
}
static void pr_say(void)
{
    static const char *const class_name[PR_CLASSES] = {"as it is", "another form", "same user data, other root views", "not seen before"};
    static const char *const state_name[PR_STATES] = {"same pass", "another pass, nothing between", "dispatches between", "copies between", "clears between",
                                                      "uploads between", "several with dispatches", "several without"};
    const u64 now = now_ns();
    if (!pr_said_ns) pr_said_ns = now;
    if (now - pr_said_ns < 5000000000ull) return;
    pr_said_ns = now;
    struct pr_counts *c = &pr_now;
    c->note_ns = atomic_exchange(&pr_note_ns, 0);
    const double f = c->frames ? (double)c->frames : 1.0;
    char line[2400];
    int n;
    #define PR_ADD(...) do { if (n < (int)sizeof line - 1) n += snprintf(line + n, sizeof line - (size_t)n, __VA_ARGS__); } while (0)
    struct pr_sum all = {0};
    for (int k = 0; k < PR_CLASSES; k++) for (int s = 0; s < PR_STATES; s++) {
        all.draws += c->sum[k][s].draws; all.indirect += c->sum[k][s].indirect;
        all.groups += c->sum[k][s].groups; all.vertices += c->sum[k][s].vertices;
    }
    n = 0;
    PR_ADD("victory_metal: pull repeats (VICTORY_METAL_PULL_REPEATS=%d, 5 s, %llu frames; all a frame): pulled draws with groups %.0f (indirect %.0f), "
           "empty %.0f; groups %.0f, vertices %.0f, %.1f MiB; kernels %.2f ms, of them in passes of empty draws alone %.2f; passes with pulled draws %.1f, "
           "all of them empty %.1f, of those no other draw %.1f, and no clear %.1f; own cost: submitting thread %.3f ms, its own queue %.3f ms",
           pull_repeats(), c->frames, (double)all.draws / f, (double)all.indirect / f, (double)c->empty / f, (double)all.groups / f, (double)all.vertices / f,
           (double)c->bytes / f / 1048576.0, c->ms / f, c->empty_ms / f, (double)c->passes / f, (double)c->empty_passes / f, (double)c->alone_passes / f,
           (double)c->idle_passes / f, (double)c->note_ns / f * 1e-6, (double)c->take_ns / f * 1e-6);
    if (pull_repeats() == 2) PR_ADD(" (comparing %.3f ms of it)", (double)c->check_ns / f * 1e-6);
    PR_ADD("; table: at most %llu of %d places, NO ROOM %llu draws; passes without a time %llu; command buffers out of order %llu; "
           "scratches made anew as the free one was not read yet %llu",
           c->most, PR_PLACES_MOST, c->unplaced, c->untimed, c->late, atomic_exchange(&pr_kept, 0));
    fprintf(stderr, "%s\n", line);
    for (int k = 0; k < PR_CLASSES; k++) {
        int any = 0;
        n = 0;
        PR_ADD("victory_metal: pull repeats, %s (a frame: draws/indirect of them/groups/vertices/kernel ms by vertices/by bytes):", class_name[k]);
        for (int s = 0; s < (k == PR_NEW ? 1 : PR_STATES); s++) {
            const struct pr_sum *q = &c->sum[k][s];
            if (!q->draws) continue; // (a line names only what came)
            PR_ADD("%s%s %.1f/%.1f/%.0f/%.0f/%.2f/%.2f", any++ ? "; " : " ", k == PR_NEW ? "all" : state_name[s], (double)q->draws / f, (double)q->indirect / f,
                   (double)q->groups / f, (double)q->vertices / f, q->by_vertices / f, q->by_bytes / f);
        }
        if (!any) PR_ADD(" none");
        if (k == PR_FORM && c->thinner) PR_ADD("; of them after one that wrote fewer bytes a vertex %.1f", (double)c->thinner / f);
        fprintf(stderr, "%s\n", line);
    }
    if (pull_repeats() == 2) {
        n = 0;
        PR_ADD("victory_metal: pull repeats, vertices compared (5 s; at most %llu MiB a frame read, %.2f read)", PR_CHECK_BYTES >> 20,
               (double)c->check_bytes / f / 1048576.0);
        PR_ADD(" (the same/DIFFERENT/not compared as the ring's place was perhaps taken again/not compared for the limit):");
        int any = 0;
        for (int w = 0; w < PR_STATES; w++) {
            const u64 *q = c->check[w];
            if (!(q[PR_SAME] | q[PR_DIFFERS] | q[PR_TAKEN] | q[PR_BUDGET])) continue;
            PR_ADD("%s%s%s %llu/%llu/%llu/%llu", any++ ? "; " : " ", state_name[w], w == PR_SAME_PASS ? " (must be the same)" : "", q[PR_SAME], q[PR_DIFFERS], q[PR_TAKEN],
                   q[PR_BUDGET]);
        }
        if (!any) PR_ADD(" none");
        fprintf(stderr, "%s\n", line);
    }
    #undef PR_ADD
    if (pull_repeats() == 3) pr_say_output();
    // (The tests' totals: whole numbers alone.)
    for (int k = 0; k < PR_OUTS; k++) pr_all.out[k] += c->out[k];
    for (int k = 0; k < 2; k++) { pr_all.pairs[k] += c->pairs[k]; pr_all.differ[k] += c->differ[k]; }
    pr_all.out_frames += c->out_frames;
    for (int k = 0; k < PR_CLASSES; k++) for (int s = 0; s < PR_STATES; s++) pr_all.sum[k][s].draws += c->sum[k][s].draws;
    for (int w = 0; w < PR_STATES; w++) for (int q = 0; q < PR_CHECKS; q++) pr_all.check[w][q] += c->check[w][q];
    pr_all.empty += c->empty; pr_all.passes += c->passes; pr_all.empty_passes += c->empty_passes; pr_all.alone_passes += c->alone_passes;
    pr_all.idle_passes += c->idle_passes; pr_all.unplaced += c->unplaced;
    memset(c, 0, sizeof *c);
}
// The draws of a command buffer that is done, in the order of their encoding (on `pr_queue`); `args`: theirs, in a frame
// that =3 looks at.
static void pr_take(const struct pr_draw *d, const struct pr_args *args, u64 n, u64 frame, const uint8_t *scratch)
{
    const u64 began = now_ns();
    struct pr_counts *c = &pr_now;
    if (!pr_places || frame < pr_frame) { c->late++; return; }
    if (frame > pr_frame) {
        pr_frame = frame; pr_used = 0; c->frames++;
        for (int w = 0; w < PR_STATES; w++) { pr_pairs_before[w] = pr_pairs[w]; pr_pairs[w] = pr_checked[w] = 0; }
        pr_frame_bytes = 0;
    }
    if (args && !pr_kept_args) {
        pr_kept_args = calloc(PR_KEPT, sizeof *pr_kept_args);
        pr_programs = calloc(PR_PROGRAMS, sizeof *pr_programs);
    }
    if (!pr_kept_args || !pr_programs || !pull_ring_buf) args = NULL;
    if (args && pr_out_frame != frame) { pr_out_frame = frame; pr_kept_n = 0; c->out_frames++; }
    #define PR_RECORD(q_) ((const uint32_t *)(const void *)(scratch + d[q_].out_off))
    u64 buffer = 0; // what the ring gave the buffer's passes
    for (u64 at = 0; at < n;) {
        u64 end = at, vertices = 0, bytes = 0, need = 0;
        for (; end < n && d[end].pass == d[at].pass; end++) {
            const u64 v = (u64)PR_RECORD(end)[4] * d[end].threads;
            const u64 stride = d[end].stride >= 4 ? d[end].stride & ~3u : 4;
            vertices += v; bytes += v * (d[end].stride + 12);
            if (v) need += v * (stride + 12) + stride; // (as `pull_prep`'s need_of)
        }
        const u64 taken = (need + 63) / 64; // what the pass took in the ring, as the header counts it
        buffer += taken * 64;
        const double ms = d[at].ms;
        c->passes++;
        if (ms >= 0) c->ms += ms;
        else c->untimed++;
        if (!vertices) {
            c->empty_passes++;
            if (ms >= 0) c->empty_ms += ms;
            if (!(d[at].flags & PR_OTHERS)) { c->alone_passes++; if (!(d[at].flags & PR_CLEARING)) c->idle_passes++; }
        }
        c->bytes += bytes;
        for (; at < end; at++) {
            const uint32_t *r = PR_RECORD(at);
            const u64 groups = r[4], v = groups * d[at].threads;
            if (!v) { c->empty++; continue; }
            const u64 keys[PR_KEYS] = { pr_mix2(d[at].full, groups, d[at].form), pr_mix2(d[at].full, groups, 0), pr_mix2(d[at].loose, groups, 0) };
            struct pr_place is = { .frame = pr_frame, .pass = d[at].pass, .vertices_at = r[0], .indices_at = r[1], .first = r[2],
                                   .units = r[15] - (uint32_t)taken, .stride = d[at].stride };
            memcpy(is.epoch, d[at].epoch, sizeof is.epoch);
            int class = PR_NEW, state = 0;
            for (int k = 0; k < PR_KEYS && class == PR_NEW; k++) {
                const struct pr_place *was = pr_find(keys[k]);
                if (was->frame != pr_frame) continue;
                class = k;
                if (was->pass == is.pass) state = PR_SAME_PASS;
                else {
                    int kinds = 0, last = 0;
                    for (int q = 0; q < PR_EPOCHS; q++) if (was->epoch[q] != is.epoch[q]) { kinds++; last = q; }
                    state = !kinds ? PR_NOTHING : kinds == 1 ? PR_ONE + last : was->epoch[PR_COMPUTE] != is.epoch[PR_COMPUTE] ? PR_MORE_COMPUTE : PR_MORE;
                }
                if (class == PR_FORM && was->stride < is.stride) c->thinner++;
                if (class == PR_AS_IS && pull_repeats() == 2) {
                    // One in so many, by the frame before's number of them, so that they come from all over the frame.
                    const int w = state;
                    const u64 every = pr_pairs_before[w] / PR_CHECK_PAIRS[w] + 1;
                    if ((pr_pairs[w]++ + frame) % every == 0 && pr_checked[w] < PR_CHECK_PAIRS[w]) {
                        const u64 t0 = now_ns();
                        pr_checked[w]++;
                        c->check[w][pr_check(was, &is, v, d[at].stride)]++;
                        c->check_ns += now_ns() - t0;
                    }
                }
            }
            int placed = 1;
            for (int k = 0; k < PR_KEYS; k++) {
                struct pr_place *to = pr_find(keys[k]);
                if (to->frame != pr_frame) {
                    if (pr_used >= PR_PLACES_MOST) { placed = 0; continue; }
                    pr_used++;
                }
                is.key = keys[k];
                *to = is;
            }
            if (!placed) c->unplaced++;
            if (args) pr_output(is, &args[at], d[at].program, groups, v, ms >= 0 ? ms * (double)v / (double)vertices : 0.0);
            struct pr_sum *s = &c->sum[class][state];
            s->draws++; s->indirect += d[at].flags & PR_INDIRECT; s->groups += groups; s->vertices += v;
            if (ms >= 0) {
                s->by_vertices += ms * (double)v / (double)vertices;
                s->by_bytes += ms * (double)(v * (d[at].stride + 12)) / (double)bytes;
            }
        }
    }
    #undef PR_RECORD
    if (buffer > pr_buffer_most) pr_buffer_most = buffer;
    if (pr_used > c->most) c->most = pr_used;
    c->take_ns += now_ns() - began;
    pr_say();
}
// (Tests.) `ring`: 1 + the ring's storage mode, 0 without one; then the counts since the start.
struct pr_test_args { u64 on, ring, draws[PR_CLASSES][PR_STATES], empty, passes, empty_passes, alone_passes, idle_passes, unplaced, check[PR_STATES][PR_CHECKS]; };
static NTSTATUS pr_test(void *p)
{
    struct pr_test_args *a = p;
    a->on = (u64)pull_repeats();
    a->ring = pull_ring_buf ? 1 + (u64)pull_ring_buf.storageMode : 0;
    if (!a->on) return 0;
    dispatch_sync(pr_queue(), ^{
        for (int k = 0; k < PR_CLASSES; k++) for (int s = 0; s < PR_STATES; s++) a->draws[k][s] = pr_all.sum[k][s].draws + pr_now.sum[k][s].draws;
        for (int w = 0; w < PR_STATES; w++) for (int q = 0; q < PR_CHECKS; q++) a->check[w][q] = pr_all.check[w][q] + pr_now.check[w][q];
        a->empty = pr_all.empty + pr_now.empty; a->passes = pr_all.passes + pr_now.passes;
        a->empty_passes = pr_all.empty_passes + pr_now.empty_passes; a->alone_passes = pr_all.alone_passes + pr_now.alone_passes;
        a->idle_passes = pr_all.idle_passes + pr_now.idle_passes; a->unplaced = pr_all.unplaced + pr_now.unplaced;
        // (=3 compares no pairs the way =2 does: its own counts are there.)
        if (a->on == 3) {
            for (int k = 0; k < PR_OUTS; k++) a->check[k / 4][k % 4] = pr_all.out[k] + pr_now.out[k];
            a->check[1][2] = pr_all.out_frames + pr_now.out_frames;
            for (int k = 0; k < 2; k++) { a->check[2][2 * k] = pr_all.pairs[k] + pr_now.pairs[k]; a->check[2][2 * k + 1] = pr_all.differ[k] + pr_now.differ[k]; }
        }
    });
    return 0;
}

// What the converter's emulated stages read at buffer 5 (object and mesh).
struct __attribute__((packed)) draw_info {
    uint16_t index_type;
    uint8_t topology, threads_per_patch;
    uint16_t primitives_per_mesh_group, object_group_vertices, mesh_group_primitives;
    uint16_t geometry_instances, patches_per_object_group, control_points;
    uint64_t index_buffer;
};
_Static_assert(sizeof(struct draw_info) == 24, "the converter's draw info is 24 bytes");

static float as_float(u64 bits)
{
    uint32_t b = (uint32_t)bits;
    float f;
    memcpy(&f, &b, 4);
    return f;
}

// VICTORY_METAL_PULL_CULL: how a pulled draw culls, from the operands of the K_RASTER and the K_VIEWPORTS before it in
// its pass (NULL: none yet), for dword 3 of its record, which the compute form reads (victory-shader
// `Lower::pull_cull_end`; 23 bits, they ride above the job's threads). Bit 0: triangles wholly outside one of the
// clip volume's four sides are left out (whatever the state: they reach no pixel of the viewport). Bits 1 and 2:
// so are those whose determinant of (x, y, w) is above 0, or below it: only for filled triangles with a face
// culled and one viewport of a size known here, whose half width and height in 8 pixels are bits 3-12 and 13-22
// (rounded down, which only widens the form's margin for what the rasteriser's snapping may turn). The form works
// the determinant out with y up, as clip space has it, and the screen shows that plane unturned: one above 0 is a
// triangle counter-clockwise on the screen, the front where the winding is counter-clockwise
// (MTLWindingCounterClockwise 1; the GPU test's picture says so: with the other sign the faces drawn were left out).
// MTLCullModeFront 1, MTLCullModeBack 2.
static uint32_t pull_cull_mode(const u64 *raster, const u64 *viewports)
{
    uint32_t m = 1;
    if (!raster || !viewports || viewports[0] != 1 || raster[2] != MTLTriangleFillModeFill) return m;
    if (raster[0] != MTLCullModeFront && raster[0] != MTLCullModeBack) return m;
    const float w = as_float(viewports[2]), h = as_float(viewports[2] >> 32);
    if (!(w >= 16.0f && h >= 16.0f && w < 16384.0f && h < 16384.0f)) return m;
    const int front_above = raster[1] == MTLWindingCounterClockwise, cull_front = raster[0] == MTLCullModeFront;
    m |= front_above == cull_front ? 2u : 4u;
    m |= ((uint32_t)w / 16u) << 3 | ((uint32_t)h / 16u) << 13;
    return m;
}

// The stages a fence or barrier waits for or covers in a render pass.
static const MTLRenderStages ALL_RENDER = MTLRenderStageVertex | MTLRenderStageFragment | MTLRenderStageObject | MTLRenderStageMesh;

// Report the first few command buffers that caused GPU errors (not the victims
// of an earlier fault, code 1).
// With the submit lock held, before a command buffer is made (every place that makes one): a queue noted as taking
// no more submissions is replaced. `queue`, `fence` and `gfence` are read and written under the submit lock alone
// (each command buffer is made, encoded and committed under it), so they change here with no reader beside; the
// old ones are kept (`dead_queues`): their buffers still in flight come back through them. The fences are new too:
// one updated by an encoder of an ignored buffer is never updated for a waiter on the new queue. The new queue's
// first buffer is ours and only updates both new fences, so no encoder after it waits for a fence nothing has
// updated; its completed handler says whether the new queue runs. At most three times a run, two seconds apart
// (a queue that dies at once again is a fault that repeats, not one to hide).
static NSMutableArray *dead_queues;
static void recover_queue_locked(void)
{
    if (!atomic_load(&queue_dead)) return;
    static int made, gave_up;
    static u64 last_ns;
    if (gave_up) return;
    u64 now = now_ns();
    if (last_ns && now - last_ns < 2000000000ull) return;
    if (made >= 3) {
        gave_up = 1;
        fprintf(stderr, "victory_metal: the command queue takes no submissions again after 3 new queues; left as it is\n");
        return;
    }
    last_ns = now;
    made++;
    @autoreleasepool {
        id<MTLCommandQueue> nq = [device newCommandQueueWithMaxCommandBufferCount:256];
        id<MTLFence> nf = [device newFence], ng = [device newFence];
        if (!nq || !nf || !ng) {
            fprintf(stderr, "victory_metal: the command queue takes no submissions, and no new queue or fence could be made (try %d of 3)\n", made);
            return;
        }
        os_unfair_lock_lock(&residency_lock);
        if (!detach_on()) [nq addResidencySet:residency];
        os_unfair_lock_unlock(&residency_lock);
        if (!dead_queues) dead_queues = [NSMutableArray new];
        [dead_queues addObject:queue];
        [dead_queues addObject:fence];
        if (gfence) [dead_queues addObject:gfence];
        queue = nq;
        fence = nf;
        gfence = ng;
        // (The dead queue runs nothing more: no vertex stage of its passes is left to wait for.)
        for (int s = 0; s < 2; s++) {
            if (pfence[s]) { [dead_queues addObject:pfence[s]]; pfence[s] = [device newFence]; }
            pfence_armed[s] = 0;
        }
        atomic_store(&queue_raw, (__bridge void *)nq);
        atomic_store(&queue_dead, 0);
        const int n = made;
        id<MTLCommandBuffer> first = [nq commandBuffer];
        id<MTLBlitCommandEncoder> b = [first blitCommandEncoder];
        [b updateFence:nf];
        [b updateFence:ng];
        [b endEncoding];
        [first addCompletedHandler:^(id<MTLCommandBuffer> done) {
            if (done.status == MTLCommandBufferStatusError) {
                note_revoked(done);
                fprintf(stderr, "victory_metal: new command queue %d of 3: its first command buffer failed: code %ld, %s\n", n,
                        (long)done.error.code, done.error.localizedDescription.UTF8String ?: "?");
            } else {
                fprintf(stderr, "victory_metal: new command queue %d of 3 runs command buffers\n", n);
            }
        }];
        [first commit];
        fprintf(stderr, "victory_metal: the command queue took no more submissions (code 4): a new queue and new fences made (%d of 3)\n", n);
    }
}

static const char *encoder_state(MTLCommandEncoderErrorState s)
{
    switch (s) {
    case MTLCommandEncoderErrorStateCompleted: return "completed";
    case MTLCommandEncoderErrorStateAffected: return "affected";
    case MTLCommandEncoderErrorStatePending: return "pending";
    case MTLCommandEncoderErrorStateFaulted: return "FAULTED";
    default: return "unknown";
    }
}

static void report_error(id<MTLCommandBuffer> done, u64 serial)
{
    static _Atomic u64 said, said_code1;
    NSError *e = done.error;
    // Before the limits below: a queue that died is noted however many errors were said.
    note_revoked(done);
    if (e.code == 1) {
        if (atomic_fetch_add(&said_code1, 1) >= 4) return;
    } else if (atomic_fetch_add(&said, 1) >= 10) {
        return;
    }
    say_memory("a GPU error");
    fprintf(stderr, "victory_metal: command buffer %llu failed: code %ld, %s\n", serial, (long)e.code,
            e.localizedDescription.UTF8String ?: "?");
    // VICTORY_METAL_ERROR_DETAIL=1: the buffer's encoders by state, and each faulted or affected one (at most 12)
    // with its label and the last pipelines it set (its signposts, the last 6).
    if (!error_detail()) return;
    NSArray<id<MTLCommandBufferEncoderInfo>> *infos = e.userInfo[MTLCommandBufferEncoderInfoErrorKey];
    if (!infos.count) {
        fprintf(stderr, "victory_metal:   no encoder status came with the error\n");
        return;
    }
    unsigned long by[5] = {0, 0, 0, 0, 0};
    for (id<MTLCommandBufferEncoderInfo> info in infos) {
        NSInteger s = info.errorState;
        by[s >= 0 && s < 5 ? s : 0]++;
    }
    fprintf(stderr, "victory_metal:   %lu encoders: %lu completed, %lu faulted, %lu affected, %lu pending, %lu unknown\n",
            (unsigned long)infos.count, by[MTLCommandEncoderErrorStateCompleted], by[MTLCommandEncoderErrorStateFaulted],
            by[MTLCommandEncoderErrorStateAffected], by[MTLCommandEncoderErrorStatePending], by[MTLCommandEncoderErrorStateUnknown]);
    int shown = 0;
    unsigned long at = 0;
    for (id<MTLCommandBufferEncoderInfo> info in infos) {
        MTLCommandEncoderErrorState s = info.errorState;
        if ((s == MTLCommandEncoderErrorStateFaulted || s == MTLCommandEncoderErrorStateAffected) && shown < 12) {
            NSArray<NSString *> *posts = info.debugSignposts;
            NSUInteger from = posts.count > 6 ? posts.count - 6 : 0;
            NSString *last = [[posts subarrayWithRange:NSMakeRange(from, posts.count - from)] componentsJoinedByString:@"; "];
            fprintf(stderr, "victory_metal:   encoder %lu %s: %s; %lu pipelines set%s%s\n", at, encoder_state(s),
                    info.label.UTF8String ?: "(no label)", (unsigned long)posts.count, posts.count ? ", the last: " : "",
                    last.UTF8String ?: "");
            shown++;
        }
        at++;
    }
}

// 7: encodes one stream into one command buffer and commits it. `serial`
// gets the number the completion word reaches when the GPU has finished it.
// `bad` names the word where decoding stopped, when it did.
// `prepared_ago`, `queued_ago`: how many ns before this call the title's submission it is of began (its call to us), and
// was handed to the thread that calls this; 0: not known (`gap_note`). `hole`: VICTORY_HOLE_LISTS (`hl_of`).
struct submit_args { u64 stream, words, ok, serial, bad, prepared_ago, queued_ago, hole[16]; };
static id<MTLCounterSet> gt_set;
// VICTORY_METAL_GPU_TIMES=1: GPU timestamps at the start and end of every
// compute, render and blit encoder, summed per kind and printed every 5 s with the
// five longest encoders (their dispatch or draw count, the first dispatch's
// groups and threads, a pass's size). For finding what the GPU time is spent
// on; off by default (a counter sample buffer is made for every submission).
#define GT_MAX 1024
// `cause`: a compute encoder's ENC_* (why it was opened); render and blit go by `kind`. `loads`, `stores`:
// a render pass's attachments (colour, depth, stencil) with load action Load and store action Store.
// `chain`, `how`, `ind`, `ipipe`: a compute encoder's place in a VICTORY_METAL_SPLIT_FNV chain (1 on, 0 none),
// what it runs there (0 a dispatch, 1 an indirect dispatch, 2 only the clamp of one, 3 the work its encoder held
// before the chain's first dispatch), its indirect dispatch records and their first pipeline.
// `prep`: a render pass's jobs in the compute encoder just before it (indirect clamps, merged runs, rectangle
// expansions); `first`: its first draw command (DK_*); `mesh_first`: its mesh draw commands before its first
// vertex one; `vtx`: whether it has a vertex one.
struct gt_rec { uint32_t kind, calls, w, h, gx, gy, gz, tx, ty, tz, cause, loads, stores, chain, how, ind, prep, first, mesh_first, vtx, cont, dcmds, pull, kern, kern_next, pchg, told, steps, start, rules; u64 pipe, ipipe, groups, root, lastp; double took; };
// `took`: its GPU time in ms, which `gt_account` writes (0: not known).
// `kern`: the mesh pull kernels in an encoder of the title's (VICTORY_METAL_PULL_IN_TITLE); `kern_next`: they could have
// gone into it and are in the next encoder (the half without, VICTORY_METAL_AB2).
// `told`, `steps`, `start` (VICTORY_METAL_FENCE_DEPS=causes, `fd_told`): a compute encoder's title dispatches: 1 all of
// them say in their word what stands before them, 2 one does not (4: besides, one came right after a pass of clears put
// off alone); the steps at which every one of them is let go; those at which one's series reaches its list's start.
// `rules`: the rules of the "barrier journal" by which every one of them is let go (FD_RULE).
// `pchg`, `lastp`: the pipelines an encoder sets one after another (a change counts, the first too) and the last one:
// how many pipelines share the time given to its first (`gpu by pipeline` lines), and so how sure that is.
// The timestamps' own cost, every 5 s in the "gpu by pass" line (VICTORY_METAL_GPU_BY_PASS): CPU time making counter sample buffers and copying
// the records on the submitting thread [0], and reading and summing them on the completion thread [1].
static _Atomic u64 gt_own_ns[2], gt_own_buffers;
// `dcmds`: a render pass's draw commands of every kind (`calls` leaves the indirect ones out; a merged run is one).
// `root`: the listed pipeline that began the VICTORY_METAL_SPLIT_FNV chain a compute encoder is a place of (several
// may be listed: each one's chain is summed and printed apart).
// `cont`: a render pass that continues the one before (`bpx_one`): 1 with no pass prep jobs, 2 with.
// `groups`: a compute encoder's thread groups, its dispatches' by their sizes and, with VICTORY_METAL_SPLIT_FNV,
// its indirect dispatches' by their clamped arguments, read back after the command buffer: a `gq_job` each,
// its records copied from the scratch at the command buffer's end (the scratch is not reused before then).
struct gq_job { int rec; uint32_t records; u64 off; };
// Draw commands as the GPU timestamps see them: a render pass's vertex stage start is sampled at the boundary of
// its vertex stage, and draws through the converter's mesh path (mesh pipelines, the geometry emulation,
// merged runs) run object and mesh stages instead.
enum { DK_NONE, DK_VERTEX, DK_VERTEX_INDIRECT, DK_MESH, DK_MESH_INDIRECT, DK_PULL, DK_KINDS };
static const char *const dk_name[DK_KINDS] = {"no draw", "vertex", "vertex indirect", "mesh", "mesh indirect", "mesh pull"};
// Mesh draw commands before the first vertex one: none (a vertex draw first), 1-3, 4-15, 16 or more, all of the
// pass's (no vertex draw); passes with no draw go by DK_NONE.
#define MF_CLASSES 5
static int mf_class(const struct gt_rec *r)
{
    return !r->vtx ? 4 : r->mesh_first == 0 ? 0 : r->mesh_first < 4 ? 1 : r->mesh_first < 16 ? 2 : 3;
}
static const char *const mf_name[MF_CLASSES] = {"vertex first", "1-3", "4-15", "16+", "no vertex draw"};
// Render pass gaps by attachments x pass area (pixels): none, under 0.5 M, 0.5-2 M, 2-8 M, 8 M or more.
#define RG_CLASSES 5
static int rg_class(u64 px) { return px == 0 ? 0 : px < 500000 ? 1 : px < 2000000 ? 2 : px < 8000000 ? 3 : 4; }
static const char *const rg_class_name[RG_CLASSES] = {"0", "<0.5M", "0.5-2M", "2-8M", ">=8M"};
// Render pass times by draw commands: none, 1, 2-7, 8-31, 32 or more.
#define DC_CLASSES 5
static int dc_class(uint32_t n) { return n == 0 ? 0 : n == 1 ? 1 : n < 8 ? 2 : n < 32 ? 3 : 4; }
static const char *const dc_class_name[DC_CLASSES] = {"no draw", "1", "2-7", "8-31", "32+"};
// VICTORY_METAL_GPU_BY_PASS=1 (it turns the GPU timestamps above on by itself; off by default): every 5 s, every
// timed encoder's GPU time summed by what it is: its kind (compute, render, blit), why it was opened (compute: ENC_*),
// its first pipeline (a handle: `victory-gpu` logs each handle's shader hashes, "metal render pipeline" and "metal
// compute pipeline"), and a render pass's size. One line a row, the costliest BP_TOP and the rest in one line, after a
// head line with the window's presents and wall time (for ms a frame), the command buffers' GPU time (their union, and
// the idle time between one's end and the next one's start), what the fully timed command buffers spent outside their
// encoders (gaps between encoders, before the first and after the last), and the instrument's own CPU time.
// Log only: a reader sums the rows over windows and divides by the presents for ms a frame.
static int bp_on(void)
{
    static int on = -1;
    if (on < 0) { const char *v = getenv("VICTORY_METAL_GPU_BY_PASS"); on = v && v[0] && strcmp(v, "0") != 0; }
    return on;
}
static os_unfair_lock gt_lock = OS_UNFAIR_LOCK_INIT;
#define BP_MAX 2048
#define BP_TOP 100
// Under gt_lock. `split`: render passes with their vertex and fragment stages apart (four samples).
static struct bp_row { uint32_t kind, cause, w, h; u64 pipe, n, calls, pchg, split; double ms, vms, fms; } bp[BP_MAX];
static int bp_n;
static u64 bp_lost, bp_cbs, bp_full_cbs, bp_untimed;
static double bp_last_end, bp_busy_ms, bp_idle_ms, bp_full_ms, bp_union_ms, bp_gaps_ms, bp_edges_ms;
// A command buffer's GPU span (a title's or a present's) in the busy and idle sums: they complete in about the
// order they ran on the one queue, so the idle time is what lies between one's end and the next one's start.
static void bp_cb_note(id<MTLCommandBuffer> done)
{
    if (!bp_on() || done.status != MTLCommandBufferStatusCompleted || done.GPUEndTime <= done.GPUStartTime) return;
    const double s = done.GPUStartTime, e = done.GPUEndTime;
    os_unfair_lock_lock(&gt_lock);
    bp_cbs++;
    if (bp_last_end > 0 && s > bp_last_end && s - bp_last_end < 1.0) bp_idle_ms += (s - bp_last_end) * 1e3;
    if (e > bp_last_end) { bp_busy_ms += (e - (s > bp_last_end ? s : bp_last_end)) * 1e3; bp_last_end = e; }
    os_unfair_lock_unlock(&gt_lock);
}
static void bp_add(const struct gt_rec *r, double ms, double vms, double fms)
{
    const uint32_t cause = r->kind == 0 ? r->cause : 0, w = r->kind == 1 ? r->w : 0, h = r->kind == 1 ? r->h : 0;
    int g = -1;
    for (int j = 0; j < bp_n; j++)
        if (bp[j].pipe == r->pipe && bp[j].kind == r->kind && bp[j].cause == cause && bp[j].w == w && bp[j].h == h) { g = j; break; }
    if (g < 0) {
        if (bp_n == BP_MAX) { bp_lost++; return; }
        g = bp_n++;
        memset(&bp[g], 0, sizeof bp[g]);
        bp[g].kind = r->kind; bp[g].cause = cause; bp[g].w = w; bp[g].h = h; bp[g].pipe = r->pipe;
    }
    bp[g].ms += ms; bp[g].n++; bp[g].calls += r->kind == 1 ? r->dcmds : r->calls; bp[g].pchg += r->pchg;
    if (vms >= 0) { bp[g].vms += vms; bp[g].fms += fms; bp[g].split++; }
}
// Under gt_lock, once a window (`wall_ns`, 0 for the first): the lines, then a new window.
static void bp_say(u64 wall_ns)
{
    if (wall_ns) {
        const u64 own0 = atomic_exchange(&gt_own_ns[0], 0), own1 = atomic_exchange(&gt_own_ns[1], 0), bufs = atomic_exchange(&gt_own_buffers, 0);
        fprintf(stderr, "victory_metal: gpu by pass (5 s, %llu presents, wall %.1f ms): command buffers %llu, busy %.1f ms, idle between "
                "command buffers %.1f ms; fully timed command buffers %llu (%.1f ms): encoders %.1f ms (their union), gaps between "
                "encoders %.1f ms, before the first and after the last %.1f ms; encoders untimed %llu, rows lost %llu; own cost: "
                "submit thread %.2f ms, completion thread %.2f ms, sample buffers %llu (%.1f MiB)\n",
                atomic_exchange(&bp_presents, 0), (double)wall_ns / 1e6, bp_cbs, bp_busy_ms, bp_idle_ms, bp_full_cbs, bp_full_ms,
                bp_union_ms, bp_gaps_ms, bp_edges_ms, bp_untimed, bp_lost, (double)own0 / 1e6, (double)own1 / 1e6, bufs,
                (double)bufs * 8.0 * 4 * GT_MAX / 1048576.0);
        static const char kc[3] = {'c', 'r', 'b'};
        for (int t = 0; t < BP_TOP; t++) {
            int best = -1;
            for (int j = 0; j < bp_n; j++) if (bp[j].ms > 0 && (best < 0 || bp[j].ms > bp[best].ms)) best = j;
            if (best < 0) break;
            const struct bp_row *b = &bp[best];
            fprintf(stderr, "victory_metal: gpu pass %c %#llx fnv %016llx cause %u size %ux%u: %.3f ms, %llu encoders, %llu calls, "
                    "%.2f pipelines an encoder; vertex %.3f ms, fragment %.3f ms in %llu split\n",
                    kc[b->kind < 3 ? b->kind : 2], b->pipe, b->kind == 0 ? pf_find(b->pipe) : 0ull, b->cause, b->w, b->h, b->ms, b->n,
                    b->calls, b->n ? (double)b->pchg / (double)b->n : 0.0, b->vms, b->fms, b->split);
            bp[best].ms = -bp[best].ms - 1.0;
        }
        double rest[3] = {0, 0, 0}; u64 rest_n[3] = {0, 0, 0}, rows = 0;
        for (int j = 0; j < bp_n; j++)
            if (bp[j].ms > 0) { const int k = bp[j].kind < 3 ? (int)bp[j].kind : 2; rest[k] += bp[j].ms; rest_n[k] += bp[j].n; rows++; }
        fprintf(stderr, "victory_metal: gpu pass rest: %llu rows; compute %.3f ms in %llu, render %.3f ms in %llu, blit %.3f ms in %llu\n",
                rows, rest[0], rest_n[0], rest[1], rest_n[1], rest[2], rest_n[2]);
    }
    bp_n = 0; bp_lost = 0; bp_cbs = 0; bp_full_cbs = 0; bp_untimed = 0;
    bp_busy_ms = 0; bp_idle_ms = 0; bp_full_ms = 0; bp_union_ms = 0; bp_gaps_ms = 0; bp_edges_ms = 0;
}
static int gt_enabled(void)
{
    static int on = -1;
    if (on < 0) {
        on = 0;
        if ((getenv("VICTORY_METAL_GPU_TIMES") || bp_on()) && [device supportsCounterSampling:MTLCounterSamplingPointAtStageBoundary]) {
            for (id<MTLCounterSet> cs in device.counterSets)
                if ([cs.name isEqualToString:MTLCommonCounterSetTimestamp]) { gt_set = cs; on = 1; }
        }
        fprintf(stderr, "victory_metal: GPU timestamps per encoder %s\n", on ? "on" : "off (VICTORY_METAL_GPU_TIMES and VICTORY_METAL_GPU_BY_PASS unset, or not supported)");
        // (VICTORY_METAL_FENCE_DEPS=count takes none itself: without them it has nothing to count from.)
        const char *fd_v = getenv("VICTORY_METAL_FENCE_DEPS");
        if (!on && fd_v && (strcmp(fd_v, "count") == 0 || strcmp(fd_v, "check") == 0 || strcmp(fd_v, "causes") == 0))
            fprintf(stderr, "victory_metal: VICTORY_METAL_FENCE_DEPS=count: no GPU timestamps per encoder (VICTORY_METAL_GPU_TIMES=1 or VICTORY_METAL_GPU_BY_PASS=1 takes them): nothing is counted\n");
    }
    return on;
}
static struct {
    int clock_set; u64 cpu0, gpu0; double ns_per_tick;
    // By encoder kind: 0 compute, 1 render, 2 blit.
    double ms[3]; u64 enc[3], calls[3], submits, last_ns;
    double top_ms[5]; struct gt_rec top[5];
    // Render passes summed per size (the top five hide how many small ones add up).
    struct { uint32_t w, h; u64 passes, draws; double ms; } sz[32];
    // GPU time between one encoder's end and the next one's start in the same command buffer, by the
    // next encoder: compute by cause (ENC_*), then render, then blit, then (ENC_CAUSES + 2) any encoder
    // after one or more without timestamps, from the last that had them. `gap_none`: the next started
    // at or before the last one ended; `gap_unsampled`: encoders without timestamps; `gap_wild`: gaps
    // over a second, left out. Command buffers' fill of GT_MAX: the most encoders timed in one, those
    // that reached GT_MAX, encoders left untimed.
    double gap_ms[ENC_CAUSES + 3];
    u64 gap_n[ENC_CAUSES + 3], gap_none, gap_unsampled, gap_wild, max_n, full_cbs, untimed;
    // Compute encoders' time by what opened them (ENC_*), and how much of an encoder's time ran beside another
    // encoder's of the same command buffer, from the same timestamps: a compute encoder beside a render pass's
    // vertex stage [0] and beside its fragment stage [1], a compute encoder beside another compute encoder [2],
    // a pass's vertex stage beside another pass's fragment stage [3]. One fence orders every encoder, so
    // anything here is what VICTORY_METAL_RR_FRAG_WAIT lets through.
    double cause_ms[ENC_CAUSES], beside_ms[4];
    u64 cause_n[ENC_CAUSES];
    // The gaps before render passes again: by the encoder before (compute by cause, ENC_CAUSES render,
    // + 1 blit, + 2 after encoders without timestamps); by the pass's loaded attachments x area; and,
    // after a render pass, by that pass's stored and this pass's loaded attachments x area.
    double rg_prev_ms[ENC_CAUSES + 3], rg_load_ms[RG_CLASSES], rg_rr_ms[RG_CLASSES][RG_CLASSES];
    u64 rg_prev_n[ENC_CAUSES + 3], rg_load_n[RG_CLASSES], rg_rr_n[RG_CLASSES][RG_CLASSES];
    // And by the encoder before as render (0), compute (1), blit or without timestamps (2): crossed with whether
    // the pass had jobs in the compute encoder before it; with its first draw command; with its mesh draw
    // commands before its first vertex one (passes with draws).
    double rg_prep_ms[2][3], rg_first_ms[DK_KINDS][3], rg_mf_ms[MF_CLASSES][3];
    u64 rg_prep_n[2][3], rg_first_n[DK_KINDS][3], rg_mf_n[MF_CLASSES][3];
    // Render passes that continue the one before (`gt_rec.cont`; [1] with no pass prep jobs, [2] with), and all
    // the others ([0]): their time, their draws, and the gaps before them.
    double cont_ms[3], cont_gap_ms[3];
    u64 cont_n[3], cont_draws[3], cont_gap_n[3];
    // Render pass times (vertex stage start to fragment stage end, so with what the pass waited between its
    // stages) by loaded attachments x area crossed with draw commands, and by stored attachments x area: what a
    // pass costs with few draws at each class is its loads and stores, what grows with the draws is their work.
    double pl_ms[RG_CLASSES][DC_CLASSES], ps_ms[RG_CLASSES];
    u64 pl_n[RG_CLASSES][DC_CLASSES], ps_n[RG_CLASSES];
    // Render passes' stages (four samples an encoder), by the pass's first draw command (DK_*) and by its draw commands
    // (DC_CLASSES): [0] the vertex stage (start to end), [1] between the vertex stage's end and the fragment
    // stage's start, [2] the fragment stage; passes with all four timestamps, and those without (a stage that
    // did not run leaves no timestamp).
    double st_first_ms[DK_KINDS][3], st_dc_ms[DC_CLASSES][3];
    u64 st_first_n[DK_KINDS], st_dc_n[DC_CLASSES], st_none, two_only;
} gt;
// VICTORY_METAL_GPU_TIMES=1 also sums compute encoders by their first pipeline (under gt_lock): the 10
// costliest every 5 s, to find the shaders worth a concurrent encoder (VICTORY_METAL_CONCURRENT_PIPES).
#define GP_MAX 512
static u64 gp_h[GP_MAX], gp_enc[GP_MAX], gp_calls[GP_MAX], gp_pchg[GP_MAX];
static double gp_ms[GP_MAX];
static int gp_n;
// And render passes by the first render pipeline they set (a pass has many: its time goes to the first, as a
// compute encoder's does), with the passes' vertex stage and fragment stage times apart (four samples an encoder): the GR_TOP
// costliest every 5 s. `victory-gpu` logs each handle's shaders ("metal render pipeline").
#define GR_MAX 1024
static u64 gr_h[GR_MAX], gr_enc[GR_MAX], gr_calls[GR_MAX], gr_pchg[GR_MAX];
static uint32_t gr_w[GR_MAX], gr_h_px[GR_MAX]; // the size of the first pass counted
static double gr_ms[GR_MAX], gr_vms[GR_MAX], gr_fms[GR_MAX];
static int gr_n;
// How many of each the 5 s lines name (the rest are summed in a line of their own): of the compute and of the render pipelines
// all their tables hold, as in the runs of 23 December 5 ms a frame of compute lay in those past the 30 costliest.
#define GP_TOP GP_MAX
#define GR_TOP GR_MAX
// Four samples an encoder (`GT_AT`): its start and end, and for a render pass (start of its vertex stage, end of its
// fragment stage) also the end of its vertex stage and the start of its fragment stage, so a pass's time splits
// into its geometry (vertex, or object and mesh stages as far as the GPU counts them there), the wait between the
// stages and its fragments. 4 x GT_MAX timestamps are the 32768 bytes a counter sample buffer may hold; where the
// device gives no buffer of that many (seen right after a command queue was replaced, with the old queue's
// buffers still holding theirs), that command buffer takes two an encoder as before and its passes' stages are
// not split: `gt_q` is the samples an encoder of the command buffer at hand (4 or 2), kept with it, so buffers
// of both kinds in flight are each read as they were written.
#define GT_AT(i) (gt_q * (i))
// VICTORY_METAL_GPU_TIMES, for merging direct mesh draws (log only; written under the submit lock): the direct
// mesh draws (K_DRAW_MESH), the runs they form (draws one after another in a pass with one render pipeline and
// only arguments between: what one merged draw could take), the runs of one draw, the draws that follow another
// direct mesh draw but start a new run, by the first command other than arguments between the two, and of those
// the ones whose pipeline is the same (another depth-stencil state, or other state between).
static _Atomic u64 dm_draws, dm_runs, dm_single, dm_same_pipe, dm_break[32];
// And render pipelines by pass: passes that set one, the pipelines set (changes of pipeline), the different ones,
// the sets of a pipeline the pass had set before (A, B, A: what sorting a pass's draws by pipeline would join),
// and passes by their different pipelines (1, 2-3, 4-7, 8-15, 16 or more).
static _Atomic u64 pp_passes, pp_sets, pp_distinct, pp_returns, pp_hist[5];
// The same by pass size, for the sizes seen first in a window (under the submit lock; read with `gt_lock` held
// too, so a line may miss a pass): where the sets of a pipeline set before are (shadow maps, the G-buffer).
#define PPZ 16
static struct { uint32_t w, h; u64 passes, sets, distinct, returns; } pp_sz[PPZ];
// VICTORY_METAL_SPLIT_FNV's chains (under gt_lock): encoders by place, pipeline and what they run, and the
// chains begun (their first encoders timed).
#define SWT_MAX 2048
static struct { uint32_t place, how, gx, gy, gz, tx, ty, tz; u64 pipe, ipipe, enc, calls, ind, groups, root; double ms; } swt[SWT_MAX];
static int swt_n;
static u64 swt_chains;
// VICTORY_METAL_AB=bounds: the GPU time of the two chains' compute encoders (by their first pipeline, as the "gpu by
// compute pipeline" lines) by the half their command buffer ran in, and the command buffers; under gt_lock.
// And of all compute encoders ([2]).
static double nb_ab_ms[2][3];
static u64 nb_ab_n[2][3], nb_ab_cbs[2], nb_said_ns;
static void nb_say(int half)
{
    char line[768];
    os_unfair_lock_lock(&gt_lock);
    if (half) nb_ab_cbs[half - 1]++;
    const u64 now = now_ns();
    if (!nb_said_ns) nb_said_ns = now;
    const int due = now - nb_said_ns >= 5000000000ull;
    if (due) {
        // The listed programs (by the title's hash) a dispatch has run without bounds checks so far.
        int used = 0;
        os_unfair_lock_lock(&nb_lock);
        for (int i = 0, n = atomic_load(&nb_n); i < n; i++) {
            int seen = !nb[i].used;
            for (int j = 0; n <= 256 && j < i; j++) if (nb[j].used && nb[j].title == nb[i].title) seen = 1;
            used += !seen;
        }
        const int built = atomic_load(&nb_n);
        os_unfair_lock_unlock(&nb_lock);
        // (Without VICTORY_METAL_AB=bounds no halves: that the programs run so, alone.)
        if (!half)
            snprintf(line, sizeof line, "victory_metal: nobounds (5 s): programs %d of %d; pipelines without checks %d, their dispatches %llu; first pipelines without them %llu\n",
                     used, nb_listed, built, atomic_exchange(&nb_runs, 0), atomic_load(&nb_first));
        else if (strcmp(ab_name(), "bounds") != 0)
            snprintf(line, sizeof line, "victory_metal: ab %s (5 s): programs %d; A 2815 %.3f/%llu, 4e65 %.3f/%llu, all compute %.3f/%llu; B 2815 %.3f/%llu, "
                 "4e65 %.3f/%llu, all compute %.3f/%llu; command buffers A %llu, B %llu; second pipelines %d, their dispatches %llu; programs with none: alike %llu, NOT MADE %llu, "
                 "without bounds checks %llu, not asked %llu; first pipelines without them %llu\n", ab_name(), used,
                 nb_ab_ms[0][0], nb_ab_n[0][0], nb_ab_ms[0][1], nb_ab_n[0][1], nb_ab_ms[0][2], nb_ab_n[0][2], nb_ab_ms[1][0], nb_ab_n[1][0],
                 nb_ab_ms[1][1], nb_ab_n[1][1], nb_ab_ms[1][2], nb_ab_n[1][2], nb_ab_cbs[0], nb_ab_cbs[1], built, atomic_exchange(&nb_runs, 0),
                 atomic_load(&nb_none[0]), atomic_load(&nb_none[1]), atomic_load(&nb_none[2]), atomic_load(&nb_none[3]), atomic_load(&nb_first));
        else snprintf(line, sizeof line, "victory_metal: ab bounds (5 s): programs %d of %d; A 2815 %.3f/%llu, 4e65 %.3f/%llu; B 2815 %.3f/%llu, "
                 "4e65 %.3f/%llu; command buffers A %llu, B %llu; pipelines without checks %d, their dispatches %llu\n", used, nb_listed,
                 nb_ab_ms[0][0], nb_ab_n[0][0], nb_ab_ms[0][1], nb_ab_n[0][1], nb_ab_ms[1][0], nb_ab_n[1][0], nb_ab_ms[1][1],
                 nb_ab_n[1][1], nb_ab_cbs[0], nb_ab_cbs[1], built, atomic_exchange(&nb_runs, 0));
        memset(nb_ab_ms, 0, sizeof nb_ab_ms); memset(nb_ab_n, 0, sizeof nb_ab_n); memset(nb_ab_cbs, 0, sizeof nb_ab_cbs);
        nb_said_ns = now;
    }
    os_unfair_lock_unlock(&gt_lock);
    if (due) fputs(line, stderr);
}
// The frames' times by half, from one present to the next (the "ab frames" and "ab clearpass" lines), and since
// the mesh pull line before (its own, for the switches whose halves are its windows): their sum, the frames of
// over 100 ms and the longest. A frame is of the half its present ends (`half`: 0 A, 1 B, -1 none); under the
// submit lock.
enum { CPF_NS, CPF_SLOW, CPF_WORST, CPF_N };
static _Atomic u64 cp_frames[3][CPF_N]; // A, B, the mesh pull window
static void cp_frame(int half)
{
    static u64 last;
    const u64 now = now_ns(), took = last ? now - last : 0;
    last = now;
    sp_present(took);
    if (!took) return;
    for (int k = 0; k < 2; k++) {
        const int h = k ? 2 : half;
        if (h < 0) continue;
        atomic_fetch_add(&cp_frames[h][CPF_NS], took);
        if (took > 100000000ull) atomic_fetch_add(&cp_frames[h][CPF_SLOW], 1);
        if (took > atomic_load(&cp_frames[h][CPF_WORST])) atomic_store(&cp_frames[h][CPF_WORST], took);
    }
}
// VICTORY_FRAME_SEAM=<n> (log only, off by default): at each present, how much time the GPU would have to begin the
// next frame in before it ended this one. `slack`: from the commit of the next frame's first command buffer to the
// GPU's end of the present's (over 0: the next frame's work was there while this one's ran); `title`: the same to the
// end of the frame's last command buffer of the title's before the present; `gap`: from the present's end to the GPU's
// start of the next frame's first. The command buffers are the submissions' (`execute`) and the present's; frames
// shown by the frame generation's own presents are not told. Every 5 s one line with every present of it in order.
enum { SM_RING = 1024 };
struct sm_frame { u64 no, frame; double committed, started, title_end, end; int open, done, bare; }; // `open`: command buffers not completed; `bare`: a test's present, with none of its own
static struct sm_frame sm_ring[SM_RING];
static u64 sm_no, sm_said; // the frame under way; the first not said yet
static os_unfair_lock sm_lock = OS_UNFAIR_LOCK_INIT;
static int sm_on(void)
{
    static int on = -1;
    if (on < 0) { const char *v = getenv("VICTORY_FRAME_SEAM"); on = v && atoi(v) > 0; }
    return on;
}
// Under the submit lock, at a commit: of the submission's command buffer, or (`present`) of the present's, which ends
// the frame `frame`. The frame it counts for, plus one (0: the switch is off).
static u64 sm_commit(int present, u64 frame)
{
    if (!sm_on()) return 0;
    os_unfair_lock_lock(&sm_lock);
    struct sm_frame *f = &sm_ring[sm_no % SM_RING];
    const u64 of = sm_no + 1;
    if (!present && !f->committed) f->committed = tl_now();
    f->open++;
    if (present) {
        f->frame = frame;
        f->done = 1;
        sm_no++;
        memset(&sm_ring[sm_no % SM_RING], 0, sizeof sm_ring[0]);
        sm_ring[sm_no % SM_RING].no = sm_no;
    }
    os_unfair_lock_unlock(&sm_lock);
    return of;
}
static void sm_say(void);
// A present with no command buffer (a test's, which has no window): the frame ends with its last submission.
static void sm_bare(u64 frame)
{
    const u64 of = sm_commit(1, frame);
    if (!of) return;
    os_unfair_lock_lock(&sm_lock);
    struct sm_frame *f = &sm_ring[(of - 1) % SM_RING];
    f->open--;
    f->bare = 1;
    os_unfair_lock_unlock(&sm_lock);
    sm_say();
}
// A completed command buffer of the frame `of` (from `sm_commit`).
static void sm_done(u64 of, int present, id<MTLCommandBuffer> done)
{
    if (!of) return;
    os_unfair_lock_lock(&sm_lock);
    struct sm_frame *f = &sm_ring[(of - 1) % SM_RING];
    if (f->no == of - 1) {
        f->open--;
        if (done.status == MTLCommandBufferStatusCompleted && done.GPUEndTime > done.GPUStartTime) {
            if (present) f->end = done.GPUEndTime;
            else {
                if (!f->started || done.GPUStartTime < f->started) f->started = done.GPUStartTime;
                if (done.GPUEndTime > f->title_end) f->title_end = done.GPUEndTime;
            }
        }
    }
    os_unfair_lock_unlock(&sm_lock);
    if (present) sm_say();
}
// The line, once 5 s have gone: the presents whose next frame has its first command buffer done with.
static void sm_say(void)
{
    static double last;
    const double now = tl_now();
    os_unfair_lock_lock(&sm_lock);
    if (!last) last = now;
    if (now - last < 5.0) { os_unfair_lock_unlock(&sm_lock); return; }
    last = now;
    if (sm_no >= SM_RING && sm_said < sm_no - SM_RING + 1) sm_said = sm_no - SM_RING + 1;
    static char line[SM_RING * 48 + 256];
    size_t at = 0;
    unsigned told = 0, over = 0, title_over = 0;
    double sum = 0, title_sum = 0;
    line[0] = 0;
    for (; sm_said + 1 < sm_no; sm_said++) {
        const struct sm_frame *f = &sm_ring[sm_said % SM_RING], *g = &sm_ring[(sm_said + 1) % SM_RING];
        if (f->open || g->open) break;
        const double end = f->bare ? f->title_end : f->end;
        if (!f->done || !end || !f->title_end || !g->committed || !g->started) continue;
        const double slack = (end - g->committed) * 1e3, title = (f->title_end - g->committed) * 1e3;
        const int n = snprintf(line + at, sizeof line - at, "%s%llu:%.2f:%.2f:%.2f", told ? "," : "", f->frame, slack, title, (g->started - end) * 1e3);
        if (n < 0 || (size_t)n >= sizeof line - at) { line[at] = 0; break; }
        at += (size_t)n;
        told++;
        if (slack > 0) { over++; sum += slack; }
        if (title > 0) { title_over++; title_sum += title; }
    }
    if (told)
        fprintf(stderr, "victory_metal: frame seam times (5 s): presents=%u over=%u over_mean=%.2f title_over=%u title_over_mean=%.2f frame:slack:title:gap=%s\n",
                told, over, over ? sum / over : 0.0, title_over, title_over ? title_sum / title_over : 0.0, line);
    os_unfair_lock_unlock(&sm_lock);
}
// A present (under the submit lock): the frame it ends counted for its half, and the half turned where the halves
// are blocks of presents (`ab_by_frames`).
static void ap_frame(int pair);
static void ap_circle(void);
static void present_half(void)
{
    atomic_fetch_add(&br_presents, 1);
    if (ab2_on()) {
        static u64 presents;
        const int b = atomic_load(&ab2_b), in = atomic_load(&ab2_in);
        ap_frame(in < AB2_SKIP ? 4 : (b != 0) << 1 | (ab_by_frames() && atomic_load(&ab_b) != 0));
        // (The count first: a command buffer begun while the halves turn is a turn's, of no pair.)
        if (++presents % AB2_FRAMES == 0) { atomic_store(&ab2_in, 0); atomic_store(&ab2_b, !b); } else atomic_store(&ab2_in, in + 1);
        if (presents % (4 * AB2_FRAMES) == 0) ap_circle();
    }
    if (ab_by_frames()) {
        static u64 presents;
        const int b = atomic_load(&ab_b);
        atomic_fetch_add(&cp_presents[b], 1);
        cp_frame(b);
        if (++presents % (ab2_on() ? 2 * AB2_FRAMES : AB_FRAMES) == 0) atomic_store(&ab_b, !b);
    } else if (atomic_load(&cp_last)) {
        atomic_fetch_add(&cp_presents[atomic_load(&cp_last) - 1], 1);
        cp_frame(atomic_load(&cp_last) - 1);
    } else cp_frame(-1);
}
// The text of them for `h`, which starts again.
static int cp_frame_text(char *line, size_t size, int h)
{
    const u64 ns = atomic_exchange(&cp_frames[h][CPF_NS], 0), slow = atomic_exchange(&cp_frames[h][CPF_SLOW], 0);
    const u64 worst = atomic_exchange(&cp_frames[h][CPF_WORST], 0);
    return snprintf(line, size, " frame time %.1f ms, frames over 100 ms %llu, the longest %.1f ms,", (double)ns * 1e-6, slow, (double)worst * 1e-6);
}
// The scratch ring's units taken since the command buffer before finished go to this one's half (`half` as for
// `cp_note`; under gt_lock, from the completed handler). The GPU counts them as a pass's prep runs, and a buffer's
// handler may come when the next one's prep has run: a buffer at the turn of the halves may have some of its
// neighbour's.
static void cp_ring(int half)
{
    static uint32_t seen;
    if (!pull_head_buf) return;
    const uint32_t units = ((const uint32_t *)pull_head_buf.contents)[PH_UNITS];
    if (half == 1 || half == 2) cp[half - 1].ring += (uint32_t)(units - seen);
    seen = units;
}
// VICTORY_METAL_AB2: by pair of halves, the frames (under ap_lock) and the GPU's time (under gt_lock).
static os_unfair_lock ap_lock = OS_UNFAIR_LOCK_INIT;
static struct { u64 n, ns, slow, worst; } ap_took[4], ap_whole[4]; // of the circle under way, and of those that ended
static struct ap_pair { u64 cbs, untimed, kern_n, prep_n, draws, units, stretches; double stretch, busy, sum, cb_ms, compute, vertex, fragment, prep, kern, gaps, gaps_pull, gaps_pass; } ap[4];
static const char *const AP_NAME[4] = {"AA", "AB", "BA", "BB"};
static void ap_frame(int pair)
{
    static u64 last;
    const u64 now = now_ns(), took = last ? now - last : 0;
    last = now;
    if (!took || pair < 0 || pair > 3) return;
    os_unfair_lock_lock(&ap_lock);
    ap_took[pair].n++; ap_took[pair].ns += took; ap_took[pair].slow += took > 100000000ull;
    if (took > ap_took[pair].worst) ap_took[pair].worst = took;
    os_unfair_lock_unlock(&ap_lock);
}
// A circle of the four pairs ended: its frames are said with its command buffers, which finish later.
static void ap_circle(void)
{
    os_unfair_lock_lock(&ap_lock);
    for (int p = 0; p < 4; p++) {
        ap_whole[p].n += ap_took[p].n; ap_whole[p].ns += ap_took[p].ns; ap_whole[p].slow += ap_took[p].slow;
        if (ap_took[p].worst > ap_whole[p].worst) ap_whole[p].worst = ap_took[p].worst;
    }
    memset(ap_took, 0, sizeof ap_took);
    os_unfair_lock_unlock(&ap_lock);
}
static int ap_span_by(const void *a, const void *b)
{
    const uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return x < y ? -1 : x > y;
}
// A completed command buffer's `n` encoders of pair `of` (4 and 5: only what the next one's time is counted from).
// `busy` is the time in which anything ran: the union of the encoders' spans (a pass: its geometry's and its shading's,
// not the wait between), on through the command buffers (`upto`); work beside other work is in it once, where the sum
// of durations has it twice.
static void ap_note(const uint64_t *t, const struct gt_rec *rec, int n, int gt_q, int untimed, double cb_ms, double ns_per_tick, int of)
{
    static uint64_t span[2 * GT_MAX][2], upto;
    struct ap_pair none, *f = of >= 0 && of < 4 ? &ap[of] : (memset(&none, 0, sizeof none), &none);
    const double ms = ns_per_tick / 1e6;
    int m = 0;
    #define AP_SPAN(a_, b_, into_) do { const uint64_t x_ = (a_), y_ = (b_); \
        if (x_ && y_ && x_ != ~0ull && y_ != ~0ull && y_ > x_) { span[m][0] = x_; span[m++][1] = y_; f->into_ += (double)(y_ - x_) * ms; } } while (0)
    uint64_t end = 0;
    for (int i = 0; i < n && i < GT_MAX; i++) {
        const uint64_t a = t[GT_AT(i)], b = t[GT_AT(i) + 1];
        if (rec[i].kind == 1) {
            const uint64_t ve = gt_q == 4 ? t[GT_AT(i) + 2] : 0, fs = gt_q == 4 ? t[GT_AT(i) + 3] : 0;
            if (a && ve && fs && a != ~0ull && ve != ~0ull && fs != ~0ull && ve >= a && fs >= a && fs <= b) { AP_SPAN(a, ve, vertex); AP_SPAN(fs, b, fragment); }
            else AP_SPAN(a && a != ~0ull ? a : fs, b, fragment);
        } else if (rec[i].kind == 0) {
            AP_SPAN(a, b, compute);
            if (rec[i].kern) { f->kern_n++; f->kern += rec[i].took; }
            else if (rec[i].cause == ENC_PASS_PREP || rec[i].cause == ENC_MESH_PULL) { f->prep_n++; f->prep += rec[i].took; }
        } else AP_SPAN(a, b, sum);
        if (!a || !b || a == ~0ull || b == ~0ull || b < a) { end = 0; continue; }
        // The same stretch in both halves: from the start of the title's encoder to the end of the kernels, in it or in
        // the next one with the gap between (left out where either is not timed).
        if (rec[i].kind == 0 && rec[i].kern) { f->stretches++; f->stretch += (double)(b - a) * ms; }
        else if (rec[i].kind == 0 && rec[i].kern_next && i + 1 < n && rec[i + 1].kind == 0 && rec[i + 1].cause == ENC_MESH_PULL) {
            const uint64_t c = t[GT_AT(i + 1)], d = t[GT_AT(i + 1) + 1];
            if (c && d && c != ~0ull && d != ~0ull && d >= c && d > a) { f->stretches++; f->stretch += (double)(d - a) * ms; }
        }
        if (end && a > end) {
            const double gap = (double)(a - end) * ms;
            f->gaps += gap;
            if (rec[i].kind == 0 && rec[i].cause == ENC_MESH_PULL) f->gaps_pull += gap;
            if (rec[i].kind == 1) f->gaps_pass += gap;
        }
        if (b > end) end = b;
    }
    #undef AP_SPAN
    qsort(span, (size_t)m, sizeof span[0], ap_span_by);
    uint64_t ran = 0;
    for (int i = 0; i < m; i++) {
        const uint64_t from = span[i][0] > upto ? span[i][0] : upto;
        if (span[i][1] > from) { ran += span[i][1] - from; upto = span[i][1]; }
    }
    f->busy += (double)ran * ms; f->cbs++; f->cb_ms += cb_ms; f->untimed += (u64)(untimed > 0 ? untimed : 0);
}
// What the pull kernels counted since the command buffer before finished, to this one's pair (as `cp_ring`); then the
// line, 5 s or more after the last, at the first command buffer of a new circle (5): the ones before are whole, with
// every command buffer of theirs finished (under gt_lock). Whether `line` is to be written.
static int ap_say(int of, char *line, size_t size)
{
    static uint32_t seen[2];
    static u64 said;
    if (pull_head_buf) {
        const uint32_t *at = pull_head_buf.contents, now[2] = {at[PH_DRAWS], at[PH_UNITS]};
        if (of >= 0 && of < 4) { ap[of].draws += (uint32_t)(now[0] - seen[0]); ap[of].units += (uint32_t)(now[1] - seen[1]); }
        memcpy(seen, now, sizeof seen);
    }
    const u64 now = now_ns();
    if (!said) said = now;
    if (of != 5 || now - said < 5000000000ull) return 0;
    said = now;
    __typeof__(ap_whole) took;
    os_unfair_lock_lock(&ap_lock);
    memcpy(took, ap_whole, sizeof took); memset(ap_whole, 0, sizeof ap_whole);
    os_unfair_lock_unlock(&ap_lock);
    // (Sums over the window, as the "ab frames" line's; the first letter is VICTORY_METAL_AB2's half, the second VICTORY_METAL_AB's.)
    int n = snprintf(line, size, "victory_metal: ab pairs pull_title,%s (5 s):", ab_by_frames() ? ab_name() : "none");
    for (int p = 0; p < 4; p++) {
        const struct ap_pair *f = &ap[p];
        if (n > (int)size - 1) n = (int)size - 1;
        n += snprintf(line + n, size - (size_t)n, " %s frames %llu, gpu %.3f ms, compute %.3f, vertex %.3f, fragment %.3f, gaps %.3f, before kernels %.3f, before passes %.3f, stretches %llu, stretch %.3f, frame time %.1f, "
                      "frames over 100 ms %llu, the longest %.1f, encoders summed %.3f, command buffers %llu, command buffers summed %.3f, encoders of ours %llu, their time %.3f, title encoders with kernels %llu, "
                      "their time %.3f, pulled draws %llu, ring %.1f MiB, encoders not timed %llu;", AP_NAME[p], took[p].n, f->busy, f->compute, f->vertex, f->fragment, f->gaps, f->gaps_pull, f->gaps_pass, f->stretches, f->stretch,
                      (double)took[p].ns / 1e6, took[p].slow, (double)took[p].worst / 1e6, f->compute + f->vertex + f->fragment + f->sum, f->cbs, f->cb_ms, f->prep_n, f->prep, f->kern_n, f->kern, f->draws,
                      (double)f->units * 64.0 / 1048576.0, f->untimed);
    }
    if (n > (int)size - 2) n = (int)size - 2;
    line[n] = '\n'; line[n + 1] = 0;
    memset(ap, 0, sizeof ap);
    return 1;
}
// Counts command buffer's half `half` (1 A, 2 B, 3 both, 0 no pass), under gt_lock; the line when it is due.
static int cp_note(int half, char *line, size_t size)
{
    if (half == 3) cp_mixed++;
    else if (!half) cp_none++;
    const u64 now = now_ns();
    if (!cp_said_ns) cp_said_ns = now;
    if (now - cp_said_ns < 5000000000ull) return 0;
    cp_said_ns = now;
    int n = ab_clearpass() ? snprintf(line, size, "victory_metal: ab %s (5 s):", ab_name()) : snprintf(line, size, "victory_metal: ab frames %s (5 s):", ab_name());
    for (int h = 0; h < 2; h++) {
        const struct cp_half *c = &cp[h];
        char frames[120];
        cp_frame_text(frames, sizeof frames, h);
        n += snprintf(line + n, size - (size_t)n, " %c frames %llu,%s command buffers %llu, gpu %.3f ms, compute %.3f, vertex %.3f, fragment %.3f, "
                      "gaps %.3f (before mesh pull %.3f, blit %.3f, pass %.3f), idle %.3f (holes %.3f), passes %llu, without draws %llu (%.3f ms, timed %llu), "
                      "pass prep and mesh pull kernels %.3f ms, scratch ring taken %.1f MiB;", 'A' + h, atomic_exchange(&cp_presents[h], 0), frames, c->cbs, c->gpu, c->compute,
                      c->vertex, c->fragment, c->gaps, c->gaps_pull, c->gaps_blit, c->gaps_pass, (double)atomic_exchange(&cp_idle_ns[h], 0) * 1e-6,
                      (double)atomic_exchange(&cp_hole_ns[h], 0) * 1e-6, c->passes, c->empty, c->empty_ms, c->empty_timed, c->prep,
                      (double)c->ring * 64.0 / 1048576.0);
    }
    if (pull_sort())
        n += snprintf(line + n, size - (size_t)n, " compute pipelines set by mesh pull kernels: A %llu, B %llu;", atomic_exchange(&pull_psets_ab[0], 0),
                      atomic_exchange(&pull_psets_ab[1], 0));
    snprintf(line + n, size - (size_t)n, " command buffers of both halves %llu, with no pass %llu\n", cp_mixed, cp_none);
    memset(cp, 0, sizeof cp);
    cp_mixed = cp_none = 0;
    return 1;
}
// VICTORY_METAL_FENCE_DEPS=count (off by default; log only; step 0a of "fences by dependencies"): what a command
// buffer's schedule on the GPU would be if the title's compute encoders did not wait for the shading of the passes
// before them, worked out from the encoders' measured times. It takes no timestamp itself: VICTORY_METAL_GPU_TIMES=1
// or VICTORY_METAL_GPU_BY_PASS=1 must be taking them, and the model of today's waits is that of
// VICTORY_METAL_RR_FRAG_WAIT=3 (the fences `fence`, everything in order, and `gfence`, the compute and blit work in
// order); without either it says so once and counts nothing. Nothing of a frame is changed.
// Today (the model): a compute encoder waits for `fence` and updates both fences; a pass prep or mesh pull one
// right after a pass waits for and updates `gfence` alone; a blit waits for `fence` and updates both; a pass right
// after a pass or after such a `gfence`-only encoder has its geometry wait for `gfence` and its shading for `fence`,
// any other pass waits for `fence` before every stage; a pass updates `fence` after its shading.
// Each encoder keeps its measured duration (a pass: its geometry's and its shading's, where all four samples are
// there; else the whole pass is shading) and its measured lag: its start less the moment the model says its waits
// were over (a lag below zero is taken as zero and counted: how far the model is off). Three schedules are made
// from those: as now (the check: it should give the measured span back); "direction 1": a title compute encoder
// (ENC_TITLE) that has a pass between it and the compute or blit encoder before it waits for and updates `gfence`
// alone, and what follows it waits for both fences; "both directions", a ceiling: besides, no title compute encoder
// updates `fence`, and a pass's geometry and a `gfence`-only encoder wait only for the compute and blit work that is
// not the title's (so copies and pass prep that may in fact read what title compute wrote are let go too: not a gain
// to expect). Compute encoders stay one after another in all three. An upper bound: work beside other work is taken
// to run as fast as alone (a probe of 22 December: 1.0 to 1.3 times slower). An encoder with no timestamps (a stage
// that did not run) is taken as absent; a command buffer with more encoders than are timed is left out.
static int fd_on(void)
{
    static int on = -1;
    if (on < 0) {
        const char *v = getenv("VICTORY_METAL_FENCE_DEPS");
        // (=check: the layer's count by runs of dispatches, `metal/fence_deps.rs`; this count goes with it.)
        // (=causes: the layer says in each title dispatch's word what stands before it, and `fd_causes` adds the time by cause.)
        on = v && strcmp(v, "causes") == 0 ? 2 : v && (strcmp(v, "count") == 0 || strcmp(v, "check") == 0);
        if (v && v[0] && !on) fprintf(stderr, "victory_metal: VICTORY_METAL_FENCE_DEPS=%s: unknown (count, check, causes), off\n", v);
        if (on) fprintf(stderr, "victory_metal: VICTORY_METAL_FENCE_DEPS=count: the schedule without the waits of title compute for shading, "
                                "from the encoders' measured times (the \"fence deps\" line, every 5 s; log only)\n");
    }
    return on;
}
// Under gt_lock. `s0`, `d1`: a compute or blit encoder's start and duration, a pass's geometry's; `s2`, `d2`: a
// pass's shading's; ms from the command buffer's first sample. `cs`, `ce`: where the walk at hand put a compute
// encoder, or a pass's shading.
static struct fd_enc { int kind, title, prep, there, let; uint32_t told, steps, start, rules; double s0, d1, s2, d2, lag1, lag2, cs, ce; } fd_e[GT_MAX];
static struct { u64 cbs, used, over, absent, rel_n, d2_n, early_n, edge; double ms, used_ms, span[4], rel_ms, under[2], early_ms; } fd;
static int fd_last_kind = -1;
static u64 fd_presents_seen;
#define FD_NONE (-1.0)   // no encoder of the command buffer yet: below every time
static double fd_max(double a, double b) { return a > b ? a : b; }
static double fd_lag(double start, double ready)
{
    if (ready < 0) return 0;
    if (start < ready) { fd.early_n++; fd.early_ms += ready - start; return 0; }
    return start - ready;
}
// One walk over the command buffer's `n` encoders in the order they were encoded; gives its span (first start to
// last end, ms). `measure`: the measured times by today's waits, keeping each encoder's lag. Else the times the
// schedule `mode` gives (0 as now, 1 direction 1, 2 both directions, 3 direction 1 for the title compute encoders with
// `let` alone), counting what it lets go.
static double fd_walk(int n, int mode, int measure)
{
    double F = FD_NONE, G = FD_NONE, Gnt = FD_NONE, Gq = FD_NONE, lo = FD_NONE, hi = FD_NONE;
    int prev_kind = -1, prev_gonly = 0, prev_title = 0, prev_rel = 0, pass_since = 0;
    for (int i = 0; i < n; i++) {
        struct fd_enc *e = &fd_e[i];
        if (!e->there) {
            prev_kind = e->kind; prev_gonly = prev_title = prev_rel = 0;
            // (=causes: a pass with no timestamps, as one of clears alone may be, is a pass all the same: the compute after
            // it is let go or not as after another. Else it would wait here for every shading that a run let go before the
            // pass left going. =count and =check stay as they were, to be compared with the runs there are.)
            if (e->kind == 1 && fd_on() == 2) pass_since = 1;
            continue;
        }
        double start, end;
        if (e->kind == 1) {
            // (`g`: the pass's geometry waits for `gfence`, its shading for `fence`.)
            const int g = prev_kind == 1 || prev_gonly || prev_rel;
            const double rv = mode == 2 ? (g || prev_title ? Gnt : F) : (g ? G : F);
            const double vs = measure || rv < 0 ? e->s0 : rv + e->lag1;
            if (measure) e->lag1 = fd_lag(vs, rv);
            const double ve = vs + e->d1, rf = fd_max(F, ve);
            const double fs = measure ? e->s2 : rf + e->lag2;
            if (measure) e->lag2 = fd_lag(fs, rf);
            start = vs; end = fs + e->d2;
            e->cs = fs; e->ce = end;
            F = fd_max(F, end);
            if (!measure && mode == 2 && prev_title) fd.d2_n++;
            prev_kind = 1; prev_gonly = prev_title = prev_rel = 0; pass_since = 1;
        } else {
            const int blit = e->kind == 2, title = !blit && e->title;
            const int gonly = !blit && e->prep && prev_kind == 1;
            const int rel = mode >= 1 && title && pass_since && (mode != 3 || e->let);
            const int quiet = rel || (mode == 2 && title);
            // (In the ceiling a title compute encoder that is not let go still follows every compute and blit encoder before it.)
            const double r = gonly ? (mode == 2 ? Gnt : G) : rel ? (G < 0 ? 0 : G) : fd_max(F, mode == 2 && title ? G : Gq);
            start = measure || r < 0 ? e->s0 : r + e->lag1;
            if (measure) e->lag1 = fd_lag(start, r);
            end = start + e->d1;
            e->cs = start; e->ce = end;
            G = fd_max(G, end);
            if (quiet) Gq = fd_max(Gq, end);
            else if (!gonly) F = fd_max(F, end);
            if (!title) Gnt = fd_max(Gnt, end);
            if (!measure && mode == 1 && rel) { fd.rel_n++; fd.rel_ms += e->d1; }
            prev_kind = e->kind; prev_gonly = gonly; prev_title = title; prev_rel = rel; pass_since = 0;
        }
        if (lo < 0 || start < lo) lo = start;
        if (end > hi) hi = end;
    }
    return lo < 0 ? 0 : hi - lo;
}
// VICTORY_METAL_FENCE_DEPS=causes (log only): direction 1 by what the title put between a pass and its compute. Each
// title dispatch's word says it (victory-gpu `metal/fence_causes.rs`): at step k what is up to k in FD_STEP's order is
// taken to be no reason to wait, and the word has a bit for each step at which the dispatch is let go. An encoder is let
// go at a step where every title dispatch in it is; one with a dispatch that says nothing (work of the layer's own) is
// let go at none (so is one with a depth twin's sync, an unordered clear or the like in it: COMPUTE's `fd_told`), nor is
// one with a dispatch before any pass of its list. The steps are not each a part of the one
// after: letting a run go keeps the passes before it in the series, so a later run may be held at a higher step.
#define FD_STEPS 6
static const char *const FD_STEP[FD_STEPS] = {
    "nothing between", "barriers with none of a pass's work before", "named barriers with drawing before, not told or everything",
    "general barriers with the same", "other commands of the title's", "barriers that name a target of the passes" };
enum { FD_TOLD_ALL = 1, FD_TOLD_NOT = 2, FD_TOLD_CLEARS = 4, FD_TOLD_COPY = 8 };
// The first step that lets another command of the title's stand between.
#define FD_COMMAND 4
static struct {
    // The spans' sums, ms: as now; by step; by step without encoders whose series reaches the list's start; at step 1
    // without encoders right after a pass of clears put off.
    double now, step[FD_STEPS], own[FD_STEPS], no_clears, all;
    // Title compute encoders with a pass before them, and their own time: by the first step that lets them go
    // (FD_STEPS: none), those of them right after such clears, and those with a dispatch that says nothing.
    // `absent`: encoders with no timestamps, by kind (compute, render, blit).
    u64 n[FD_STEPS + 1], clears_n, untold_n, cbs, bad, absent[3];
    double ms[FD_STEPS + 1], clears_ms, untold_ms;
    // Encoders with a copy of the title's behind their last dispatch (FD_TOLD_COPY), which no dispatch's word tells:
    // held at the steps under FD_COMMAND in all the sums above. `loose`: the spans of those steps with them let go as
    // their dispatches say; and those a step under FD_COMMAND would let go but for the copy.
    double loose[FD_COMMAND], copy_ms;
    u64 copy_n;
} fc;
// The "barrier journal" (=causes, log only): the same by rules, which victory-gpu's `metal/barrier_journal.rs` (RULES,
// in this order) runs over the title's barriers at the submission, across its lists, where FD_STEP's steps stop at a
// list's start: only a schedule is worked out, nothing is let go. The first seven hold an encoder with a copy of the
// title's behind its last dispatch, as no word tells of it (FD_RULE_COPY: the rules that do not).
#define FD_RULES 10
static const char *const FD_RULE[FD_RULES] = {
    "legal (a target only drawing uses after, no drawing before, a read to a read of what the series did not write)",
    "legal, the programs' signs asked too", "legal, and past a boundary of ExecuteCommandLists", "that with the signs",
    "legal, and a side without a sync", "legal, the signs asked too, and drawing alone after what is no target", "the last two past such a boundary, the signs not asked",
    "only a barrier on a target holds", "everything but such a boundary and a wait", "everything but a wait" };
enum { FD_RULE_COPY = 0x380 };
static struct { double now, rule[FD_RULES], ms[FD_RULES]; u64 n[FD_RULES], before_n, cbs; double before_ms; } fr;
// A title dispatch goes into the encoder `r`: what its word says.
static void fd_told(struct gt_rec *r, u64 header)
{
    const uint32_t steps = (uint32_t)(header >> 34) & 63, start = (uint32_t)(header >> 40) & 63;
    const uint32_t rules = (uint32_t)(header >> 46) & ((1u << FD_RULES) - 1);
    r->told &= ~(uint32_t)FD_TOLD_COPY; // (Its word has the copies before it.)
    if (!(header >> 32 & 1)) { r->steps = r->rules = 0; r->told = (r->told & ~1u) | FD_TOLD_NOT; return; }
    if (!(r->told & (FD_TOLD_ALL | FD_TOLD_NOT))) { r->told |= FD_TOLD_ALL; r->steps = steps; r->rules = rules; }
    else { r->steps &= steps; r->rules &= rules; }
    r->start |= start;
    if (header >> 33 & 1) r->told |= FD_TOLD_CLEARS;
}
// The walk of mode 3 with the encoders `k` lets go (-1: none, FD_STEPS: every one); `own`: but those whose series
// reaches the list's start; `past`: but those right after a pass of clears put off; `loose`: with those that have a
// copy behind their last dispatch.
static int fd_held(const struct fd_enc *e, int k) { return k < FD_COMMAND && (e->told & FD_TOLD_COPY); }
static double fd_step(int n, int k, int own, int past, int loose)
{
    for (int i = 0; i < n; i++) {
        struct fd_enc *e = &fd_e[i];
        e->let = k == FD_STEPS || (k >= 0 && (e->steps >> k & 1) && (loose || !fd_held(e, k)) && !(own && (e->start >> k & 1)) && !(past && (e->told & FD_TOLD_CLEARS)));
    }
    return fd_walk(n, 3, 0);
}
// After `fd_note`'s walks (the lags are kept): `now`, `all` are what modes 0 and 1 gave.
static void fd_causes(int n, double now, double all)
{
    fc.cbs++; fc.now += now; fc.all += all;
    // (The two ends are the schedules there were before: with none let go as now, with every one direction 1.)
    if (fabs(fd_step(n, -1, 0, 0, 0) - now) > 1e-9 || fabs(fd_step(n, FD_STEPS, 0, 0, 0) - all) > 1e-9) fc.bad++;
    int copies = 0, differ = 0;
    for (int i = 0; i < n; i++) copies |= fd_e[i].kind == 0 && (fd_e[i].told & FD_TOLD_COPY);
    for (int k = 0; k < FD_STEPS; k++) {
        const double step = fd_step(n, k, 0, 0, 0);
        fc.step[k] += step; fc.own[k] += fd_step(n, k, 1, 0, 0);
        if (k < FD_COMMAND) { const double loose = fd_step(n, k, 0, 0, 1); fc.loose[k] += loose; differ |= fabs(loose - step) > 1e-9; }
    }
    if (differ && !copies) fc.bad++; // (With no such copy the two are the same schedule.)
    fc.no_clears += fd_step(n, 1, 0, 1, 0);
    for (int i = 0, pass_since = 0; i < n; i++) {
        const struct fd_enc *e = &fd_e[i];
        if (!e->there) { fc.absent[e->kind < 3 ? e->kind : 2]++; if (e->kind == 1) pass_since = 1; continue; }
        if (e->kind == 1) { pass_since = 1; continue; }
        if (e->kind == 0 && e->title && pass_since) {
            int k = 0;
            while (k < FD_STEPS && (!(e->steps >> k & 1) || fd_held(e, k))) k++;
            if ((e->told & FD_TOLD_COPY) && (e->steps & ((1u << FD_COMMAND) - 1))) { fc.copy_n++; fc.copy_ms += e->d1; }
            fc.n[k]++; fc.ms[k] += e->d1;
            if (e->told & FD_TOLD_CLEARS) { fc.clears_n++; fc.clears_ms += e->d1; }
            if ((e->told & FD_TOLD_NOT) || !(e->told & FD_TOLD_ALL)) { fc.untold_n++; fc.untold_ms += e->d1; }
        }
        pass_since = 0;
    }
}
// After `fd_causes`: the schedule by each rule, and the title compute encoders behind a pass that it lets go.
static int fd_rule_goes(const struct fd_enc *e, int k) { return (e->rules >> k & 1) && (!(e->told & FD_TOLD_COPY) || (FD_RULE_COPY >> k & 1)); }
static void fd_rules(int n, double now)
{
    fr.cbs++; fr.now += now;
    for (int k = 0; k < FD_RULES; k++) {
        for (int i = 0; i < n; i++) fd_e[i].let = fd_rule_goes(&fd_e[i], k);
        fr.rule[k] += fd_walk(n, 3, 0);
    }
    for (int i = 0, pass_since = 0; i < n; i++) {
        const struct fd_enc *e = &fd_e[i];
        if (e->there && e->kind == 0 && e->title && pass_since) {
            fr.before_n++; fr.before_ms += e->d1;
            for (int k = 0; k < FD_RULES; k++) if (fd_rule_goes(e, k)) { fr.n[k]++; fr.ms[k] += e->d1; }
        }
        if (e->kind == 1) pass_since = 1; else if (e->there) pass_since = 0;
    }
}
static void fd_rules_say(double f)
{
    char by[1800]; int m = 0;
    for (int k = 0; k < FD_RULES; k++) {
        m += snprintf(by + m, sizeof by - (size_t)m, "%s%d %s: %.3f (encoders %.1f, %.3f ms)", k ? "; " : "", k, FD_RULE[k], (fr.now - fr.rule[k]) / f, (double)fr.n[k] / f, fr.ms[k] / f);
        if (m >= (int)sizeof by) m = (int)sizeof by - 1;
    }
    fprintf(stderr, "victory_metal: barrier journal (VICTORY_METAL_FENCE_DEPS=causes, 5 s; log only, nothing is let go; by the model of \"fence deps\"): ms a "
            "frame the command buffers' spans (as now %.3f) would be shorter if title compute did not wait for the shading before it where the title's "
            "own barriers let it, by rule (in brackets the encoders behind a pass that go, and their own time; of %.1f, %.3f ms): %s. The boundary of two "
            "ExecuteCommandLists alone holds %.3f of what the legal rule lets go past it, and %.3f of everything but a wait. The waits across command "
            "buffers are in none; command buffers %llu\n",
            fr.now / f, (double)fr.before_n / f, fr.before_ms / f, by, (fr.rule[0] - fr.rule[2]) / f, (fr.rule[8] - fr.rule[9]) / f, fr.cbs);
    memset(&fr, 0, sizeof fr);
}
// The line, every 5 s, after "fence deps": `f` presents.
static void fd_causes_say(double f)
{
    char by[1600]; int m = 0; double last = fc.now, last_own = fc.now;
    for (int k = 0; k < FD_STEPS; k++) {
        m += snprintf(by + m, sizeof by - (size_t)m, "%s%s: %.3f (%+.3f; without the lists' starts %.3f, %+.3f; encoders first let go here %.1f, %.3f ms)",
                      k ? "; and " : "", FD_STEP[k], (fc.now - fc.step[k]) / f, (last - fc.step[k]) / f, (fc.now - fc.own[k]) / f,
                      (last_own - fc.own[k]) / f, (double)fc.n[k] / f, fc.ms[k] / f);
        if (m >= (int)sizeof by) m = (int)sizeof by - 1;
        last = fc.step[k]; last_own = fc.own[k];
    }
    fprintf(stderr, "victory_metal: fence causes (VICTORY_METAL_FENCE_DEPS=causes, 5 s; by the model of \"fence deps\"): ms a frame the command "
            "buffers' spans (as now %.3f) would be shorter if title compute did not wait for the shading before it where what the title put "
            "between is no more than: %s (in brackets what each adds: it goes by this order, another order would share it otherwise); the "
            "first four are without title compute encoders with a copy of the title's behind their last dispatch, a lower bound; with them as "
            "their dispatches alone say, an upper one: %.3f, %.3f, %.3f, %.3f; such encoders %.1f, %.3f ms; every "
            "title compute encoder let go %.3f; of the second sum without encoders right after a pass of clears put off %.3f; title compute "
            "encoders with a pass before them that no step lets go %.1f a frame, %.3f ms of their own time, of those with a dispatch that says "
            "nothing of what is before it %.1f, %.3f ms; right after a pass of clears put off %.1f, %.3f ms; encoders with no timestamps, a frame: compute %.1f, passes %.1f (each is a pass "
            "to the compute after it here, not to \"fence deps\" of =count and =check), blits %.1f; command buffers %llu, of them with a "
            "self-check that failed %llu (none let go as now, all let go as \"fence deps\" says, both bounds the same where there is no such copy; it must be 0)\n",
            fc.now / f, by, (fc.now - fc.loose[0]) / f, (fc.now - fc.loose[1]) / f, (fc.now - fc.loose[2]) / f, (fc.now - fc.loose[3]) / f,
            (double)fc.copy_n / f, fc.copy_ms / f, (fc.now - fc.all) / f, (fc.now - fc.no_clears) / f, (double)fc.n[FD_STEPS] / f, fc.ms[FD_STEPS] / f,
            (double)fc.untold_n / f, fc.untold_ms / f, (double)fc.clears_n / f, fc.clears_ms / f,
            (double)fc.absent[0] / f, (double)fc.absent[1] / f, (double)fc.absent[2] / f, fc.cbs, fc.bad);
    memset(&fc, 0, sizeof fc);
}
// After a walk: the shading that ran while a title compute encoder did, ms (the passes' shadings come one after
// another in every schedule, so the passes next to the encoder on either side are all there is to look at).
static double fd_under(int n)
{
    double sum = 0;
    for (int i = 0; i < n; i++) {
        const struct fd_enc *c = &fd_e[i];
        if (!c->there || c->kind != 0 || !c->title) continue;
        for (int side = -1; side <= 1; side += 2) {
            for (int j = i + side, seen = 0; j >= 0 && j < n && seen < 64; j += side) {
                const struct fd_enc *p = &fd_e[j];
                if (!p->there || p->kind != 1) continue;
                seen++;
                if (side < 0 ? p->ce <= c->cs : p->cs >= c->ce) break;
                const double from = fd_max(p->cs, c->cs), to = p->ce < c->ce ? p->ce : c->ce;
                if (to > from) sum += to - from;
            }
        }
    }
    return sum;
}
// A completed command buffer's encoders (`t`: their samples, `gt_q` each) into the sums.
static void fd_note(const uint64_t *t, const struct gt_rec *rec, int n, int gt_q, int untimed, double cb_ms, double ns_per_tick)
{
    static int said;
    if (rr_frag_level() < 3) {
        if (!said) { said = 1; fprintf(stderr, "victory_metal: VICTORY_METAL_FENCE_DEPS=count: its model of the waits is that of VICTORY_METAL_RR_FRAG_WAIT=3, which is not on: nothing is counted\n"); }
        return;
    }
    if (n <= 0) return;
    fd.cbs++; fd.ms += cb_ms;
    // (A wait across command buffers, which no schedule here counts: title compute first, after a pass last.)
    if (rec[0].kind == 0 && rec[0].cause == ENC_TITLE && fd_last_kind == 1) fd.edge++;
    fd_last_kind = (int)rec[n - 1].kind;
    if (untimed > 0 || n > GT_MAX) { fd.over++; return; }
    #define FD_OK(x_) ((x_) && (x_) != ~0ull)
    uint64_t base = ~0ull;
    for (int i = 0; i < GT_AT(n); i++) if (FD_OK(t[i]) && t[i] < base) base = t[i];
    #define FD_MS(x_) ((double)((x_) - base) * ns_per_tick / 1e6)
    for (int i = 0; i < n; i++) {
        struct fd_enc *e = &fd_e[i];
        const uint64_t a = t[GT_AT(i)], b = t[GT_AT(i) + 1];
        memset(e, 0, sizeof *e);
        e->kind = (int)rec[i].kind;
        e->title = rec[i].kind == 0 && rec[i].cause == ENC_TITLE;
        e->prep = rec[i].kind == 0 && (rec[i].cause == ENC_PASS_PREP || rec[i].cause == ENC_MESH_PULL);
        e->told = rec[i].told; e->steps = rec[i].steps; e->start = rec[i].start; e->rules = rec[i].rules;
        const int whole = FD_OK(a) && FD_OK(b) && b >= a;
        if (e->kind != 1) {
            if (whole) { e->there = 1; e->s0 = FD_MS(a); e->d1 = FD_MS(b) - e->s0; }
        } else {
            const uint64_t ve = gt_q == 4 ? t[GT_AT(i) + 2] : 0, fs = gt_q == 4 ? t[GT_AT(i) + 3] : 0;
            if (whole && FD_OK(ve) && FD_OK(fs) && ve >= a && fs >= a && fs <= b) {
                e->there = 1; e->s0 = FD_MS(a); e->d1 = FD_MS(ve) - e->s0; e->s2 = FD_MS(fs); e->d2 = FD_MS(b) - e->s2;
            } else if (whole) {
                e->there = 1; e->s0 = e->s2 = FD_MS(a); e->d2 = FD_MS(b) - e->s0;
            } else if (FD_OK(fs) && FD_OK(b) && b >= fs) {
                // (No vertex stage: the pass is its shading.)
                e->there = 1; e->s0 = e->s2 = FD_MS(fs); e->d2 = FD_MS(b) - e->s0;
            }
        }
        if (!e->there) fd.absent++;
    }
    #undef FD_OK
    #undef FD_MS
    fd.used++; fd.used_ms += cb_ms;
    fd.span[0] += fd_walk(n, 0, 1);
    const double now = fd_walk(n, 0, 0), all = fd_walk(n, 1, 0);
    fd.span[1] += now;
    fd.span[2] += all;
    fd.under[0] += fd_under(n);
    fd.span[3] += fd_walk(n, 2, 0);
    fd.under[1] += fd_under(n);
    if (fd_on() == 2) { fd_causes(n, now, all); fd_rules(n, now); }
}
// The line, every 5 s (before `bp_say`, which takes the window's presents when VICTORY_METAL_GPU_BY_PASS is on).
static void fd_say(void)
{
    const u64 all = atomic_load(&bp_presents);
    u64 presents = bp_on() ? all : all - fd_presents_seen;
    fd_presents_seen = bp_on() ? 0 : all;
    const double f = presents ? (double)presents : 1.0;
    fprintf(stderr, "victory_metal: fence deps (VICTORY_METAL_FENCE_DEPS=count, 5 s, %llu presents): command buffers counted %llu of %llu "
            "(%.1f of %.1f ms of their GPU time; left out for more encoders than are timed %llu), encoders with no timestamps taken as absent %llu; "
            "the command buffers' spans, first start to last end, ms a frame: measured %.3f, as now by the model %.3f, "
            "title compute not waiting for the shading before it %.3f, and a ceiling, neither passes nor their prep waiting for title compute %.3f; "
            "title compute encoders with a pass before them %.1f a frame, %.3f ms a frame of their own time (the waits the first schedule takes away); "
            "passes right after a title compute encoder %.1f a frame (the waits the ceiling takes away besides); "
            "shading that would run while title compute does %.3f and %.3f ms a frame; "
            "encoders that began before the model's wait was over %llu (%.3f ms a frame: how far the model of today's waits is off); "
            "title compute first in a command buffer after a pass last in the one before %.1f a frame (in no schedule)\n",
            presents, fd.used, fd.cbs, fd.used_ms, fd.ms, fd.over, fd.absent, fd.span[0] / f, fd.span[1] / f, fd.span[2] / f, fd.span[3] / f,
            (double)fd.rel_n / f, fd.rel_ms / f, (double)fd.d2_n / f, fd.under[0] / f, fd.under[1] / f, fd.early_n, fd.early_ms / f,
            (double)fd.edge / f);
    memset(&fd, 0, sizeof fd);
    if (fd_on() == 2) { fd_causes_say(f); fd_rules_say(f); }
}
// VICTORY_METAL_PULL_IN_TITLE: the title's encoders with mesh pull kernels in them, by their first program: their time is
// the title's and the kernels' together (nothing tells them apart inside an encoder), so it is in none of the lines by
// cause and by program. Under gt_lock.
static struct { u64 pipe, n, kern, calls; double ms; } gk[64];
static int gk_n;
static void gk_add(const struct gt_rec *r, double ms)
{
    const u64 pipe = r->pipe ? r->pipe : r->ipipe;
    int g = 0;
    while (g < gk_n && gk[g].pipe != pipe) g++;
    if (g == 64) g = 63; // (the last row takes what is over)
    if (g == gk_n) { gk_n++; memset(&gk[g], 0, sizeof gk[g]); gk[g].pipe = pipe; }
    gk[g].n++; gk[g].kern += r->kern; gk[g].calls += r->calls; gk[g].ms += ms;
}
static void gk_say(void)
{
    if (!gk_n) return;
    char line[4096]; double ms = 0; u64 enc = 0, kern = 0;
    for (int g = 0; g < gk_n; g++) { ms += gk[g].ms; enc += gk[g].n; kern += gk[g].kern; }
    int n = snprintf(line, sizeof line, "victory_metal: title encoders with mesh pull kernels (5 s; their time is of both, and in no line by cause or by program): %.1f ms in %llu encoders, "
                     "%llu kernels; by the encoder's first program (fnv ms/encoders/title's dispatches/kernels):", ms, enc, kern);
    for (int g = 0; g < gk_n && n < (int)sizeof line - 80; g++)
        n += snprintf(line + n, sizeof line - (size_t)n, " %016llx %.1f/%llu/%llu/%llu;", pf_find(gk[g].pipe), gk[g].ms, gk[g].n, gk[g].calls, gk[g].kern);
    fprintf(stderr, "%s\n", line);
    gk_n = 0;
}
static void gt_account(id<MTLCounterSampleBuffer> sb, struct gt_rec *rec, int n, int untimed, int gt_q, double cb_ms, int nb_half, int cp_of, int ap_of)
{
    const u64 own0 = now_ns();
    NSData *data = [sb resolveCounterRange:NSMakeRange(0, (NSUInteger)GT_AT(n))];
    if (!data || data.length < 8 * (NSUInteger)GT_AT(n)) return;
    const uint64_t *t = data.bytes;
    MTLTimestamp cpu = 0, gpu = 0;
    [device sampleTimestamps:&cpu gpuTimestamp:&gpu];
    os_unfair_lock_lock(&gt_lock);
    struct cp_half *const half = cp_of == 1 || cp_of == 2 ? &cp[cp_of - 1] : NULL;
    if (half) {
        half->cbs++; half->gpu += cb_ms;
        // (Counted with timestamps or not: a pass with no draw may have no vertex stage, and no start.)
        for (int i = 0; i < n; i++) if (rec[i].kind == 1) { half->passes++; half->empty += !rec[i].dcmds; }
    }
    if (!gt.clock_set) { gt.clock_set = 1; gt.cpu0 = cpu; gt.gpu0 = gpu; }
    else if (cpu > gt.cpu0 + 200000000ull && gpu > gt.gpu0) gt.ns_per_tick = (double)(cpu - gt.cpu0) / (double)(gpu - gt.gpu0);
    for (int i = 0; half && gt.ns_per_tick > 0 && i < n; i++) {
        if (rec[i].kind != 1 || rec[i].dcmds) continue;
        uint64_t a = t[GT_AT(i)], b = t[GT_AT(i) + 1];
        if ((!a || a == ~0ull) && gt_q == 4) a = t[GT_AT(i) + 3];
        if (!a || a == ~0ull || b == ~0ull || b < a) continue;
        half->empty_ms += (double)(b - a) * gt.ns_per_tick / 1e6;
        half->empty_timed++;
    }
    if (gt.ns_per_tick > 0) {
        for (int i = 0; i < n; i++) {
            uint64_t a = t[GT_AT(i)], b = t[GT_AT(i) + 1];
            if (a == ~0ull || b == ~0ull || b < a || (a == 0 && b != 0)) continue;
            double ms = (double)(b - a) * gt.ns_per_tick / 1e6;
            rec[i].took = ms;
            int k = rec[i].kind;
            gt.ms[k] += ms; gt.enc[k]++; gt.calls[k] += rec[i].calls;
            if (k == 0) {
                const int cz = rec[i].cause < ENC_CAUSES ? (int)rec[i].cause : ENC_TITLE;
                if (rec[i].kern) gk_add(&rec[i], ms); else { gt.cause_ms[cz] += ms; gt.cause_n[cz]++; }
                if (half && (cz == ENC_PASS_PREP || cz == ENC_MESH_PULL)) half->prep += ms;
            }
            // A render pass's stages: vertex start `a`, vertex end, fragment start, fragment end `b`.
            double vms = -1, wms = 0, fms = 0;
            if (k == 1 && gt_q == 4) {
                uint64_t ve = t[GT_AT(i) + 2], fs = t[GT_AT(i) + 3];
                if (a && ve && fs && ve != ~0ull && fs != ~0ull && ve >= a && fs <= b) {
                    vms = (double)(ve - a) * gt.ns_per_tick / 1e6;
                    wms = fs > ve ? (double)(fs - ve) * gt.ns_per_tick / 1e6 : 0;
                    fms = (double)(b - fs) * gt.ns_per_tick / 1e6;
                    const int fk = rec[i].first < DK_KINDS ? (int)rec[i].first : DK_NONE, dc = dc_class(rec[i].dcmds);
                    gt.st_first_ms[fk][0] += vms; gt.st_first_ms[fk][1] += wms; gt.st_first_ms[fk][2] += fms; gt.st_first_n[fk]++;
                    gt.st_dc_ms[dc][0] += vms; gt.st_dc_ms[dc][1] += wms; gt.st_dc_ms[dc][2] += fms; gt.st_dc_n[dc]++;
                } else gt.st_none++;
            }
            if (half && k == 0) half->compute += ms;
            // (A pass without its stages' times counts as fragment.)
            if (half && k == 1) { half->vertex += vms >= 0 ? vms : 0; half->fragment += vms >= 0 ? fms : ms; }
            if (rec[i].pull) pull_gpu_note(k, ms, vms, fms);
            if (bp_on()) { struct gt_rec as = rec[i]; if (as.kern) as.pipe = 0; bp_add(&as, ms, k == 1 && gt_q == 4 ? vms : -1, fms); }
            if (k == 1 && rec[i].pipe) {
                int g = -1;
                for (int j = 0; j < gr_n; j++) if (gr_h[j] == rec[i].pipe) { g = j; break; }
                if (g < 0 && gr_n < GR_MAX) { g = gr_n++; gr_h[g] = rec[i].pipe; gr_ms[g] = 0; gr_vms[g] = 0; gr_fms[g] = 0; gr_enc[g] = 0; gr_calls[g] = 0; gr_pchg[g] = 0; gr_w[g] = rec[i].w; gr_h_px[g] = rec[i].h; }
                if (g >= 0) { gr_ms[g] += ms; gr_enc[g]++; gr_calls[g] += rec[i].dcmds; gr_pchg[g] += rec[i].pchg; if (vms >= 0) { gr_vms[g] += vms; gr_fms[g] += fms; } }
            }
            if (nb_half && k == 0) { nb_ab_ms[nb_half - 1][2] += ms; nb_ab_n[nb_half - 1][2]++; }
            if (nb_half && k == 0 && rec[i].pipe && !rec[i].kern) {
                const int chain = nb_chain_of(rec[i].pipe);
                if (chain >= 0) { nb_ab_ms[nb_half - 1][chain] += ms; nb_ab_n[nb_half - 1][chain]++; }
            }
            if (k == 0 && rec[i].pipe && !rec[i].kern) {
                int g = -1;
                for (int j = 0; j < gp_n; j++) if (gp_h[j] == rec[i].pipe) { g = j; break; }
                if (g < 0 && gp_n < GP_MAX) { g = gp_n++; gp_h[g] = rec[i].pipe; gp_ms[g] = 0; gp_enc[g] = 0; gp_calls[g] = 0; gp_pchg[g] = 0; }
                if (g >= 0) { gp_ms[g] += ms; gp_enc[g]++; gp_calls[g] += rec[i].calls; gp_pchg[g] += rec[i].pchg; }
            }
            if (k == 0 && rec[i].chain && !rec[i].kern) {
                const struct gt_rec *r = &rec[i];
                int s = -1;
                for (int j = 0; j < swt_n; j++)
                    if (swt[j].place == r->chain && swt[j].pipe == r->pipe && swt[j].ipipe == r->ipipe && swt[j].how == r->how && swt[j].root == r->root) { s = j; break; }
                if (s < 0 && swt_n < SWT_MAX) {
                    s = swt_n++;
                    memset(&swt[s], 0, sizeof swt[s]);
                    swt[s].place = r->chain; swt[s].how = r->how; swt[s].pipe = r->pipe; swt[s].ipipe = r->ipipe; swt[s].root = r->root;
                    swt[s].gx = r->gx; swt[s].gy = r->gy; swt[s].gz = r->gz; swt[s].tx = r->tx; swt[s].ty = r->ty; swt[s].tz = r->tz;
                }
                if (s >= 0) { swt[s].ms += ms; swt[s].enc++; swt[s].calls += r->calls; swt[s].ind += r->ind; swt[s].groups += r->groups; }
                if (r->chain == 1) swt_chains++;
            }
            if (k == 1) {
                int b = -1;
                for (int j = 0; j < 32; j++) if (gt.sz[j].passes && gt.sz[j].w == rec[i].w && gt.sz[j].h == rec[i].h) { b = j; break; }
                if (b < 0) for (int j = 0; j < 32; j++) if (!gt.sz[j].passes) { b = j; gt.sz[j].w = rec[i].w; gt.sz[j].h = rec[i].h; break; }
                if (b >= 0) { gt.sz[b].passes++; gt.sz[b].draws += rec[i].calls; gt.sz[b].ms += ms; }
                const int cc = rec[i].cont < 3 ? (int)rec[i].cont : 0;
                gt.cont_ms[cc] += ms; gt.cont_n[cc]++; gt.cont_draws[cc] += rec[i].calls;
                const u64 area = (u64)rec[i].w * rec[i].h;
                const int lc = rg_class(rec[i].loads * area), sc = rg_class(rec[i].stores * area), dc = dc_class(rec[i].dcmds);
                gt.pl_ms[lc][dc] += ms; gt.pl_n[lc][dc]++;
                gt.ps_ms[sc] += ms; gt.ps_n[sc]++;
            }
            int worst = 0;
            for (int j = 1; j < 5; j++) if (gt.top_ms[j] < gt.top_ms[worst]) worst = j;
            if (ms > gt.top_ms[worst]) { gt.top_ms[worst] = ms; gt.top[worst] = rec[i]; }
        }
        // The records are the command buffer's first `n` encoders in the order they were encoded (timing
        // stops only at GT_MAX). A render pass is sampled at stage boundaries, and a stage that did not
        // run leaves its sample 0 (not ~0): taken from 0, a gap was the GPU clock itself (thousands of
        // seconds). So 0 is no timestamp too, and the gap is from the last encoder that had both.
        uint64_t last_end = 0;
        int across = 0, last_i = -1;
        for (int i = 0; i < n; i++) {
            uint64_t start_cur = t[GT_AT(i)], end_cur = t[GT_AT(i) + 1];
            if (!start_cur || !end_cur || start_cur == ~0ull || end_cur == ~0ull || end_cur < start_cur) {
                gt.gap_unsampled++;
                if (last_end) across = 1;
                continue;
            }
            if (last_end) {
                if (start_cur <= last_end) gt.gap_none++;
                else {
                    double ms = (double)(start_cur - last_end) * gt.ns_per_tick / 1e6;
                    int g = across ? ENC_CAUSES + 2 : rec[i].kind == 1 ? ENC_CAUSES : rec[i].kind == 2 ? ENC_CAUSES + 1
                          : rec[i].cause < ENC_CAUSES ? (int)rec[i].cause : ENC_TITLE;
                    if (ms > 1000.0) gt.gap_wild++;
                    else {
                        gt.gap_ms[g] += ms; gt.gap_n[g]++;
                        if (half) {
                            half->gaps += ms;
                            if (g == ENC_MESH_PULL) half->gaps_pull += ms;
                            else if (g == ENC_CAUSES) half->gaps_pass += ms;
                            else if (g == ENC_CAUSES + 1) half->gaps_blit += ms;
                        }
                        if (rec[i].kind == 1 && last_i >= 0) {
                            const struct gt_rec *pr = &rec[last_i];
                            int pk = across ? ENC_CAUSES + 2 : pr->kind == 1 ? ENC_CAUSES : pr->kind == 2 ? ENC_CAUSES + 1
                                   : pr->cause < ENC_CAUSES ? (int)pr->cause : ENC_TITLE;
                            int lc = rg_class((u64)rec[i].loads * rec[i].w * rec[i].h);
                            gt.rg_prev_ms[pk] += ms; gt.rg_prev_n[pk]++;
                            gt.rg_load_ms[lc] += ms; gt.rg_load_n[lc]++;
                            { const int cc = rec[i].cont < 3 ? (int)rec[i].cont : 0; gt.cont_gap_ms[cc] += ms; gt.cont_gap_n[cc]++; }
                            if (pk == ENC_CAUSES) {
                                int sc = rg_class((u64)pr->stores * pr->w * pr->h);
                                gt.rg_rr_ms[sc][lc] += ms; gt.rg_rr_n[sc][lc]++;
                            }
                            int pg = pk == ENC_CAUSES ? 0 : pk < ENC_CAUSES ? 1 : 2, pp = rec[i].prep != 0;
                            int fk = rec[i].first < DK_KINDS ? (int)rec[i].first : DK_NONE;
                            gt.rg_prep_ms[pp][pg] += ms; gt.rg_prep_n[pp][pg]++;
                            gt.rg_first_ms[fk][pg] += ms; gt.rg_first_n[fk][pg]++;
                            if (fk != DK_NONE) { int mc = mf_class(&rec[i]); gt.rg_mf_ms[mc][pg] += ms; gt.rg_mf_n[mc][pg]++; }
                        }
                    }
                }
            }
            last_end = end_cur;
            last_i = i;
            across = 0;
        }
        // VICTORY_METAL_GPU_BY_PASS: a command buffer with every encoder timed: its encoders' union, the gaps between
        // them, and the rest of its GPU time (before the first encoder and after the last).
        if (bp_on()) {
            bp_untimed += (u64)(untimed > 0 ? untimed : 0);
            if (untimed <= 0 && n < GT_MAX && cb_ms > 0) {
                uint64_t lo = 0, hi = 0; double uni = 0, gaps = 0; int ok = 1;
                for (int i = 0; i < n && ok; i++) {
                    const uint64_t a = t[GT_AT(i)], b = t[GT_AT(i) + 1];
                    if (!a || !b || a == ~0ull || b == ~0ull || b < a) { ok = 0; break; }
                    if (!hi) { lo = a; hi = b; uni += (double)(b - a); continue; }
                    if (a > hi) { gaps += (double)(a - hi); uni += (double)(b - a); hi = b; }
                    else if (b > hi) { uni += (double)(b - hi); hi = b; }
                    if (a < lo) lo = a;
                }
                if (ok && hi) {
                    const double u = uni * gt.ns_per_tick / 1e6, g = gaps * gt.ns_per_tick / 1e6;
                    bp_full_cbs++; bp_full_ms += cb_ms; bp_union_ms += u; bp_gaps_ms += g;
                    if (cb_ms > u + g) bp_edges_ms += cb_ms - u - g;
                }
            }
        }
        if (ap_of >= 0) ap_note(t, rec, n, gt_q, untimed, cb_ms, gt.ns_per_tick, ap_of);
        // VICTORY_METAL_FENCE_DEPS=count: the command buffer's schedule without the waits of title compute for shading.
        if (fd_on()) fd_note(t, rec, n, gt_q, untimed, cb_ms, gt.ns_per_tick);
    }
    // What ran beside what (`beside_ms`): each timed encoder against the twelve encoded after it. A pass's
    // vertex stage is [start, vertex end] and its fragment stage [fragment start, end] when all four samples
    // are there (gt_q == 4), else the whole pass counts as its fragment stage.
    if (gt.ns_per_tick > 0) {
        #define GT_OK(x_, y_) ((x_) && (y_) && (x_) != ~0ull && (y_) != ~0ull && (y_) >= (x_))
        #define GT_BOTH(a0_, a1_, b0_, b1_) (((a1_) < (b1_) ? (a1_) : (b1_)) > ((a0_) > (b0_) ? (a0_) : (b0_)) \
            ? (double)(((a1_) < (b1_) ? (a1_) : (b1_)) - ((a0_) > (b0_) ? (a0_) : (b0_))) * gt.ns_per_tick / 1e6 : 0.0)
        for (int i = 0; i < n; i++) {
            const uint64_t a0 = t[GT_AT(i)], a1 = t[GT_AT(i) + 1];
            if (!GT_OK(a0, a1) || rec[i].kind == 2) continue;
            uint64_t av1 = a0, af0 = a0; // a pass: vertex end, fragment start
            if (rec[i].kind == 1 && gt_q == 4) {
                const uint64_t ve = t[GT_AT(i) + 2], fs = t[GT_AT(i) + 3];
                if (GT_OK(a0, ve) && GT_OK(fs, a1)) { av1 = ve; af0 = fs; }
            }
            for (int j = i + 1; j < n && j <= i + 12; j++) {
                const uint64_t b0 = t[GT_AT(j)], b1 = t[GT_AT(j) + 1];
                if (!GT_OK(b0, b1) || rec[j].kind == 2) continue;
                uint64_t bv1 = b0, bf0 = b0;
                if (rec[j].kind == 1 && gt_q == 4) {
                    const uint64_t ve = t[GT_AT(j) + 2], fs = t[GT_AT(j) + 3];
                    if (GT_OK(b0, ve) && GT_OK(fs, b1)) { bv1 = ve; bf0 = fs; }
                }
                if (rec[i].kind == 0 && rec[j].kind == 0) gt.beside_ms[2] += GT_BOTH(a0, a1, b0, b1);
                else if (rec[i].kind == 0) { gt.beside_ms[0] += GT_BOTH(a0, a1, b0, bv1); gt.beside_ms[1] += GT_BOTH(a0, a1, bf0, b1); }
                else if (rec[j].kind == 0) { gt.beside_ms[0] += GT_BOTH(a0, av1, b0, b1); gt.beside_ms[1] += GT_BOTH(af0, a1, b0, b1); }
                else gt.beside_ms[3] += GT_BOTH(af0, a1, b0, bv1) + GT_BOTH(a0, av1, bf0, b1);
            }
        }
        #undef GT_OK
        #undef GT_BOTH
    }
    if ((u64)n > gt.max_n) gt.max_n = (u64)n;
    if (n >= GT_MAX) gt.full_cbs++;
    gt.untimed += (u64)(untimed > 0 ? untimed : 0);
    if (gt_q != 4) gt.two_only++;
    gt.submits++;
    u64 now = now_ns();
    if (now - gt.last_ns > 5000000000ull) {
        if (gt.last_ns) {
            fprintf(stderr, "victory_metal: gpu times (5 s, %llu submits): compute %.0f ms in %llu encoders (%llu dispatches), render %.0f ms in %llu passes (%llu draws), blit %.0f ms in %llu encoders (%llu commands)\n",
                    gt.submits, gt.ms[0], gt.enc[0], gt.calls[0], gt.ms[1], gt.enc[1], gt.calls[1], gt.ms[2], gt.enc[2], gt.calls[2]);
            for (int j = 0; j < 5; j++) {
                const struct gt_rec *r = &gt.top[j];
                if (gt.top_ms[j] <= 0) continue;
                if (r->kind == 0) fprintf(stderr, "victory_metal:   %6.2f ms compute, %u dispatches, first %ux%ux%u groups of %ux%ux%u, first pipeline %#llx\n", gt.top_ms[j], r->calls, r->gx, r->gy, r->gz, r->tx, r->ty, r->tz, r->pipe);
                else if (r->kind == 2) fprintf(stderr, "victory_metal:   %6.2f ms blit, %u commands\n", gt.top_ms[j], r->calls);
                else fprintf(stderr, "victory_metal:   %6.2f ms render %ux%u, %u draws\n", gt.top_ms[j], r->w, r->h, r->calls);
            }
            gk_say();
            // A render pass is timed from its vertex start to its fragment end: its load and store actions
            // fall in the gaps before and after it.
            fprintf(stderr, "victory_metal: gpu gaps before encoders (5 s, within a command buffer): compute title %.0f ms/%llu, "
                    "pass prep %.0f ms/%llu, indirect split %.0f ms/%llu, depth sync %.0f ms/%llu, clear uav %.0f ms/%llu, "
                    "render %.0f ms/%llu, blit %.0f ms/%llu, after encoders without timestamps %.0f ms/%llu; none or overlapping %llu, "
                    "encoders without timestamps %llu, over 1 s (left out) %llu; timed encoders per "
                    "command buffer at most %llu of %d, command buffers full %llu, encoders untimed %llu\n",
                    gt.gap_ms[ENC_TITLE], gt.gap_n[ENC_TITLE], gt.gap_ms[ENC_PASS_PREP], gt.gap_n[ENC_PASS_PREP],
                    gt.gap_ms[ENC_INDIRECT_SPLIT], gt.gap_n[ENC_INDIRECT_SPLIT], gt.gap_ms[ENC_DEPTH_SYNC], gt.gap_n[ENC_DEPTH_SYNC],
                    gt.gap_ms[ENC_CLEAR_UAV], gt.gap_n[ENC_CLEAR_UAV], gt.gap_ms[ENC_CAUSES], gt.gap_n[ENC_CAUSES],
                    gt.gap_ms[ENC_CAUSES + 1], gt.gap_n[ENC_CAUSES + 1], gt.gap_ms[ENC_CAUSES + 2], gt.gap_n[ENC_CAUSES + 2],
                    gt.gap_none, gt.gap_unsampled, gt.gap_wild,
                    gt.max_n, GT_MAX, gt.full_cbs, gt.untimed);
            fprintf(stderr, "victory_metal: gpu gaps before render passes (5 s), by the encoder before: render %.0f ms/%llu, "
                    "compute title %.0f ms/%llu, pass prep %.0f ms/%llu, indirect split %.0f ms/%llu, depth sync %.0f ms/%llu, "
                    "clear uav %.0f ms/%llu, blit %.0f ms/%llu, without timestamps %.0f ms/%llu\n",
                    gt.rg_prev_ms[ENC_CAUSES], gt.rg_prev_n[ENC_CAUSES], gt.rg_prev_ms[ENC_TITLE], gt.rg_prev_n[ENC_TITLE],
                    gt.rg_prev_ms[ENC_PASS_PREP], gt.rg_prev_n[ENC_PASS_PREP], gt.rg_prev_ms[ENC_INDIRECT_SPLIT],
                    gt.rg_prev_n[ENC_INDIRECT_SPLIT], gt.rg_prev_ms[ENC_DEPTH_SYNC], gt.rg_prev_n[ENC_DEPTH_SYNC],
                    gt.rg_prev_ms[ENC_CLEAR_UAV], gt.rg_prev_n[ENC_CLEAR_UAV], gt.rg_prev_ms[ENC_CAUSES + 1],
                    gt.rg_prev_n[ENC_CAUSES + 1], gt.rg_prev_ms[ENC_CAUSES + 2], gt.rg_prev_n[ENC_CAUSES + 2]);
            if (gt.gap_n[ENC_MESH_PULL] || gt.rg_prev_n[ENC_MESH_PULL])
                fprintf(stderr, "victory_metal: gpu gaps (5 s) before mesh pull compute %.0f ms/%llu; before render passes after mesh pull "
                        "compute %.0f ms/%llu\n", gt.gap_ms[ENC_MESH_PULL], gt.gap_n[ENC_MESH_PULL], gt.rg_prev_ms[ENC_MESH_PULL],
                        gt.rg_prev_n[ENC_MESH_PULL]);
            fprintf(stderr, "victory_metal: gpu compute by cause (5 s; ms/encoders): title %.0f/%llu, pass prep %.0f/%llu, indirect split %.0f/%llu, "
                    "depth sync %.0f/%llu, clear uav %.0f/%llu, mesh pull %.0f/%llu; run beside another encoder of the command buffer: "
                    "compute beside a vertex stage %.0f ms, beside a fragment stage %.0f ms, compute beside compute %.0f ms, a vertex stage "
                    "beside another pass's fragment stage %.0f ms\n",
                    gt.cause_ms[ENC_TITLE], gt.cause_n[ENC_TITLE], gt.cause_ms[ENC_PASS_PREP], gt.cause_n[ENC_PASS_PREP],
                    gt.cause_ms[ENC_INDIRECT_SPLIT], gt.cause_n[ENC_INDIRECT_SPLIT], gt.cause_ms[ENC_DEPTH_SYNC], gt.cause_n[ENC_DEPTH_SYNC],
                    gt.cause_ms[ENC_CLEAR_UAV], gt.cause_n[ENC_CLEAR_UAV], gt.cause_ms[ENC_MESH_PULL], gt.cause_n[ENC_MESH_PULL],
                    gt.beside_ms[0], gt.beside_ms[1], gt.beside_ms[2], gt.beside_ms[3]);
            {
                // Attachments x pass area in pixels: loaded (load action Load) by this pass; after a render
                // pass, stored (store action Store) by it, against this pass's loaded, nonzero cells only.
                char rl[1600]; int rn = snprintf(rl, sizeof rl, "victory_metal: gpu gaps before render passes (5 s), by loaded attachments x area:");
                for (int c = 0; c < RG_CLASSES; c++)
                    rn += snprintf(rl + rn, sizeof rl - rn, " %s %.0f ms/%llu;", rg_class_name[c], gt.rg_load_ms[c], gt.rg_load_n[c]);
                rn += snprintf(rl + rn, sizeof rl - rn, " after a render pass, by its stored x this one's loaded:");
                for (int sc = 0; sc < RG_CLASSES; sc++)
                    for (int lc = 0; lc < RG_CLASSES; lc++)
                        if (gt.rg_rr_n[sc][lc] && rn < (int)sizeof rl - 60)
                            rn += snprintf(rl + rn, sizeof rl - rn, " stored %s loaded %s %.0f ms/%llu;", rg_class_name[sc],
                                           rg_class_name[lc], gt.rg_rr_ms[sc][lc], gt.rg_rr_n[sc][lc]);
                fprintf(stderr, "%s\n", rl);
            }
            {
                // By the encoder before (render, compute, other), nonzero cells only.
                static const char *const pg_name[3] = {"after render", "after compute", "after other"};
                char dl[2400]; int dn = snprintf(dl, sizeof dl, "victory_metal: gpu gaps before render passes (5 s), by jobs in the compute encoder before:");
                for (int pp = 0; pp < 2; pp++)
                    for (int pg = 0; pg < 3; pg++)
                        if (gt.rg_prep_n[pp][pg] && dn < (int)sizeof dl - 80)
                            dn += snprintf(dl + dn, sizeof dl - dn, " %s %s %.0f ms/%llu;", pp ? "jobs" : "no jobs", pg_name[pg],
                                           gt.rg_prep_ms[pp][pg], gt.rg_prep_n[pp][pg]);
                dn += snprintf(dl + dn, sizeof dl - dn, " by first draw:");
                for (int fk = 0; fk < DK_KINDS; fk++)
                    for (int pg = 0; pg < 3; pg++)
                        if (gt.rg_first_n[fk][pg] && dn < (int)sizeof dl - 80)
                            dn += snprintf(dl + dn, sizeof dl - dn, " %s %s %.0f ms/%llu;", dk_name[fk], pg_name[pg],
                                           gt.rg_first_ms[fk][pg], gt.rg_first_n[fk][pg]);
                dn += snprintf(dl + dn, sizeof dl - dn, " by mesh draws before the first vertex draw:");
                for (int mc = 0; mc < MF_CLASSES; mc++)
                    for (int pg = 0; pg < 3; pg++)
                        if (gt.rg_mf_n[mc][pg] && dn < (int)sizeof dl - 80)
                            dn += snprintf(dl + dn, sizeof dl - dn, " %s %s %.0f ms/%llu;", mf_name[mc], pg_name[pg],
                                           gt.rg_mf_ms[mc][pg], gt.rg_mf_n[mc][pg]);
                fprintf(stderr, "%s\n", dl);
            }
            if (merge_draws_on()) {
                u64 mv[MERGE_COUNTERS];
                for (int q = 0; q < MERGE_COUNTERS; q++) mv[q] = atomic_exchange(&merge_n[q], 0);
                // Draws that could have joined a run (a merged pipeline, one record) but ran alone.
                u64 singles = mv[MERGE_IN] > mv[MERGE_MERGED] + mv[MERGE_COUNTED] + mv[MERGE_NO_VARIANT]
                    ? mv[MERGE_IN] - mv[MERGE_MERGED] - mv[MERGE_COUNTED] - mv[MERGE_NO_VARIANT] : 0;
                fprintf(stderr, "victory_metal: draw merge (5 s): indirect mesh draws %llu -> commands %llu; %llu runs merging %llu draws; "
                        "not merged %llu (runs broken by: other commands between %llu, arguments outside user data %llu, "
                        "128-draw split %llu; no merged pipeline %llu, count buffer or several records %llu, no scratch room %llu)\n",
                        mv[MERGE_IN], mv[MERGE_OUT], mv[MERGE_RUNS], mv[MERGE_MERGED], singles, mv[MERGE_NOT_ARGS_ONLY],
                        mv[MERGE_OUTSIDE], mv[MERGE_SPLIT], mv[MERGE_NO_VARIANT], mv[MERGE_COUNTED], mv[MERGE_NO_SPACE]);
                char brk[600]; int bn = snprintf(brk, sizeof brk, "victory_metal: draw merge (5 s): other commands between, by the first after a run's last draw:");
                for (int q = 0; q < 32; q++) {
                    u64 v = atomic_exchange(&merge_break[q], 0);
                    if (v && bn < (int)sizeof brk - 40) bn += snprintf(brk + bn, sizeof brk - bn, " %s %llu;", k_name[q], v);
                }
                fprintf(stderr, "%s\n", brk);
            }
        }
        if (fd_on() && gt.last_ns) fd_say();
        if (bp_on()) bp_say(gt.last_ns ? now - gt.last_ns : 0);
        if (gt.last_ns && gp_n) {
            // The GP_TOP costliest (with their container's hash, as "compute pipeline ... fnv" gives it), then
            // all the others in one line: every encoder's time is in one of the two.
            for (int r = 0; r < GP_TOP; r++) {
                int best = -1;
                for (int j = 0; j < gp_n; j++) if (gp_ms[j] > 0 && (best < 0 || gp_ms[j] > gp_ms[best])) best = j;
                if (best < 0) break;
                fprintf(stderr, "victory_metal: gpu by pipeline (5 s): %#llx %.0f ms in %llu encoders, %llu dispatches, fnv %016llx, %.1f us an encoder, "
                        "%.1f pipelines set an encoder\n",
                        gp_h[best], gp_ms[best], gp_enc[best], gp_calls[best], pf_find(gp_h[best]),
                        gp_enc[best] ? gp_ms[best] * 1000.0 / (double)gp_enc[best] : 0.0,
                        gp_enc[best] ? (double)gp_pchg[best] / (double)gp_enc[best] : 0.0);
                gp_ms[best] = -1;
            }
            double rest_ms = 0; u64 rest_enc = 0, rest_calls = 0, rest_n = 0;
            for (int j = 0; j < gp_n; j++) if (gp_ms[j] > 0) { rest_ms += gp_ms[j]; rest_enc += gp_enc[j]; rest_calls += gp_calls[j]; rest_n++; }
            if (rest_n)
                fprintf(stderr, "victory_metal: gpu by pipeline (5 s): %llu other first pipelines %.0f ms in %llu encoders, %llu dispatches%s\n",
                        rest_n, rest_ms, rest_enc, rest_calls, gp_n >= GP_MAX ? " (the table was full: more went uncounted)" : "");
        }
        gp_n = 0;
        if (gt.last_ns && gr_n) {
            for (int r = 0; r < GR_TOP; r++) {
                int best = -1;
                for (int j = 0; j < gr_n; j++) if (gr_ms[j] > 0 && (best < 0 || gr_ms[j] > gr_ms[best])) best = j;
                if (best < 0) break;
                fprintf(stderr, "victory_metal: gpu by render pipeline (5 s; a pass's first): %#llx %.0f ms in %llu passes, %llu draw commands; "
                        "vertex stage %.0f ms, fragment stage %.0f ms; first pass %ux%u, %.1f pipelines set a pass\n",
                        gr_h[best], gr_ms[best], gr_enc[best], gr_calls[best], gr_vms[best], gr_fms[best], gr_w[best], gr_h_px[best],
                        gr_enc[best] ? (double)gr_pchg[best] / (double)gr_enc[best] : 0.0);
                gr_ms[best] = -1;
            }
            double rest_ms = 0; u64 rest_enc = 0, rest_n = 0;
            for (int j = 0; j < gr_n; j++) if (gr_ms[j] > 0) { rest_ms += gr_ms[j]; rest_enc += gr_enc[j]; rest_n++; }
            if (rest_n)
                fprintf(stderr, "victory_metal: gpu by render pipeline (5 s; a pass's first): %llu others %.0f ms in %llu passes%s\n",
                        rest_n, rest_ms, rest_enc, gr_n >= GR_MAX ? " (the table was full: more went uncounted)" : "");
        }
        gr_n = 0;
        if (gt.last_ns) {
            char line[1500]; int n = snprintf(line, sizeof line, "victory_metal: render pass stages (5 s; vertex stage/between/fragment stage ms, passes) by first draw:");
            for (int fk = 0; fk < DK_KINDS; fk++)
                if (gt.st_first_n[fk] && n < (int)sizeof line - 100)
                    n += snprintf(line + n, sizeof line - n, " %s %.0f/%.0f/%.0f %llu;", dk_name[fk], gt.st_first_ms[fk][0],
                                  gt.st_first_ms[fk][1], gt.st_first_ms[fk][2], gt.st_first_n[fk]);
            n += snprintf(line + n, sizeof line - n, " by draw commands:");
            for (int d = 0; d < DC_CLASSES; d++)
                if (gt.st_dc_n[d] && n < (int)sizeof line - 100)
                    n += snprintf(line + n, sizeof line - n, " %s %.0f/%.0f/%.0f %llu;", dc_class_name[d], gt.st_dc_ms[d][0],
                                  gt.st_dc_ms[d][1], gt.st_dc_ms[d][2], gt.st_dc_n[d]);
            snprintf(line + n, sizeof line - n, " passes without all four timestamps %llu; command buffers with two samples an encoder %llu",
                     gt.st_none, gt.two_only);
            fprintf(stderr, "%s\n", line);
            // Direct mesh draws and the runs a merged draw could take; pipelines by pass.
            u64 dd = atomic_exchange(&dm_draws, 0), dr = atomic_exchange(&dm_runs, 0), ds = atomic_exchange(&dm_single, 0);
            u64 dp = atomic_exchange(&dm_same_pipe, 0);
            n = snprintf(line, sizeof line, "victory_metal: direct mesh draws (5 s): %llu draws in %llu runs of one pipeline with only arguments "
                         "between (%llu runs of one draw); a draw after another starts a new run at:", dd, dr, ds);
            for (int q = 0; q < 32; q++) {
                u64 v = atomic_exchange(&dm_break[q], 0);
                if (v && n < (int)sizeof line - 120) n += snprintf(line + n, sizeof line - n, " %s %llu;", k_name[q], v);
            }
            snprintf(line + n, sizeof line - n, " of them with the same pipeline %llu; merged (VICTORY_MERGE_DIRECT): %llu runs of %llu draws", dp,
                     atomic_exchange(&dmm_runs, 0), atomic_exchange(&dmm_draws, 0));
            fprintf(stderr, "%s\n", line);
            u64 ph[5];
            for (int q = 0; q < 5; q++) ph[q] = atomic_exchange(&pp_hist[q], 0);
            fprintf(stderr, "victory_metal: render pipelines by pass (5 s): %llu passes set %llu pipelines, %llu different ones, %llu sets of one the "
                    "pass had set before; passes by different pipelines: 1 %llu, 2-3 %llu, 4-7 %llu, 8-15 %llu, 16+ %llu\n",
                    atomic_exchange(&pp_passes, 0), atomic_exchange(&pp_sets, 0), atomic_exchange(&pp_distinct, 0),
                    atomic_exchange(&pp_returns, 0), ph[0], ph[1], ph[2], ph[3], ph[4]);
            n = snprintf(line, sizeof line, "victory_metal: render pipelines by pass size (5 s; passes/pipelines set/different/set before):");
            for (int q = 0; q < PPZ; q++)
                if (pp_sz[q].passes && pp_sz[q].sets > pp_sz[q].passes && n < (int)sizeof line - 90)
                    n += snprintf(line + n, sizeof line - n, " %ux%u %llu/%llu/%llu/%llu;", pp_sz[q].w, pp_sz[q].h, pp_sz[q].passes, pp_sz[q].sets,
                                  pp_sz[q].distinct, pp_sz[q].returns);
            fprintf(stderr, "%s\n", line);
            memset(pp_sz, 0, sizeof pp_sz);
        }
        memset(gt.st_first_ms, 0, sizeof gt.st_first_ms); memset(gt.st_first_n, 0, sizeof gt.st_first_n);
        memset(gt.st_dc_ms, 0, sizeof gt.st_dc_ms); memset(gt.st_dc_n, 0, sizeof gt.st_dc_n); gt.st_none = 0; gt.two_only = 0;
        if (gt.last_ns && swt_n) {
            // In chain order; at one place, the costliest first.
            double total = 0;
            for (int j = 0; j < swt_n; j++) total += swt[j].ms;
            fprintf(stderr, "victory_metal: gpu split chain (VICTORY_METAL_SPLIT_FNV, 5 s): %llu chains, %.0f ms in all\n", swt_chains, total);
            for (int r = 0; r < swt_n; r++) {
                int best = -1;
                for (int j = 0; j < swt_n; j++) {
                    if (swt[j].ms < 0) continue;
                    if (best < 0 || swt[j].root < swt[best].root
                        || (swt[j].root == swt[best].root && (swt[j].place < swt[best].place || (swt[j].place == swt[best].place && swt[j].ms > swt[best].ms)))) best = j;
                }
                if (best < 0) break;
                char what[240];
                if (swt[best].how == 3)
                    snprintf(what, sizeof what, "its encoder before the chain: %llu dispatches, first pipeline %#llx fnv %016llx; "
                             "%llu indirect records, first pipeline %#llx fnv %016llx", swt[best].calls, swt[best].pipe,
                             pf_find(swt[best].pipe), swt[best].ind, swt[best].ipipe, pf_find(swt[best].ipipe));
                else if (swt[best].how == 2) snprintf(what, sizeof what, "indirect clamp only");
                else if (swt[best].how == 1)
                    snprintf(what, sizeof what, "pipeline %#llx fnv %016llx, indirect %llu records, groups of %ux%ux%u", swt[best].pipe,
                             pf_find(swt[best].pipe), swt[best].ind, swt[best].tx, swt[best].ty, swt[best].tz);
                else
                    snprintf(what, sizeof what, "pipeline %#llx fnv %016llx, %llu dispatches, first %ux%ux%u groups of %ux%ux%u", swt[best].pipe,
                             pf_find(swt[best].pipe), swt[best].calls, swt[best].gx, swt[best].gy, swt[best].gz, swt[best].tx, swt[best].ty, swt[best].tz);
                // Thread groups: all the place's, per encoder, and its time per group.
                char grp[120] = "";
                if (swt[best].how != 2 && swt[best].enc)
                    snprintf(grp, sizeof grp, "; %llu groups, %.0f per encoder, %.3f us per group", swt[best].groups,
                             (double)swt[best].groups / (double)swt[best].enc,
                             swt[best].groups ? swt[best].ms * 1000.0 / (double)swt[best].groups : 0.0);
                fprintf(stderr, "victory_metal:   chain of %016llx %3u: %s: %.2f ms in %llu encoders (%.0f us each)%s\n", pf_find(swt[best].root),
                        swt[best].place, what, swt[best].ms, swt[best].enc, swt[best].enc ? swt[best].ms * 1000.0 / (double)swt[best].enc : 0.0, grp);
                swt[best].ms = -1;
            }
        }
        swt_n = 0; swt_chains = 0;
        if (gt.last_ns) {
            char line[2600]; int n = snprintf(line, sizeof line, "victory_metal: render passes by size (5 s):");
            for (int j = 0; j < 32; j++) if (gt.sz[j].passes && n < (int)sizeof line - 70)
                n += snprintf(line + n, sizeof line - n, " %ux%u %llu passes %llu draws %.0f ms;", gt.sz[j].w, gt.sz[j].h, gt.sz[j].passes, gt.sz[j].draws, gt.sz[j].ms);
            fprintf(stderr, "%s\n", line);
            fprintf(stderr, "victory_metal: render passes continuing the one before (5 s; same targets, no clear, nothing or only "
                    "barriers between): without pass prep jobs %llu passes %llu draws %.0f ms, gaps before them %.0f ms/%llu; with "
                    "pass prep jobs %llu passes %llu draws %.0f ms, gaps before them %.0f ms/%llu; all other passes %llu passes "
                    "%llu draws %.0f ms, gaps before them %.0f ms/%llu\n",
                    gt.cont_n[1], gt.cont_draws[1], gt.cont_ms[1], gt.cont_gap_ms[1], gt.cont_gap_n[1],
                    gt.cont_n[2], gt.cont_draws[2], gt.cont_ms[2], gt.cont_gap_ms[2], gt.cont_gap_n[2],
                    gt.cont_n[0], gt.cont_draws[0], gt.cont_ms[0], gt.cont_gap_ms[0], gt.cont_gap_n[0]);
        }
        if (gt.last_ns) {
            char line[1400]; int n = snprintf(line, sizeof line, "victory_metal: render pass times (5 s; ms/passes) by loaded attachments x area, each by draw commands:");
            for (int l = 0; l < RG_CLASSES; l++) {
                u64 any = 0;
                for (int d = 0; d < DC_CLASSES; d++) any += gt.pl_n[l][d];
                if (!any) continue;
                n += snprintf(line + n, sizeof line - n, " %s:", rg_class_name[l]);
                for (int d = 0; d < DC_CLASSES; d++)
                    if (gt.pl_n[l][d]) n += snprintf(line + n, sizeof line - n, " %s %.0f/%llu,", dc_class_name[d], gt.pl_ms[l][d], gt.pl_n[l][d]);
                line[n - 1] = ';';
            }
            n += snprintf(line + n, sizeof line - n, " by stored attachments x area:");
            for (int c = 0; c < RG_CLASSES; c++)
                if (gt.ps_n[c]) n += snprintf(line + n, sizeof line - n, " %s %.0f/%llu;", rg_class_name[c], gt.ps_ms[c], gt.ps_n[c]);
            fprintf(stderr, "%s\n", line);
        }
        memset(gt.pl_ms, 0, sizeof gt.pl_ms); memset(gt.pl_n, 0, sizeof gt.pl_n);
        memset(gt.ps_ms, 0, sizeof gt.ps_ms); memset(gt.ps_n, 0, sizeof gt.ps_n);
        memset(gt.cont_ms, 0, sizeof gt.cont_ms); memset(gt.cont_gap_ms, 0, sizeof gt.cont_gap_ms);
        memset(gt.cont_n, 0, sizeof gt.cont_n); memset(gt.cont_draws, 0, sizeof gt.cont_draws); memset(gt.cont_gap_n, 0, sizeof gt.cont_gap_n);
        memset(gt.sz, 0, sizeof gt.sz);
        memset(gt.ms, 0, sizeof gt.ms); memset(gt.enc, 0, sizeof gt.enc); memset(gt.calls, 0, sizeof gt.calls);
        memset(gt.top_ms, 0, sizeof gt.top_ms); gt.submits = 0; gt.last_ns = now;
        memset(gt.gap_ms, 0, sizeof gt.gap_ms); memset(gt.gap_n, 0, sizeof gt.gap_n);
        memset(gt.cause_ms, 0, sizeof gt.cause_ms); memset(gt.cause_n, 0, sizeof gt.cause_n); memset(gt.beside_ms, 0, sizeof gt.beside_ms);
        gt.gap_none = 0; gt.gap_unsampled = 0; gt.gap_wild = 0; gt.max_n = 0; gt.full_cbs = 0; gt.untimed = 0;
        memset(gt.rg_prev_ms, 0, sizeof gt.rg_prev_ms); memset(gt.rg_prev_n, 0, sizeof gt.rg_prev_n);
        memset(gt.rg_load_ms, 0, sizeof gt.rg_load_ms); memset(gt.rg_load_n, 0, sizeof gt.rg_load_n);
        memset(gt.rg_rr_ms, 0, sizeof gt.rg_rr_ms); memset(gt.rg_rr_n, 0, sizeof gt.rg_rr_n);
        memset(gt.rg_prep_ms, 0, sizeof gt.rg_prep_ms); memset(gt.rg_prep_n, 0, sizeof gt.rg_prep_n);
        memset(gt.rg_first_ms, 0, sizeof gt.rg_first_ms); memset(gt.rg_first_n, 0, sizeof gt.rg_first_n);
        memset(gt.rg_mf_ms, 0, sizeof gt.rg_mf_ms); memset(gt.rg_mf_n, 0, sizeof gt.rg_mf_n);
    }
    os_unfair_lock_unlock(&gt_lock);
    atomic_fetch_add(&gt_own_ns[1], now_ns() - own0);
}

// VICTORY_METAL_MESH_PULL: every 5 s, from a completed handler: what the GPU counted in the ring's header since the
// last line (read as it stands), what the encoding counted, and with VICTORY_METAL_GPU_TIMES the GPU time of the
// kernels' encoders and of the passes with pulled draws.
static void pull_say(void)
{
    u64 now = now_ns(), last = atomic_load(&pull_said_ns);
    if (now - last < 5000000000ull || !atomic_compare_exchange_strong(&pull_said_ns, &last, now)) return;
    if (!last || !pull_head_buf) { atomic_store(&ab_gpu_ns, 0); return; } // the first window starts here
    uint32_t cur[PH_WORDS], d[PH_WORDS];
    memcpy(cur, pull_head_buf.contents, sizeof cur);
    // VICTORY_METAL_PASS_HOIST: the largest pass of the drive so far (a group's place counts as one pass).
    if (cur[PH_PASS_MOST] > atomic_load(&ph_pass_max)) atomic_store(&ph_pass_max, cur[PH_PASS_MOST]);
    const u64 ph_window = atomic_exchange(&ph_window_groups, 0);
    os_unfair_lock_lock(&pull_lock);
    // (The most a pass took is the GPU's running maximum: taken and started again here.)
    ((uint32_t *)pull_head_buf.contents)[PH_PASS_MOST] = 0;
    for (int i = 0; i < PH_WORDS; i++) { d[i] = cur[i] - pull_seen[i]; pull_seen[i] = i == PH_PASS_MOST ? 0 : cur[i]; }
    double kms = pull_kernel_ms, pms = pull_pass_ms, vms = pull_pass_vms, fms = pull_pass_fms;
    u64 kn = pull_kernel_n, pn = pull_pass_n;
    pull_kernel_ms = pull_pass_ms = pull_pass_vms = pull_pass_fms = 0;
    pull_kernel_n = pull_pass_n = 0;
    os_unfair_lock_unlock(&pull_lock);
    u64 presents = atomic_exchange(&pull_presents, 0);
    // VICTORY_METAL_PASS_HOIST: an overflow in a window with groups turns it off for the rest of the run.
    if (d[PH_OVERFLOWS] && ph_window) {
        atomic_fetch_add(&ph_overflowed, d[PH_OVERFLOWS]);
        if (!atomic_exchange(&ph_off, 1))
            fprintf(stderr, "victory_metal: VICTORY_METAL_PASS_HOIST: off for the rest of the run (this run does not count): %u overflows "
                    "of the ring in the 5 s before present %llu, with %llu groups; the largest pass %.1f MiB, the ring %llu MiB\n",
                    d[PH_OVERFLOWS], (unsigned long long)sp_no, ph_window, (double)atomic_load(&ph_pass_max) / 1048576.0,
                    PULL_RING_BYTES >> 20);
    }
    double mib = (double)d[PH_UNITS] * 64.0 / 1048576.0;
    char line[2800];
    int n = snprintf(line, sizeof line, "victory_metal: mesh pull (5 s, %llu presents): pull draws %u, groups %u, overflows %u (draws left out: "
                     "their pass past the room of the %llu MiB scratch ring), draws with no group %u (and %llu direct ones left out when encoding); "
                     "scratch taken %.0f MiB (%.1f MiB a present), max MiB a pass %.1f, ring wraps %u; encoded: draw commands %llu in "
                     "%llu passes, %llu kernel encoders (%llu waited for an earlier pass's vertex stage; %llu compute pipelines set), "
                     "draws left out for want of the ring, argument or scratch room %llu",
                     presents, d[PH_DRAWS], d[PH_GROUPS], d[PH_OVERFLOWS], PULL_RING_BYTES >> 20, d[PH_EMPTY], atomic_exchange(&pull_none, 0), mib,
                     presents ? mib / (double)presents : 0.0, (double)cur[PH_PASS_MOST] / 1048576.0, d[PH_WRAPS],
                     atomic_exchange(&pull_cmds, 0), atomic_exchange(&pull_passes, 0), atomic_exchange(&pull_encs, 0),
                     atomic_exchange(&pull_waits, 0), atomic_exchange(&pull_psets, 0), atomic_exchange(&pull_unplaced, 0));
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (gt_enabled())
        n += snprintf(line + n, sizeof line - n, "; gpu: kernels %.1f ms in %llu encoders, passes with pull draws %.1f ms in %llu (vertex stage %.1f "
                      "ms, fragment stage %.1f ms)", kms, kn, pms, pn, vms, fms);
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    n += ph_text(line + n, sizeof line - n);
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (n00_count() && n < (int)sizeof line - 1)
        n += snprintf(line + n, sizeof line - n, "; VICTORY_METAL_N00_COUNT: draws of no group with x above 0 and y or z 0 %u "
                      "(%.1f a present), their x %u (%.1f a present)", d[PH_N00], presents ? (double)d[PH_N00] / (double)presents : 0.0,
                      d[PH_N00_X], presents ? (double)d[PH_N00_X] / (double)presents : 0.0);
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (pull_cull() == 2)
        n += snprintf(line + n, sizeof line - n, "; VICTORY_METAL_PULL_CULL=count: triangles looked at %u (%.0f a present), left out as "
                      "outside the clip volume %u (%.1f%%), as facing away %u (%.1f%%)", d[PH_CULL_SEEN],
                      presents ? (double)d[PH_CULL_SEEN] / (double)presents : 0.0, d[PH_CULL_OUTSIDE],
                      d[PH_CULL_SEEN] ? 100.0 * d[PH_CULL_OUTSIDE] / d[PH_CULL_SEEN] : 0.0, d[PH_CULL_BACK],
                      d[PH_CULL_SEEN] ? 100.0 * d[PH_CULL_BACK] / d[PH_CULL_SEEN] : 0.0);
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (atomic_load(&skip_n))
        n += snprintf(line + n, sizeof line - n, "; dispatches left out (VICTORY_METAL_SKIP_DISPATCH) %llu", atomic_exchange(&skip_done, 0));
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (atomic_load(&bf_n)) {
        const u64 not_sent = atomic_exchange(&bf_skipped, 0);
        n += snprintf(line + n, sizeof line - n, "; VICTORY_METAL_BARRIER_FREE: the title's barriers not sent %llu (%.1f a present), clamp batches "
                      "gathered through one %llu, the longest run of dispatches with one not sent %llu (an indirect one's records each)", not_sent,
                      presents ? (double)not_sent / (double)presents : 0.0, atomic_exchange(&bf_joined, 0), atomic_exchange(&bf_longest, 0));
        if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
        if (bf_check())
            n += snprintf(line + n, sizeof line - n, ", records clamped again %llu, arguments changed %llu (or cut for the budget the first time)",
                          atomic_exchange(&bf_checked, 0), atomic_exchange(&bf_changed, 0));
    }
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (pull_in_title()) n += snprintf(line + n, sizeof line - n, "; kernels in the title's encoder (VICTORY_METAL_PULL_IN_TITLE=1) %llu passes", atomic_exchange(&pull_titled, 0));
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (pull_one_enc()) n += snprintf(line + n, sizeof line - n, "; kernels in their prep's encoder (VICTORY_METAL_PULL_ONE_ENC=1) %llu passes",
                                      atomic_exchange(&pull_one, 0));
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    {
        const u64 by_mesh = atomic_exchange(&rect_n[0], 0), by_vertex = atomic_exchange(&rect_n[1], 0);
        if (by_mesh || by_vertex) n += snprintf(line + n, sizeof line - n, "; indirect rectangle lists by geometry %llu, by vertex program (VICTORY_METAL_RECT_VERTEX=1) %llu", by_mesh, by_vertex);
    }
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (light_every()) n += snprintf(line + n, sizeof line - n, "; light estimates gathered (VICTORY_METAL_LIGHT_EVERY=2) %llu, left out %llu",
                                     atomic_exchange(&light_n[0], 0), atomic_exchange(&light_n[1], 0));
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (copy_pipeline()) n += snprintf(line + n, sizeof line - n, "; copies in compute encoders (VICTORY_METAL_COPIES_IN_COMPUTE=1) %llu in %llu runs",
                                       atomic_exchange(&copies_made, 0), atomic_exchange(&copy_runs, 0));
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (tile16_max()) {
        const u64 t16 = atomic_exchange(&tile16_passes, 0);
        n += snprintf(line + n, sizeof line - n, "; VICTORY_METAL_TILE16 %llu: passes with 16x16 tiles %llu (%.0f a present)",
                      tile16_max(), t16, presents ? (double)t16 / (double)presents : 0.0);
    }
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (pull_merge_on()) {
        u64 pm[PM_COUNTERS];
        for (int q = 0; q < PM_COUNTERS; q++) pm[q] = atomic_exchange(&pull_merge_n[q], 0);
        n += snprintf(line + n, sizeof line - n, "; VICTORY_METAL_PULL_MERGE: dispatches %llu (%.0f a present), runs %llu of %llu draws; runs "
                      "ended by: another pipeline %llu, heaps %llu, arguments %llu, %d draws %llu; no merged form %llu, no scratch room %llu",
                      pm[PM_KERNELS], presents ? (double)pm[PM_KERNELS] / (double)presents : 0.0, pm[PM_RUNS], pm[PM_DRAWS],
                      pm[PM_PIPELINE], pm[PM_HEAPS], pm[PM_ARGS], PULL_RUN_MAX, pm[PM_SPLIT], pm[PM_NO_FORM], pm[PM_NO_ROOM]);
    }
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    if (ab_name() && !ab_clearpass() && !ab_by_frames()) {
        // VICTORY_METAL_AB: this window's half, then the other.
        const int b = atomic_load(&ab_b);
        n += snprintf(line + n, sizeof line - n, "; window gpu %.1f ms", (double)atomic_exchange(&ab_gpu_ns, 0) * 1e-6);
        if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
        char frames[120];
        cp_frame_text(frames, sizeof frames, 2);
        n += snprintf(line + n, sizeof line - n, ";%s of the window", frames);
        if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
        n += snprintf(line + n, sizeof line - n, "; VICTORY_METAL_AB %s: ab %s", ab_name(), b ? "B" : "A");
        atomic_store(&ab_b, !b);
    }
    if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
    // The runs ended in the window (one still open is counted when it ends).
    n += snprintf(line + n, sizeof line - n, "; runs of pulled passes in a command buffer with no compute or copy of the title's between, by length (runs/passes):");
    for (int b = 0; b < PR_BUCKETS; b++) {
        if (n > (int)sizeof line - 1) n = (int)sizeof line - 1;
        n += snprintf(line + n, sizeof line - n, " %s %llu/%llu%s", pr_name[b], atomic_exchange(&pull_run_hist[b], 0),
                      atomic_exchange(&pull_run_passes[b], 0), b + 1 < PR_BUCKETS ? "," : "");
    }
    fprintf(stderr, "%s\n", line);
}
static void release_held(void);
static NTSTATUS submit(void *p)
{
    fast_cores();
    release_held();
    struct submit_args *a = p;
    // (`gap_note`: when what this command buffer holds was begun, handed on, taken to be encoded and committed.)
    const double sent_encoded = tl_now();
    const double sent_queued = a->queued_ago ? sent_encoded - (double)a->queued_ago * 1e-9 : 0;
    const double sent_prepared = a->prepared_ago ? sent_encoded - (double)a->prepared_ago * 1e-9 : 0;
    // (VICTORY_HOLE_LISTS=1; one load without it. `hl_passes`: whether a pass was begun in this command buffer.)
    int hl_passes = 0;
    struct hl_sent sent_hl = hl_on() ? hl_of(a->hole, sent_encoded, sent_queued, a->words) : (struct hl_sent){0};
    @autoreleasepool {
        const u64 *w = (const u64 *)(uintptr_t)a->stream;
        // Encoded and committed under the submit lock, in one piece: fence
        // waits are ordered as encoded (see `present`).
        pthread_mutex_lock(&submit_lock);
        recover_queue_locked();
        // VICTORY_METAL_ERROR_DETAIL=1: the same buffer (no retained references) with its encoders' execution status
        // kept for `report_error`; `ed_n` numbers its encoders in the order they are opened.
        const int ed = error_detail();
        unsigned ed_n = 0;
        // VICTORY_METAL_LABELS=1: whether the open compute encoder has had its label ("e <fnv>", `LAB_POST`).
        const int labs = metal_labels();
        int enc_named = 0;
        id<MTLCommandBuffer> commands;
        if (ed) {
            MTLCommandBufferDescriptor *cbd = [MTLCommandBufferDescriptor new];
            cbd.retainedReferences = NO;
            cbd.errorOptions = MTLCommandBufferErrorOptionEncoderExecutionStatus;
            commands = [queue commandBufferWithDescriptor:cbd];
        } else {
            commands = [queue commandBufferWithUnretainedReferences];
        }
        id<MTLCounterSampleBuffer> gt_sb = nil;
        int gt_q = 4; // samples an encoder in `gt_sb` (GT_AT)
        struct gt_rec gt_rec[GT_MAX];
        // VICTORY_METAL_NOBOUNDS: whether this command buffer's dispatches of the listed programs run without bounds
        // checks; with VICTORY_METAL_AB=bounds also its half (1 A, 2 B; else 0), read here once for both.
        // (And so for the second pipelines of VICTORY_METAL_AB=rcp and =loops.)
        // `ab_now`: this command buffer's half; AB_ON(name): whether switch `name` works in it (`ab_for`).
        const int ab_now = atomic_load(&ab_b) != 0;
        #define AB_ON(name_) (!ab_name() || strcmp(ab_name(), (name_)) != 0 || ab_now)
        // VICTORY_METAL_AB2: whether its switch works in this command buffer (always without it), and the pair of halves
        // the buffer counts to (0 to 3: this switch's half, then VICTORY_METAL_AB's; 4 a turn's first frames, 5 a circle's; -1 none).
        const int ab2_now = !ab2_on() || atomic_load(&ab2_b);
        const int ap_of = !ab2_on() ? -1 : atomic_load(&ab2_in) < AB2_SKIP ? (atomic_load(&ab2_b) || (ab_by_frames() && ab_now) ? 4 : 5) : (atomic_load(&ab2_b) != 0) << 1 | (ab_by_frames() && ab_now);
        // VICTORY_METAL_SKIP_DISPATCH: whether this command buffer leaves its programs' dispatches out.
        const int skip_now = atomic_load(&skip_n) && AB_ON("skip");
        const u64 sp_at = sp_no; // (the frame this command buffer is submitted in: "slow present")
        // VICTORY_METAL_BARRIER_FREE: whether this command buffer leaves its groups' barriers out.
        const int bf_now = atomic_load(&bf_n) && AB_ON("barrier_free");
        #define SKIPPED(pipe_) (skip_now && skip_has(pipe_))
        const int nb_b = AB_ON("bounds"), nb_second = ab_now ? 1 << NB_RCP | 1 << NB_LOOPS | 1 << NB_NOFENCE | 1 << NB_SLOTS | 1 << NB_ALL | 1 << NB_SLOTS_ALL : 0;
        const int nb_on = atomic_load(&nb_n) ? (nb_b ? 1 << NB_BOUNDS : 0) | nb_second : 0;
        const int nb_named = ab_name() && (strcmp(ab_name(), "bounds") == 0 || strcmp(ab_name(), "rcp") == 0 || strcmp(ab_name(), "loops") == 0
                                           || strcmp(ab_name(), "nofence") == 0 || strcmp(ab_name(), "slots") == 0 || strcmp(ab_name(), "slots_all") == 0 || strcmp(ab_name(), "bounds_all") == 0);
        const int nb_half = nb_named ? 1 + ab_now : 0;
        // VICTORY_METAL_AB=clearpass: the halves of its passes (1 A, 2 B, 3 both); by frames (`ab_by_frames`), its own.
        int cp_of = ab_by_frames() ? 1 + ab_now : 0;
        int gt_n = 0, gt_untimed = 0;
        struct gt_rec *gt_cur = NULL;
        if (gt_enabled()) {
            const u64 own0 = now_ns();
            MTLCounterSampleBufferDescriptor *sd = [MTLCounterSampleBufferDescriptor new];
            sd.counterSet = gt_set;
            sd.storageMode = MTLStorageModeShared;
            sd.sampleCount = (NSUInteger)GT_AT(GT_MAX);
            gt_sb = [device newCounterSampleBufferWithDescriptor:sd error:nil];
            if (!gt_sb) {
                // No buffer of four samples an encoder now: this command buffer's takes two.
                static _Atomic int told;
                if (!atomic_exchange(&told, 1))
                    fprintf(stderr, "victory_metal: GPU timestamps: no sample buffer of %d samples for a command buffer; two an encoder there, "
                            "its render pass stages not split (counted in the \"render pass stages\" line)\n", 4 * GT_MAX);
                gt_q = 2;
                sd.sampleCount = (NSUInteger)GT_AT(GT_MAX);
                gt_sb = [device newCounterSampleBufferWithDescriptor:sd error:nil];
            }
            atomic_fetch_add(&gt_own_ns[0], now_ns() - own0);
            if (gt_sb) atomic_fetch_add(&gt_own_buffers, 1);
        }
        id<MTLComputeCommandEncoder> compute = nil;
        id<MTLBlitCommandEncoder> blit = nil;
        id<MTLRenderCommandEncoder> render = nil;
        u64 cur_cpipe = 0, cur_ch0 = 0, cur_ch1 = 0;
        int cur_ctlab = 0, cur_rtlab[4] = {0, 0, 0, 0};
        u64 cur_rpipe = 0, cur_rdstate = ~0ull, cur_rh[4][2] = {{0}};
        // VICTORY_METAL_NOBOUNDS_PS: the pipeline set for `cur_rpipe` (its second where this command buffer swaps it),
        // and whether it does.
        u64 cur_rrun = 0;
        const int rb_now = atomic_load(&rb_n) && AB_ON("bounds_ps");
        u64 cur_raster[7] = {0}, cur_blend[2] = {0}, cur_sref[2] = {0};
        int cur_has_raster = 0, cur_has_blend = 0, cur_has_sref = 0;
        int compute_dirty = 0, render_dirty = 0, rect_expanded_next = 0;
        int compute_conc = 0, want_conc = 0;
        // VICTORY_METAL_RR_FRAG_WAIT (`rr_frag_level`): the last encoder ended (0 none, 1 compute, 2 blit, 3 render)
        // and whether a barrier came since the last render pass began; a pass right after a pass, with no barrier
        // since the one before began (level 1) or with (2), waits for the fence only before its fragment stage, so its
        // vertex/object/mesh work overlaps. Level 3: `prep_gonly` whether the open compute encoder is a pass prep
        // encoder opened right after a render pass (it waits and updates `gfence` only), `after_gonly` whether the
        // last encoder ended was one (the pass after it waits for `gfence` before its geometry, `fence` before its
        // fragment stage); `g3` whether compute and blit encoders update `gfence` too.
        const int rr_frag_wait = rr_frag_level(), g3 = rr_frag_wait >= 3;
        int prep_gonly = 0, after_gonly = 0;
        int compute_opened = ENC_TITLE; // why the open compute encoder was opened (ENC_*)
        int pull_pass = 0; // VICTORY_METAL_MESH_PULL: the open render pass has pulled draws (END_RENDER updates `pfence`)
        int pull_slot = 0; // and which of the two fences is that pass's (set with its kernels' encoder)
        // A command buffer that is not committed (a bad stream) leaves these as it found them.
        const u64 pull_seq_0 = pull_seq;
        const int pfence_armed_0[2] = { pfence_armed[0], pfence_armed[1] };
        // (Log only: a run of pulled passes ends with its command buffer.)
        pull_run_broken = 1;
        int last_enc = 0, bar_since_render = 1;
        int compute_cause = ENC_TITLE; // why the next COMPUTE would open an encoder (ENC_*)
        int sw_chain = 0; // VICTORY_METAL_SPLIT_FNV: the place of the next compute encoder in a chain, 0 in none
        u64 sw_root = 0;  // and the listed pipeline that began that chain (each place's `gt_rec.root`)
        // Serial compute encoders match D3DMetal (`[commands computeCommandEncoder]`)
        // and prevent races when a title dispatches back-to-back compute passes
        // on the same UAV without an intervening UAV barrier.
        // `VICTORY_METAL_SERIAL_COMPUTE=0` opts back into concurrent dispatch.
        static int serial_compute = -1;
        if (serial_compute < 0) {
            const char *v = getenv("VICTORY_METAL_SERIAL_COMPUTE");
            serial_compute = (!v || strcmp(v, "0") != 0);
            // Three switches act on serial encoders only (`serial_compute &&` at each of them below): with
            // VICTORY_METAL_SERIAL_COMPUTE=0 they change nothing, which is said once, with the ones this run sets
            // (tools/macos/forjavi-play.sh sets all three in its recommended profile).
            if (!serial_compute) {
                const char *pipes = getenv("VICTORY_METAL_CONCURRENT_PIPES"), *run = getenv("VICTORY_METAL_CONCURRENT_RUN");
                const char *no_bar = getenv("VICTORY_METAL_SERIAL_NO_BARRIER");
                const int pipes_set = pipes && pipes[0], run_set = run && atoi(run) > 0, no_bar_set = no_bar && strcmp(no_bar, "0") != 0;
                fprintf(stderr, "victory_metal: WARNING: VICTORY_METAL_SERIAL_COMPUTE=0: every compute encoder dispatches concurrently and "
                        "every barrier the title asks for inside one is sent. Switches that act on serial encoders only do nothing in "
                        "this run: VICTORY_METAL_CONCURRENT_PIPES (%s), VICTORY_METAL_CONCURRENT_RUN (%s), "
                        "VICTORY_METAL_SERIAL_NO_BARRIER (%s)\n",
                        pipes_set ? "set: its pipelines get no encoder of their own" : "not set",
                        run_set ? "set: no run of dispatches is told apart" : "not set",
                        no_bar_set ? "set: no barrier is left out" : "not set");
            }
        }
        static id<MTLDepthStencilState> default_depth = nil;
        if (!default_depth) {
            MTLDepthStencilDescriptor *dd = [MTLDepthStencilDescriptor new];
            dd.depthCompareFunction = MTLCompareFunctionAlways;
            dd.depthWriteEnabled = NO;
            default_depth = [device newDepthStencilStateWithDescriptor:dd];
        }
        u64 pass_w = 0, pass_h = 0;
        // VICTORY_METAL_ERROR_DETAIL=1: a compute encoder's label names why it was opened; ED_POST leaves a signpost
        // for a pipeline an encoder sets (a compute pipeline's FNV when it is known, as VICTORY_METAL_GPU_TIMES logs it).
        static const char *const ED_CAUSE[ENC_CAUSES] = { "title", "pass prep", "indirect split", "depth sync", "clear uav", "mesh pull" };
#define ED_POST(enc, what, handle) do { if (ed) { u64 ed_f = pf_find(handle); \
            [(enc) insertDebugSignpost:ed_f ? [NSString stringWithFormat:@"%s %#llx fnv %016llx", (what), (unsigned long long)(handle), (unsigned long long)ed_f] \
                                            : [NSString stringWithFormat:@"%s %#llx", (what), (unsigned long long)(handle)]]; } } while (0)
#define LAB_POST(handle) do { if (labs && !enc_named && compute) { u64 lab_f = pf_find(handle); \
            if (lab_f) { compute.label = [NSString stringWithFormat:@"e %016llx", (unsigned long long)lab_f]; enc_named = 1; } } } while (0)
#define RESET_COMPUTE_CACHE() do { cur_cpipe = 0; cur_ch0 = 0; cur_ch1 = 0; cur_ctlab = 0; } while (0)
#define RESET_RENDER_CACHE() do { cur_rpipe = 0; cur_rdstate = ~0ull; memset(cur_rh, 0, sizeof(cur_rh)); memset(cur_rtlab, 0, sizeof(cur_rtlab)); cur_has_raster = 0; cur_has_blend = 0; cur_has_sref = 0; } while (0)
#define END_COMPUTE if (compute) { last_enc = 1; if (gt_cur && gt_cur->kind == 0 && gt_cur->chain) gt_cur->root = sw_root; \
            if (prep_gonly) { [compute updateFence:gfence]; after_gonly = 1; } \
            else { [compute updateFence:fence]; if (g3) [compute updateFence:gfence]; after_gonly = 0; } \
            prep_gonly = 0; [compute endEncoding]; compute = nil; compute_dirty = 0; compute_conc = 0; RESET_COMPUTE_CACHE(); br_end_encoder(); BF_SENT(); }
#define END_BLIT if (blit) { last_enc = 2; after_gonly = 0; [blit updateFence:fence]; if (g3) [blit updateFence:gfence]; [blit endEncoding]; blit = nil; }
#define END_RENDER if (render) { last_enc = 3; after_gonly = 0; if (pull_pass) { [render updateFence:pfence[pull_slot] afterStages:MTLRenderStageVertex]; pfence_armed[pull_slot] = 1; pull_pass = 0; } [render updateFence:fence afterStages:ALL_RENDER]; [render endEncoding]; render = nil; render_dirty = 0; rect_expanded_next = 0; pass_w = 0; pass_h = 0; RESET_RENDER_CACHE(); }
#define COMPUTE if (compute && compute_conc != want_conc) { END_COMPUTE } \
        if (!compute) { END_BLIT END_RENDER compute_conc = want_conc; compute_opened = compute_cause; atomic_fetch_add(&enc_compute, 1); enc_named = 0; \
            atomic_fetch_add(&enc_cause[compute_cause], 1); \
            if (compute_cause != ENC_PASS_PREP && compute_cause != ENC_MESH_PULL) pull_run_broken = 1; \
            if (gt_sb && gt_n < GT_MAX) { \
                MTLComputePassDescriptor *cpd = [MTLComputePassDescriptor computePassDescriptor]; \
                cpd.dispatchType = (serial_compute && !want_conc) ? MTLDispatchTypeSerial : MTLDispatchTypeConcurrent; \
                cpd.sampleBufferAttachments[0].sampleBuffer = gt_sb; \
                cpd.sampleBufferAttachments[0].startOfEncoderSampleIndex = GT_AT(gt_n); \
                cpd.sampleBufferAttachments[0].endOfEncoderSampleIndex = GT_AT(gt_n) + 1; \
                compute = [commands computeCommandEncoderWithDescriptor:cpd]; \
                gt_cur = &gt_rec[gt_n++]; memset(gt_cur, 0, sizeof *gt_cur); gt_cur->cause = (uint32_t)compute_cause; \
            } else { \
                gt_cur = NULL; if (gt_sb) gt_untimed++; \
                compute = [commands computeCommandEncoderWithDispatchType:(serial_compute && !want_conc) ? MTLDispatchTypeSerial : MTLDispatchTypeConcurrent]; \
            } \
            if (ed) compute.label = [NSString stringWithFormat:@"compute %u (%s%s)", ed_n++, ED_CAUSE[compute_cause < ENC_CAUSES ? compute_cause : 0], want_conc ? ", concurrent" : ""]; \
            br_begin_encoder(last_enc == 1); \
            if (g3 && (compute_cause == ENC_PASS_PREP || compute_cause == ENC_MESH_PULL) && last_enc == 3) { prep_gonly = 1; [compute waitForFence:gfence]; } \
            else [compute waitForFence:fence]; } \
        /* (VICTORY_METAL_FENCE_DEPS=causes: work that is no title dispatch, in an encoder of the title's too: not let go.) */ \
        if ((compute_cause == ENC_CLEAR_UAV || compute_cause == ENC_DEPTH_SYNC) && gt_cur && gt_cur->kind == 0) fd_told(gt_cur, 0); \
        compute_cause = ENC_TITLE;
#define BLIT if (!blit) { END_COMPUTE END_RENDER atomic_fetch_add(&enc_blit, 1); sw_chain = 0; pull_run_broken = 1; \
            if (gt_sb && gt_n < GT_MAX) { \
                MTLBlitPassDescriptor *bpd = [MTLBlitPassDescriptor blitPassDescriptor]; \
                bpd.sampleBufferAttachments[0].sampleBuffer = gt_sb; \
                bpd.sampleBufferAttachments[0].startOfEncoderSampleIndex = GT_AT(gt_n); \
                bpd.sampleBufferAttachments[0].endOfEncoderSampleIndex = GT_AT(gt_n) + 1; \
                blit = [commands blitCommandEncoderWithDescriptor:bpd]; \
                gt_cur = &gt_rec[gt_n++]; memset(gt_cur, 0, sizeof *gt_cur); gt_cur->kind = 2; \
            } else { \
                gt_cur = NULL; if (gt_sb) gt_untimed++; \
                blit = [commands blitCommandEncoder]; \
            } \
            if (ed) blit.label = [NSString stringWithFormat:@"blit %u", ed_n++]; \
            [blit waitForFence:fence]; } \
        if (gt_cur && gt_cur->kind == 2) gt_cur->calls++;
        // Indirect commands + TLAB arguments: pre-size pooled scratch and TLAB
        // shared buffers in one pass so dispatches/draws use `setBufferOffset:`
        // instead of per-call `setBytes:`.
        const int bf_on_check = atomic_load(&bf_n) && bf_check();
        u64 indirect = 0, dmesh = 0, pargs = 0, scratch_bytes = 16, tlab_bytes = 0;
        u64 rect_expands = 0, rect_scratch_bytes = 0;
        for (u64 i = 0; i < a->words;) {
            u64 h = w[i], k = h & 0xffff, l = (h >> 16) & 0xffff;
            if (l == 0) break;
            if (k == K_DISPATCH && l == 12) {
                tlab_bytes += (w[i + 5] + 15) & ~15ull;
            } else if (k == K_ARGS && l == 6) {
                tlab_bytes += (w[i + 3] + 15) & ~15ull;
            } else if (k == K_INDIRECT && l == 17) {
                indirect++;
                u64 rec_bytes = w[i + 1] >= 4 ? 32 : 20;
                scratch_bytes += ((w[i + 5] * rec_bytes + 15) & ~15ull) + sizeof(struct clamp_job);
                // (VICTORY_METAL_BARRIER_FREE_CHECK: a dispatch's records and job once more, and a budget.)
                if (w[i + 1] == 2 && bf_on_check) scratch_bytes += ((w[i + 5] * rec_bytes + 15) & ~15ull) + sizeof(struct clamp_job) + 16;
                // A merged run's share per draw: its first group and arguments address, and the run's header,
                // grid end, merged arguments and job (a run has two draws or more).
                if (w[i + 1] == 3) scratch_bytes += 96;
                if (w[i + 1] == 2) tlab_bytes += (w[i + 13] + 15) & ~15ull;
            } else if (k == K_DRAW_MESH && l == 7) {
                // A merged run of direct draws: a draw's first group, and its share of the run's header and end.
                dmesh++;
                scratch_bytes += 64;
            } else if (k == K_MARGS && l == 10) {
                // The merged draw's arguments and the restored ones after it; its table rows.
                tlab_bytes += 2 * ((w[i + 3] + 15) & ~15ull);
                scratch_bytes += 4 * w[i + 7] + 16;
            } else if (k == K_PARGS && l == 17) {
                // A pulled draw's arguments; its record, groups and indexed draw (64 bytes) and its prep job.
                pargs++;
                tlab_bytes += (w[i + 2] + 15) & ~15ull;
                scratch_bytes += 112;
                // VICTORY_METAL_PULL_MERGE: its share of a run: its first group and user data, and (a run has two
                // draws or more) the run's header, grid end, merged groups and job.
                if (pull_merge_on()) scratch_bytes += 128 + 4 * w[i + 14];
            } else if (k == K_EXPAND_RECTS_INDIRECT && l >= 9) {
                rect_expands++;
                u64 out_b = w[i + 5] * 6ull * (w[i + 4] & 0xffffffffu);
                rect_scratch_bytes += (out_b + 15) & ~15ull;
            }
            i += l;
        }
        id<MTLBuffer> rect_scratch = rect_scratch_bytes > 0 ? rect_expand_scratch_buf(rect_scratch_bytes) : nil;
        u64 *rect_offs = rect_expands ? calloc(rect_expands, sizeof(u64)) : NULL;
        u64 rect_scratch_used = 0, rect_seen = 0, rect_prepped = 0;
        static u64 scratch_serial[32];
        static __strong id<MTLBuffer> scratch_buf[32];
        static _Atomic int scratch_held[32]; // VICTORY_METAL_PULL_REPEATS: command buffers whose records there are still to be read
        id<MTLBuffer> scratch = nil;
        int scratch_slot = -1;
        u64 *clamped_at = NULL, scratch_used = 16, indirect_seen = 0, dmesh_seen = 0;
        int32_t *dm_role = NULL; // per direct mesh draw: 0 not merged, r + 1 the head of merged run r, -1 a merged draw after it
        // VICTORY_METAL_MESH_PULL: the command buffer's pulled draws, and per indirect and per direct mesh draw
        // 0 (not pulled) or its place there + 1; whether the open pass has the ring's address as its vertex stage's
        // arguments; whether a K_PARGS came since the last mesh draw. (A direct draw of no group has place -1:
        // nothing to run or draw.)
        struct pull_draw *pull_draws = NULL;
        int32_t *pull_ind = NULL, *pull_dir = NULL;
        uint32_t *pull_next = NULL; // VICTORY_METAL_MESH_PULL_SORT: per pulled draw, the next one of its compute pipeline in its pass
        u64 pull_n = 0;
        const int pr_on = pull_repeats();
        struct pr_draw *pr_lines = NULL; // VICTORY_METAL_PULL_REPEATS: a line for each of `pull_draws`
        struct pr_args *pr_args = NULL; // =3, one frame in PR_EVERY: and its arguments
        int pull_vb = 0, pargs_pending = 0;
        // The mesh draws whose groups the GPU writes into the scratch (`mq_*`): where, and the threads of a group.
        const int mq_on = mesh_count_on();
        struct mq_job *mq = NULL;
        int mq_n = 0, mq_cap = 0;
#define MQ_ADD(at_off, what, thr) do { if (mq_on) { \
            if (mq_n == mq_cap) { int cap = mq_cap ? 2 * mq_cap : 256; struct mq_job *more = realloc(mq, (size_t)cap * sizeof *mq); if (more) { mq = more; mq_cap = cap; } } \
            if (mq_n < mq_cap) mq[mq_n++] = (struct mq_job){ (at_off), (uint32_t)(what), (uint32_t)(thr) }; } } while (0)
        // VICTORY_METAL_MESH_PULL: a pulled draw `pd` in the open pass, whose pipeline is its pull variant's: the
        // vertex stage's arguments are the ring's address (until a vertex pipeline's K_ARGS binds its own).
#define PULL_DRAW(pd) do { \
            if (!pull_vb) { \
                uint64_t ring_ = pull_ring_buf.gpuAddress; \
                [render setVertexBytes:&ring_ length:sizeof ring_ atIndex:2]; cur_rtlab[0] = 0; \
                [render useResource:pull_ring_buf usage:MTLResourceUsageRead stages:MTLRenderStageVertex]; \
                [render useResource:scratch usage:MTLResourceUsageRead stages:MTLRenderStageVertex]; \
                pull_vb = 1; \
            } \
            if (!pull_pass) { pull_pass = 1; atomic_fetch_add(&pull_passes, 1); } \
            [render drawIndexedPrimitives:MTLPrimitiveTypeTriangle indexType:MTLIndexTypeUInt32 indexBuffer:pull_ring_buf indexBufferOffset:0 \
                           indirectBuffer:scratch indirectBufferOffset:(pd)->out_off + 32]; \
            render_dirty = 1; atomic_fetch_add(&pull_cmds, 1); \
            if (gt_cur && gt_cur->kind == 1) gt_cur->pull++; \
        } while (0)
        // VICTORY_METAL_BARRIER_FREE: the group of the dispatch just encoded where nothing but barriers came since
        // (0: none, or the switch is off in this half); the dispatches since the last barrier sent, and whether one
        // was left out among them; with _CHECK, the second look owed after indirect dispatch `bfc_last` (jobs at
        // `bfc_jobs`, `bfc_n` of them, the budget's word at `bfc_budget`) and the records to compare, (first, second,
        // records) each.
        int bf_prev = 0, bf_run_free = 0;
        u64 bf_run = 0, bfc_last = ~0ull, bfc_jobs = 0, bfc_n = 0, bfc_budget = 0;
        u64 *bfc_pairs = NULL;
        int bfc_pairs_n = 0, bfc_pairs_cap = 0;
#define BF_SENT() do { if (bf_run_free && bf_run > atomic_load(&bf_longest)) atomic_store(&bf_longest, bf_run); bf_run = 0; bf_run_free = 0; } while (0)
        // (Every barrier sent in a compute encoder from here on ends that run too.)
#undef BR_BAR
#define BR_BAR(who_, ...) do { __VA_ARGS__; br_barrier(who_); BF_SENT(); } while (0)
        int bfc_pairs_ok = 0; // the pairs whose second look was encoded
        struct gq_job *gq = NULL; // VICTORY_METAL_SPLIT_FNV: indirect dispatches whose groups are read back
        int gq_n = 0, gq_cap = 0;
        int32_t *merge_role = NULL; // per indirect: 0 not merged, r + 1 the head of merged run r, -1 a merged draw after it
        struct merge_run *merge_runs = NULL;
        u64 merge_runs_n = 0, merge_runs_cap = 0;
        const u64 *last_args[4] = {NULL, NULL, NULL, NULL}; // the last K_ARGS operands by stage, to restore after a merged draw
        const int direct_runs = dmesh >= 2 && merge_draws_on();
        u64 done_serial = (indirect || direct_runs || tlab_bytes) ? event.signaledValue : 0;
        if (indirect || direct_runs || pargs) {
            int kept = 0; // VICTORY_METAL_PULL_REPEATS: one that would do has records still to be read
            for (int i = 0; i < 32; i++) {
                if (scratch_buf[i] && scratch_serial[i] <= done_serial && scratch_buf[i].length >= scratch_bytes) {
                    if (atomic_load(&scratch_held[i])) { kept = 1; continue; }
                    scratch = scratch_buf[i];
                    scratch_slot = i;
                    break;
                }
            }
            if (!scratch) {
                if (kept) atomic_fetch_add(&pr_kept, 1);
                u64 want = (scratch_bytes + 65535) & ~65535ull;
                scratch = lg_buffer(LG_SCRATCH, want, MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked);
                if (scratch) {
                    for (int i = 0; i < 32; i++) {
                        if (!scratch_buf[i] || scratch_serial[i] <= done_serial) {
                            lg_sub(LG_SCRATCH, scratch_buf[i]);
                            scratch_buf[i] = scratch;
                            scratch_slot = i;
                            break;
                        }
                    }
                    // No slot free: used by this submission alone and let go with it.
                    if (scratch_slot < 0) lg_sub(LG_SCRATCH, scratch);
                }
            }
            if (scratch) memset(scratch.contents, 0, 16);
            if (indirect) clamped_at = calloc(indirect, sizeof(u64));
            if (indirect && merge_draws_on()) merge_role = calloc(indirect, sizeof(int32_t));
            if (direct_runs && scratch) dm_role = calloc(dmesh, sizeof(int32_t));
            if (pargs && scratch && pull_ring()) {
                pull_draws = calloc(pargs, sizeof *pull_draws);
                if (pull_draws && pull_sort() && pargs < 0xffffffffull) pull_next = calloc(pargs, sizeof(uint32_t));
                if (pull_draws && pr_on) pr_lines = calloc(pargs, sizeof *pr_lines);
                if (pr_lines && pr_on == 3 && (atomic_load(&present_no) + 1) % PR_EVERY == 0) pr_args = calloc(pargs, sizeof *pr_args);
                if (pull_draws && indirect) pull_ind = calloc(indirect, sizeof(int32_t));
                if (pull_draws && dmesh) pull_dir = calloc(dmesh, sizeof(int32_t));
            }
        }
        static u64 tlab_serial[32];
        static __strong id<MTLBuffer> tlab_buf[32];
        id<MTLBuffer> tlab = nil;
        uint8_t *tlab_ptr = NULL;
        u64 tlab_cap = 0, tlab_used = 0;
        int tlab_slot = -1;
        if (tlab_bytes) {
            for (int i = 0; i < 32; i++) {
                if (tlab_buf[i] && tlab_serial[i] <= done_serial && tlab_buf[i].length >= tlab_bytes) {
                    tlab = tlab_buf[i];
                    tlab_slot = i;
                    break;
                }
            }
            if (!tlab) {
                u64 want = (tlab_bytes + 262143) & ~262143ull;
                if (want < 1048576) want = 1048576;
                tlab = lg_buffer(LG_SCRATCH, want, MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked);
                if (tlab) {
                    for (int i = 0; i < 32; i++) {
                        if (!tlab_buf[i] || tlab_serial[i] <= done_serial) {
                            lg_sub(LG_SCRATCH, tlab_buf[i]);
                            tlab_buf[i] = tlab;
                            tlab_slot = i;
                            break;
                        }
                    }
                    // No slot free: used by this submission alone and let go with it.
                    if (tlab_slot < 0) lg_sub(LG_SCRATCH, tlab);
                }
            }
            if (tlab) {
                tlab_ptr = (uint8_t *)tlab.contents;
                tlab_cap = tlab.length;
            }
        }
        u64 at = 0;
        int ok = 1;
        u64 cur_begin[52], prev_begin[52];
        int have_cur = 0, adj = 0;
        // VICTORY_METAL_MERGE_PASSES: its level; whether the K_END_PASS before left its pass open for the next
        // K_PASS to continue; whether the open encoder has a viewport, a scissor set.
        const int mp_level = merge_passes_level();
        int mp_next = 0, mp_vp = 0, mp_sc = 0;
        // VICTORY_METAL_PASS_HOIST: whether it acts in this command buffer, and the K_PASS word of the open group's
        // last pass (0, or behind `at`: none ahead), whose prep the group's first pass made.
        const int ph_level = pass_hoist_level();
        if (ph_level && !(mp_level && g3 && !merge_draws_on())) {
            static _Atomic int said;
            if (!atomic_exchange(&said, 1))
                fprintf(stderr, "victory_metal: VICTORY_METAL_PASS_HOIST does nothing: it needs VICTORY_METAL_MERGE_PASSES, "
                        "VICTORY_METAL_RR_FRAG_WAIT=3 and no VICTORY_MERGE_DRAWS\n");
        }
        const int ph_now = ph_level && mp_level && g3 && !merge_draws_on() && !atomic_load(&ph_off) && AB_ON("hoist");
        u64 ph_end = 0;
        // The open pass's run of direct mesh draws and its pipelines (`dm_*`, `pp_*`; past 64 different pipelines
        // every further one counts as new).
        int dmr_prev = 0, dmr_args_only = 0, dmr_len = 0, pp_n = 0, pp_sets_here = 0, pp_returns_here = 0;
        u64 dmr_pipe = 0, dmr_breaker = 0, pp_seen[64];
        // VICTORY_METAL_AMBIENT_OPT=depth: the operands of the ambient gather just encoded that kept its depth.
        const u64 *ambient_gathered = NULL;
        while (at < a->words) {
            u64 header = w[at];
            u64 kind = header & 0xffff, len = (header >> 16) & 0xffff;
            if (kind != K_BARRIER && kind != K_DISPATCH && kind != K_INDIRECT) bf_prev = 0;
            if (len == 0 || at + len > a->words) { ok = 0; break; }
            const u64 *o = w + at + 1;
            if (kind != K_PASS && kind != K_END_PASS) { if (adj && kind == K_BARRIER) atomic_fetch_add(&bp_bar, 1); adj = 0; }
            if (!bpx_open && kind != K_PASS && kind != K_END_PASS)
                bpx_between |= kind == K_BARRIER ? 1u
                             : kind == K_DISPATCH || kind == K_SYNC_DEPTH || kind == K_AMBIENT || kind == K_CLEAR_UAV || kind == K_UPSCALE
                               || kind == K_WIRE_RESOLVE
                               || (kind == K_INDIRECT && len == 17 && o[0] == 2) ? 2u
                             : kind == K_COPY || kind == K_FILL || kind == K_UPLOAD || kind == K_DOWNLOAD || kind == K_COPY_TEXTURE ? 4u : 8u;
            if (gt_cur && gt_cur->kind == 1 && render
                && (kind == K_DRAW || kind == K_DRAW_INDEXED || kind == K_DRAW_MESH || kind == K_DRAW_GEOMETRY))
                gt_cur->calls++;
            if (gt_sb && render) {
                // Direct mesh draws' runs and the pass's pipelines (`dm_*`, `pp_*`), before the command runs:
                // `cur_rpipe` is still the pipeline before a K_RENDER_PIPELINE here.
                if (kind == K_DRAW_MESH) {
                    atomic_fetch_add(&dm_draws, 1);
                    if (dmr_prev && dmr_args_only && dmr_pipe == cur_rpipe) dmr_len++;
                    else {
                        if (dmr_prev) {
                            atomic_fetch_add(&dm_break[dmr_breaker < 32 ? dmr_breaker : 31], 1);
                            if (dmr_pipe == cur_rpipe) atomic_fetch_add(&dm_same_pipe, 1);
                            if (dmr_len == 1) atomic_fetch_add(&dm_single, 1);
                        }
                        atomic_fetch_add(&dm_runs, 1);
                        dmr_len = 1;
                    }
                    dmr_prev = 1; dmr_args_only = 1; dmr_pipe = cur_rpipe; dmr_breaker = 0;
                } else if (kind != K_ARGS && kind != K_MARGS && kind != K_END_PASS && kind != K_PASS) {
                    if (dmr_args_only) dmr_breaker = kind;
                    dmr_args_only = 0;
                }
                if (kind == K_RENDER_PIPELINE && len == 3 && o[0] != cur_rpipe) {
                    int seen = 0;
                    for (int q = 0; q < pp_n; q++) if (pp_seen[q] == o[0]) { seen = 1; break; }
                    pp_sets_here++;
                    if (seen) pp_returns_here++;
                    else { if (pp_n < 64) pp_seen[pp_n] = o[0]; pp_n++; }
                }
                if (kind == K_END_PASS || kind == K_PASS) { // (a pass also ends where the next begins)
                    if (dmr_prev && dmr_len == 1) atomic_fetch_add(&dm_single, 1);
                    dmr_prev = 0; dmr_len = 0;
                    if (pp_n) {
                        atomic_fetch_add(&pp_passes, 1); atomic_fetch_add(&pp_sets, (u64)pp_sets_here);
                        atomic_fetch_add(&pp_distinct, (u64)pp_n); atomic_fetch_add(&pp_returns, (u64)pp_returns_here);
                        atomic_fetch_add(&pp_hist[pp_n == 1 ? 0 : pp_n < 4 ? 1 : pp_n < 8 ? 2 : pp_n < 16 ? 3 : 4], 1);
                        int z = -1;
                        for (int q = 0; q < PPZ; q++) if (pp_sz[q].passes && pp_sz[q].w == (uint32_t)pass_w && pp_sz[q].h == (uint32_t)pass_h) { z = q; break; }
                        if (z < 0) for (int q = 0; q < PPZ; q++) if (!pp_sz[q].passes) { z = q; pp_sz[q].w = (uint32_t)pass_w; pp_sz[q].h = (uint32_t)pass_h; break; }
                        if (z >= 0) { pp_sz[z].passes++; pp_sz[z].sets += (u64)pp_sets_here; pp_sz[z].distinct += (u64)pp_n; pp_sz[z].returns += (u64)pp_returns_here; }
                    }
                    pp_n = 0; pp_sets_here = 0; pp_returns_here = 0;
                }
            }
            if (gt_cur && gt_cur->kind == 1 && render) {
                // A draw command's kind, before it runs: indirect draws by kind (0 and 1 vertex, 3 mesh, 4 and 5
                // the geometry emulation; a merged run's head draws mesh, the draws after it nothing).
                int dk = DK_NONE;
                if (kind == K_DRAW || kind == K_DRAW_INDEXED) dk = DK_VERTEX;
                else if (kind == K_DRAW_MESH && pull_dir && dmesh_seen < dmesh && pull_dir[dmesh_seen] > 0) dk = DK_PULL;
                else if (kind == K_INDIRECT && len == 17 && pull_ind && indirect_seen < indirect && pull_ind[indirect_seen] > 0) dk = DK_PULL;
                else if (kind == K_DRAW_MESH && dm_role && dmesh_seen < dmesh && dm_role[dmesh_seen] < 0) dk = DK_NONE;
                else if (kind == K_DRAW_MESH || kind == K_DRAW_GEOMETRY) dk = DK_MESH;
                else if (kind == K_INDIRECT && len == 17 && o[0] != 2 && o[4]) {
                    int32_t role = merge_role && indirect_seen < indirect ? merge_role[indirect_seen] : 0;
                    dk = role < 0 ? DK_NONE : role > 0 || o[0] >= 3 ? DK_MESH_INDIRECT : DK_VERTEX_INDIRECT;
                }
                if (dk != DK_NONE) {
                    gt_cur->dcmds++;
                    if (gt_cur->first == DK_NONE) gt_cur->first = (uint32_t)dk;
                    if (dk == DK_VERTEX || dk == DK_VERTEX_INDIRECT || dk == DK_PULL) gt_cur->vtx = 1;
                    else if (!gt_cur->vtx) gt_cur->mesh_first++;
                }
            }
            if (pr_on) {
                // VICTORY_METAL_PULL_REPEATS: what may change the data of pulled draws after it.
                if (kind == K_DISPATCH ? !SKIPPED(o[0]) : kind == K_INDIRECT ? len == 17 && o[0] == 2 && o[4] && !SKIPPED(o[8])
                    : kind == K_SYNC_DEPTH || kind == K_AMBIENT || kind == K_UPSCALE || kind == K_WIRE_RESOLVE) pr_epoch[PR_COMPUTE]++;
                else if (kind == K_COPY || kind == K_COPY_TEXTURE || kind == K_DOWNLOAD) pr_epoch[PR_COPIES]++;
                else if (kind == K_FILL || kind == K_CLEAR_UAV) pr_epoch[PR_CLEARS]++;
                else if (kind == K_UPLOAD) pr_epoch[PR_UPLOADS]++;
            }
            switch (kind) {
            case K_INDIRECT: {
                if (len != 17) { ok = 0; break; }
                u64 k = indirect_seen++, records = o[4];
                if (!records) break;
                if (o[0] >= 4 || (o[0] == 0 && o[9] == 1)) atomic_fetch_add(&rect_n[o[0] == 0], 1);
                u64 off = ~0ull;
                // (Before any encoder is asked for. The clamp of indirect dispatches' groups is as it was, code and
                // order: a dispatch left out is only not among the jobs the two scans below gather for it, so that no
                // clamp is made for records nothing will fetch.)
                if (o[0] != 2 || SKIPPED(o[8])) bf_prev = 0;
                if (o[0] == 2 && SKIPPED(o[8])) { atomic_fetch_add(&skip_done, 1); break; }
                if (o[0] == 2) {
                    COMPUTE
                    bf_prev = bf_now ? bf_group(o[8]) : 0;
                    // VICTORY_METAL_INDIRECT_NO_CLAMP=1: straight from the title's records.
                    const int direct = indirect_direct(o);
                    if (direct) {
                        off = 0;
                    } else if (clamped_at && clamped_at[k]) {
                        off = clamped_at[k];
                    } else if (scratch && clamped_at) {
                        // Batch all consecutive kind-2 K_INDIRECTs up to the next barrier/non-compute command.
                        // (VICTORY_METAL_BARRIER_FREE: through a barrier that is not sent, `bf_free`; `sg` the group of
                        // the dispatch before it, `joined` whether any was passed, `last_k` the last job's dispatch.)
                        u64 n_jobs = 0, last_k = k;
                        int joined = 0;
                        for (u64 si = at, sk = k, sg = 0; si < a->words;) {
                            u64 sh = w[si], sl = (sh >> 16) & 0xffff, skind = sh & 0xffff;
                            if (sl == 0) break;
                            if (skind == K_INDIRECT && sl == 17 && w[si + 1] == 2) {
                                if (!clamped_at[sk] && w[si + 5] && w[si + 2] && !indirect_direct(w + si + 1) && !SKIPPED(w[si + 9])) { n_jobs++; last_k = sk; }
                                sg = bf_now && !SKIPPED(w[si + 9]) ? (u64)bf_group(w[si + 9]) : 0;
                                sk++;
                            } else if (skind == K_DISPATCH) {
                                sg = bf_now && sl == 12 && !SKIPPED(w[si + 1]) ? (u64)bf_group(w[si + 1]) : 0;
                            } else if (skind == K_BARRIER && sg && bf_free(w, a->words, si + sl, (int)sg)) {
                                joined = 1;
                            } else {
                                break;
                            }
                            si += sl;
                        }
                        if (n_jobs > 0) {
                            u64 jobs_off = scratch_used;
                            scratch_used += n_jobs * sizeof(struct clamp_job);
                            struct clamp_job *jobs = (struct clamp_job *)((uint8_t *)scratch.contents + jobs_off);
                            u64 ji = 0;
                            for (u64 si = at, sk = k, sg = 0; si < a->words && ji < n_jobs;) {
                                u64 sh = w[si], sl = (sh >> 16) & 0xffff, skind = sh & 0xffff;
                                if (sl == 0) break;
                                if (skind == K_INDIRECT && sl == 17 && w[si + 1] == 2) {
                                    const u64 *co = w + si + 1;
                                    if (!clamped_at[sk] && co[4] && co[1] && !indirect_direct(co) && !SKIPPED(co[8])) {
                                        u64 out_off = scratch_used;
                                        scratch_used += (co[4] * 20 + 15) & ~15ull;
                                        __unsafe_unretained id<MTLBuffer> inb = OBJ(co[1]);
                                        __unsafe_unretained id<MTLBuffer> cntb = co[5] ? OBJ(co[5]) : nil;
                                        jobs[ji++] = (struct clamp_job){
                                            .in_gpu = inb.gpuAddress + co[2],
                                            .count_gpu = cntb ? (cntb.gpuAddress + co[6]) : 0,
                                            .out_off = (uint32_t)out_off,
                                            .kind = 2,
                                            .stride = (uint32_t)co[3],
                                            .records = (uint32_t)co[4],
                                            .counted = co[5] != 0,
                                            .widest = (uint32_t)co[7],
                                            .vertices = 0,
                                            ._pad = 0,
                                        };
                                        clamped_at[sk] = out_off;
                                    }
                                    sg = bf_now && !SKIPPED(co[8]) ? (u64)bf_group(co[8]) : 0;
                                    sk++;
                                } else if (skind == K_DISPATCH) {
                                    sg = bf_now && sl == 12 && !SKIPPED(w[si + 1]) ? (u64)bf_group(w[si + 1]) : 0;
                                } else if (!(skind == K_BARRIER && sg && bf_free(w, a->words, si + sl, (int)sg))) {
                                    break;
                                }
                                si += sl;
                            }
                            if (joined) { atomic_fetch_add(&bf_joined, 1); atomic_fetch_add(&bf_all[1], 1); }
                            // VICTORY_METAL_BARRIER_FREE_CHECK: the same jobs once more, to other places, for a second
                            // look after the last of these dispatches (below).
                            if (joined && bf_check() && !bfc_n && scratch_used + ji * sizeof(struct clamp_job) + 16 <= scratch.length) {
                                bfc_budget = scratch_used; scratch_used += 16;
                                memset((uint8_t *)scratch.contents + bfc_budget, 0, 16);
                                bfc_jobs = scratch_used; scratch_used += ji * sizeof(struct clamp_job);
                                struct clamp_job *again = (struct clamp_job *)((uint8_t *)scratch.contents + bfc_jobs);
                                for (u64 q = 0; q < ji; q++) {
                                    const u64 bytes = ((u64)jobs[q].records * 20 + 15) & ~15ull;
                                    if (scratch_used + bytes > scratch.length) break;
                                    again[q] = jobs[q];
                                    again[q].out_off = (uint32_t)scratch_used;
                                    scratch_used += bytes;
                                    if (bfc_pairs_n == bfc_pairs_cap) {
                                        const int cap = bfc_pairs_cap ? 2 * bfc_pairs_cap : 64;
                                        u64 *more = realloc(bfc_pairs, (size_t)cap * 3 * sizeof *more);
                                        if (!more) break;
                                        bfc_pairs = more; bfc_pairs_cap = cap;
                                    }
                                    bfc_pairs[3 * bfc_pairs_n] = jobs[q].out_off; bfc_pairs[3 * bfc_pairs_n + 1] = again[q].out_off;
                                    bfc_pairs[3 * bfc_pairs_n + 2] = jobs[q].records;
                                    bfc_pairs_n++; bfc_n++;
                                }
                                bfc_last = last_k;
                            }
                            if (compute_dirty) {
                                BR_BAR(1, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                                compute_dirty = 0;
                                atomic_fetch_add(&ic_n[IC_BAR_BEFORE], 1);
                            }
                            dispatch_clamp_batch(compute, scratch, jobs_off, ji);
                            atomic_fetch_add(&ic_n[IC_RUNS], 1);
                            atomic_fetch_add(&ic_n[IC_JOBS], ji);
                            // End and restart the compute encoder so the indirect command
                            // processor waits on the MTLFence before reading clamped args
                            // from `scratch` (`MTLBarrierScopeBuffers` only orders shader
                            // buffer reads, not indirect dispatch fetches).
                            // VICTORY_METAL_CLAMP_NO_SPLIT=1 keeps the encoder and puts a buffer
                            // memory barrier there instead, a probe of whether the barrier orders
                            // the fetch too (metal::tests' clamped_indirect_dispatches_read_this_
                            // submits_records); the clamp's bindings are dropped from the cache.
                            static int no_split = -1;
                            if (no_split < 0) { const char *e = getenv("VICTORY_METAL_CLAMP_NO_SPLIT"); no_split = e && strcmp(e, "0") != 0; }
                            if (no_split) {
                                BR_BAR(1, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers]);
                                RESET_COMPUTE_CACHE();
                                atomic_fetch_add(&ic_n[IC_BAR_AFTER], 1);
                            } else {
                                atomic_fetch_add(&ic_n[IC_SPLITS], 1);
                                // In a chain, an encoder holding only this clamp is a place of its own.
                                if (sw_chain && gt_cur && gt_cur->kind == 0 && !gt_cur->calls && !gt_cur->ind && !gt_cur->chain) {
                                    gt_cur->chain = (uint32_t)sw_chain; gt_cur->how = 2;
                                    sw_chain = sw_chain < SW_MAX ? sw_chain + 1 : 0;
                                }
                                END_COMPUTE
                                compute_cause = ENC_INDIRECT_SPLIT;
                                COMPUTE
                            }
                        }
                        off = clamped_at[k] ? clamped_at[k] : ~0ull;
                    }
                    if (off == ~0ull) break;
                    // VICTORY_METAL_SPLIT_FNV: as for a dispatch (K_DISPATCH); ending the encoder here also orders
                    // the clamp before the indirect fetch, as the split does.
                    if (split_n && !sw_chain && gt_cur && gt_cur->kind == 0 && split_pipe(o[8])) {
                        sw_root = o[8];
                        if (gt_cur->calls || gt_cur->ind) {
                            gt_cur->chain = 1; gt_cur->how = 3;
                            END_COMPUTE
                            COMPUTE
                            sw_chain = 2;
                        } else sw_chain = 1;
                    }
                    if (gt_cur && gt_cur->kind == 0) {
                        fd_told(gt_cur, header);
                        if (!gt_cur->ipipe) gt_cur->ipipe = o[8];
                        if (gt_cur->lastp != o[8]) { gt_cur->pchg++; gt_cur->lastp = o[8]; }
                        if (sw_chain && !gt_cur->chain && !gt_cur->calls && !gt_cur->ind) {
                            gt_cur->chain = (uint32_t)sw_chain; gt_cur->how = 1; gt_cur->pipe = o[8];
                            gt_cur->tx = (uint32_t)o[13]; gt_cur->ty = (uint32_t)o[14]; gt_cur->tz = (uint32_t)o[15];
                        }
                        gt_cur->ind += (uint32_t)records;
                        if (split_n && scratch && !direct) {
                            if (gq_n == gq_cap) {
                                int cap = gq_cap ? 2 * gq_cap : 64;
                                struct gq_job *more = realloc(gq, (size_t)cap * sizeof *gq);
                                if (more) { gq = more; gq_cap = cap; }
                            }
                            if (gq_n < gq_cap) gq[gq_n++] = (struct gq_job){ (int)(gt_cur - gt_rec), (uint32_t)records, off };
                        }
                    }
                    const u64 run_ = nb_on ? nb_swap(o[8], nb_on) : o[8];
                    if (cur_cpipe != run_) { [compute setComputePipelineState:OBJ(run_)]; cur_cpipe = run_; ED_POST(compute, "indirect dispatch", o[8]); LAB_POST(o[8]); }
                    if (o[9] && cur_ch0 != o[9]) { [compute setBuffer:OBJ(o[9]) offset:0 atIndex:0]; cur_ch0 = o[9]; }
                    if (o[10] && cur_ch1 != o[10]) { [compute setBuffer:OBJ(o[10]) offset:0 atIndex:1]; cur_ch1 = o[10]; }
                    if (tlab_ptr && o[12] && tlab_used + o[12] <= tlab_cap) {
                        u64 toff = tlab_used;
                        memcpy(tlab_ptr + toff, (const void *)(uintptr_t)o[11], o[12]);
                        tlab_used += (o[12] + 15) & ~15ull;
                        if (!cur_ctlab) { [compute setBuffer:tlab offset:toff atIndex:2]; cur_ctlab = 1; }
                        else [compute setBufferOffset:toff atIndex:2];
                    } else {
                        [compute setBytes:(const void *)(uintptr_t)o[11] length:o[12] atIndex:2];
                        cur_ctlab = 0;
                    }
                    if (direct) {
                        // Each record's first three words are its groups, where the title wrote them.
                        __unsafe_unretained id<MTLBuffer> records_buffer = OBJ(o[1]);
                        for (u64 r = 0; r < records; r++)
                            [compute dispatchThreadgroupsWithIndirectBuffer:records_buffer indirectBufferOffset:o[2] + o[3] * r
                                                     threadsPerThreadgroup:MTLSizeMake(o[13], o[14], o[15])];
                        atomic_fetch_add(&ic_n[IC_DIRECT], 1);
                        atomic_fetch_add(&ic_n[IC_DIRECT_RECORDS], records);
                        for (u64 r = 0; r < records; r++) br_dispatch(o[8], 1);
                        bf_run += records;
                    } else {
                        for (u64 r = 0; r < records; r++)
                            [compute dispatchThreadgroupsWithIndirectBuffer:scratch indirectBufferOffset:off + 20 * r
                                                     threadsPerThreadgroup:MTLSizeMake(o[13], o[14], o[15])];
                        atomic_fetch_add(&ic_n[IC_CLAMPED], 1);
                        atomic_fetch_add(&ic_n[IC_CLAMPED_RECORDS], records);
                        for (u64 r = 0; r < records; r++) br_dispatch(o[8], 1);
                        bf_run += records;
                    }
                    compute_dirty = 3;
                    // VICTORY_METAL_BARRIER_FREE_CHECK: the last indirect dispatch of a batch gathered through a
                    // barrier not sent: behind a barrier, the clamp once more on the same arguments (compared when
                    // the buffer is done). The barrier ends the group's run here: with the check on the dispatches
                    // after it are not beside those before.
                    if (bfc_n && k == bfc_last) {
                        BR_BAR(BR_BY_CHECK, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                        dispatch_clamp_batch_with(compute, scratch, bfc_jobs, bfc_n, bfc_budget);
                        RESET_COMPUTE_CACHE();
                        bfc_pairs_ok = bfc_pairs_n;
                        bfc_n = 0; bfc_last = ~0ull;
                        bf_prev = 0;
                    }
                    if (sw_chain) { END_COMPUTE sw_chain = sw_chain < SW_MAX ? sw_chain + 1 : 0; }
                    break;
                }
                if (!render) { ok = 0; break; }
                {
                    // VICTORY_METAL_MESH_PULL: a pulled draw's kernel ran before the pass. One recorded as pulled but
                    // not taken (no ring, no room) draws nothing: the pipeline set is no mesh pipeline.
                    const int was_pulled = pargs_pending;
                    pargs_pending = 0;
                    if (pull_ind && pull_ind[k]) {
                        PULL_DRAW(&pull_draws[pull_ind[k] - 1]);
                        if (o[0] == 3 && merge_role) atomic_fetch_add(&merge_n[MERGE_OUT], 1);
                        rect_expanded_next = 0;
                        break;
                    }
                    if (was_pulled) { atomic_fetch_add(&pull_unplaced, 1); rect_expanded_next = 0; break; }
                }
                if (merge_role && merge_role[k] < 0) break; // drawn by its run's merged draw
                if (merge_role && merge_role[k] > 0) {
                    struct merge_run *mr = &merge_runs[merge_role[k] - 1];
                    u64 table = scratch.gpuAddress + mr->table_off;
                    for (int st = 1; st <= 2; st++) {
                        const u64 *m = mr->margs[st];
                        if (m) merge_bind(render, st, tlab, tlab_ptr, &tlab_used, tlab_cap, cur_rtlab, cur_rh,
                                          (const void *)(uintptr_t)m[1], m[2], m[3], m[4], m[7], table);
                    }
                    [render useResource:scratch usage:MTLResourceUsageRead stages:MTLRenderStageMesh | MTLRenderStageFragment];
                    [render setRenderPipelineState:OBJ(mr->pipeline)];
                    [render drawMeshThreadgroupsWithIndirectBuffer:scratch indirectBufferOffset:mr->args_off
                                       threadsPerObjectThreadgroup:MTLSizeMake(1, 1, 1)
                                         threadsPerMeshThreadgroup:MTLSizeMake(o[8], o[9], o[10])];
                    MQ_ADD(mr->args_off, MQ_MERGED, o[8] * o[9] * o[10]);
                    // Back to the title's pipeline and the last draw's arguments, for what follows.
                    if (cur_rpipe) [render setRenderPipelineState:OBJ(cur_rrun)];
                    for (int st = 1; st <= 2; st++) {
                        const u64 *la = last_args[st];
                        if (la) merge_bind(render, st, tlab, tlab_ptr, &tlab_used, tlab_cap, cur_rtlab, cur_rh,
                                           (const void *)(uintptr_t)la[1], la[2], la[3], la[4], ~0ull, 0);
                    }
                    render_dirty = 1;
                    atomic_fetch_add(&merge_n[MERGE_OUT], 1);
                    rect_expanded_next = 0;
                    break;
                }
                if (o[0] == 3 && merge_role) atomic_fetch_add(&merge_n[MERGE_OUT], 1);
                off = clamped_at ? clamped_at[k] : 0;
                if (!off || off == ~0ull) break;
                render_dirty = 1;
                if (o[0] == 4 || o[0] == 5) {
                    uint32_t vertices = (uint32_t)o[8], prims = (uint32_t)o[9];
                    if (!vertices || !prims) break;
                    struct draw_info info = {
                        .index_type = (uint16_t)(o[0] == 5 ? o[11] : 0), .topology = 3,
                        .primitives_per_mesh_group = (uint16_t)prims, .object_group_vertices = (uint16_t)vertices,
                        .mesh_group_primitives = (uint16_t)prims, .geometry_instances = (uint16_t)(o[10] ? o[10] : 1),
                        .index_buffer = o[0] == 5 ? o[12] : 0,
                    };
                    [render setObjectBytes:&info length:sizeof(info) atIndex:5];
                    [render setMeshBytes:&info length:sizeof(info) atIndex:5];
                    for (u64 r = 0; r < records; r++) {
                        u64 rec = off + 32 * r;
                        [render setObjectBuffer:scratch offset:rec atIndex:4];
                        [render drawMeshThreadgroupsWithIndirectBuffer:scratch indirectBufferOffset:rec + 20
                                           threadsPerObjectThreadgroup:MTLSizeMake(vertices, 1, 1)
                                             threadsPerMeshThreadgroup:MTLSizeMake(prims, 1, 1)];
                        MQ_ADD(rec + 20, MQ_GEOMETRY, prims);
                    }
                    break;
                }
                for (u64 r = 0; r < records; r++) {
                    u64 rec = off + 20 * r;
                    if (o[0] == 0 || (o[0] == 1 && rect_expanded_next))
                        [render drawPrimitives:(MTLPrimitiveType)o[8] indirectBuffer:scratch indirectBufferOffset:rec];
                    else if (o[0] == 1)
                        [render drawIndexedPrimitives:(MTLPrimitiveType)o[8] indexType:o[9] ? MTLIndexTypeUInt32 : MTLIndexTypeUInt16
                                          indexBuffer:OBJ(o[10]) indexBufferOffset:o[11] indirectBuffer:scratch indirectBufferOffset:rec];
                    else {
                        [render drawMeshThreadgroupsWithIndirectBuffer:scratch indirectBufferOffset:rec
                                           threadsPerObjectThreadgroup:MTLSizeMake(1, 1, 1)
                                             threadsPerMeshThreadgroup:MTLSizeMake(o[8], o[9], o[10])];
                        MQ_ADD(rec, MQ_INDIRECT, o[8] * o[9] * o[10]);
                    }
                }
                rect_expanded_next = 0;
                break;
            }
            case K_DISPATCH:
                if (len != 12) { ok = 0; break; }
                if (SKIPPED(o[0])) { bf_prev = 0; atomic_fetch_add(&skip_done, 1); break; }
                bf_prev = bf_now ? bf_group(o[0]) : 0;
                atomic_fetch_add(&disp_n, 1);
                want_conc = serial_compute && conc_n && conc_pipe(o[0]);
                // VICTORY_METAL_CONCURRENT_RUN=<n>: a run of n or more dispatches (with barriers between, which are kept) that
                // would start a compute encoder goes to a concurrent one; shorter runs stay serial.
                static int run_min = -1;
                if (run_min < 0) { const char *e = getenv("VICTORY_METAL_CONCURRENT_RUN"); run_min = e ? atoi(e) : 0; }
                if (run_min > 0 && serial_compute && !want_conc) {
                    if (compute) want_conc = compute_conc;
                    else {
                        int nd = 0;
                        for (u64 j = at; j < a->words && nd < run_min; ) {
                            u64 hk = w[j] & 0xffff, hl = (w[j] >> 16) & 0xffff;
                            if (!hl) break;
                            if (hk == K_DISPATCH) nd++; else if (hk != K_BARRIER) break;
                            j += hl;
                        }
                        want_conc = nd >= run_min;
                    }
                }
                COMPUTE
                // VICTORY_METAL_SPLIT_FNV: a dispatch of a listed pipeline outside a chain starts one in an encoder
                // of its own. An encoder already holding work (indirect dispatches, as every encoder after a
                // clamp's split begins; or other dispatches) ends first, and that work is the chain's place 1.
                if (split_n && !sw_chain && gt_cur && gt_cur->kind == 0 && compute && split_pipe(o[0])) {
                    sw_root = o[0];
                    if (gt_cur->calls || gt_cur->ind) {
                        gt_cur->chain = 1; gt_cur->how = 3;
                        END_COMPUTE
                        COMPUTE
                        sw_chain = 2;
                    } else sw_chain = 1;
                }
                want_conc = 0;
                if (gt_cur && gt_cur->kind == 0 && compute) { gt_cur->groups += o[5] * o[6] * o[7]; fd_told(gt_cur, header); }
                if (gt_cur && gt_cur->kind == 0 && compute && gt_cur->lastp != o[0]) { gt_cur->pchg++; gt_cur->lastp = o[0]; }
                if (gt_cur && gt_cur->kind == 0 && compute && gt_cur->calls++ == 0) {
                    gt_cur->gx = (uint32_t)o[5]; gt_cur->gy = (uint32_t)o[6]; gt_cur->gz = (uint32_t)o[7]; gt_cur->pipe = o[0];
                    gt_cur->tx = (uint32_t)o[8]; gt_cur->ty = (uint32_t)o[9]; gt_cur->tz = (uint32_t)o[10];
                    if (sw_chain) gt_cur->chain = (uint32_t)sw_chain;
                }
                const u64 run_ = nb_on ? nb_swap(o[0], nb_on) : o[0];
                if (cur_cpipe != run_) { [compute setComputePipelineState:OBJ(run_)]; cur_cpipe = run_; ED_POST(compute, "dispatch", o[0]); LAB_POST(o[0]); }
                if (o[1] && cur_ch0 != o[1]) { [compute setBuffer:OBJ(o[1]) offset:0 atIndex:0]; cur_ch0 = o[1]; }
                if (o[2] && cur_ch1 != o[2]) { [compute setBuffer:OBJ(o[2]) offset:0 atIndex:1]; cur_ch1 = o[2]; }
                if (tlab_ptr && o[4] && tlab_used + o[4] <= tlab_cap) {
                    u64 toff = tlab_used;
                    memcpy(tlab_ptr + toff, (const void *)(uintptr_t)o[3], o[4]);
                    tlab_used += (o[4] + 15) & ~15ull;
                    if (!cur_ctlab) { [compute setBuffer:tlab offset:toff atIndex:2]; cur_ctlab = 1; }
                    else [compute setBufferOffset:toff atIndex:2];
                } else {
                    [compute setBytes:(const void *)(uintptr_t)o[3] length:o[4] atIndex:2];
                    cur_ctlab = 0;
                }
                [compute dispatchThreadgroups:MTLSizeMake(o[5], o[6], o[7])
                        threadsPerThreadgroup:MTLSizeMake(o[8], o[9], o[10])];
                br_dispatch(o[0], 0);
                bf_run++;
                compute_dirty = 3;
                if (sw_chain) { END_COMPUTE sw_chain = sw_chain < SW_MAX ? sw_chain + 1 : 0; }
                break;
            case K_BARRIER: {
                // Inside a compute encoder or a render pass, a memory barrier;
                // skip redundant barriers with no intervening work (new encoders
                // already synchronized via `waitForFence:`).
                // With hints (K_BARRIER_*; a header without them and without operands is as before): of one scope,
                // none in a compute encoder or none in a render pass, before the fragment stage alone; with
                // operands, for those textures alone. `compute_dirty` holds what is written and not yet behind a
                // barrier: 1 buffers, 2 textures (every write sets both; a barrier of one scope clears its own,
                // one for resources clears neither).
                if (len > 9) { ok = 0; break; }
                const int b_scope = (header & K_BARRIER_TEXTURES) ? 2 : (header & K_BARRIER_BUFFERS) ? 1 : 3;
                br_game_class = (int)((header >> 40) & 7); // (VICTORY_METAL_BARRIER_RUNS: counted, nothing else)
                u64 b_res = len - 1;
                __unsafe_unretained id<MTLResource> bres[8];
                for (u64 q = 0; q < b_res; q++) {
                    __unsafe_unretained id obj = TOBJ(o[q]);
                    if (!obj) { b_res = 0; break; } // (then a barrier of its scope)
                    bres[q] = obj;
                }
                bar_since_render = 1;
                // VICTORY_METAL_BARRIER_FREE: between two dispatches of one group it is not sent; what is written
                // and not yet behind a barrier (`compute_dirty`) stays so for the next one that is.
                if (bf_prev && compute && !render && bf_free(w, a->words, at + len, bf_prev)) {
                    atomic_fetch_add(&bf_skipped, 1);
                    atomic_fetch_add(&bf_all[0], 1);
                    bf_run_free = 1;
                    break;
                }
                if (compute && compute_dirty) {
                    u64 fr_at = at + len;
                    while (fr_at < a->words && (w[fr_at] & 0xffff) == K_BARRIER && ((w[fr_at] >> 16) & 0xffff))
                        fr_at += (w[fr_at] >> 16) & 0xffff;
                    u64 fr_kind = fr_at < a->words ? (w[fr_at] & 0xffff) : 0;
                    if (fr_at >= a->words) atomic_fetch_add(&fr_end, 1);
                    else if (fr_kind == K_UPLOAD || fr_kind == K_DOWNLOAD || fr_kind == K_COPY_TEXTURE || fr_kind == K_COPY
                             || fr_kind == K_FILL) atomic_fetch_add(&fr_blit, 1);
                    else if (fr_kind == K_PASS) atomic_fetch_add(&fr_pass, 1);
                    else atomic_fetch_add(&fr_compute, 1);
                }
                if (compute && compute_dirty) {
                    // A serial encoder already runs each dispatch after the one before it, memory effects included,
                    // so VICTORY_METAL_SERIAL_NO_BARRIER=1 leaves the extra memory barrier out there (a concurrent
                    // encoder, for VICTORY_METAL_CONCURRENT_PIPES, keeps it).
                    static int no_bar = -1;
                    if (no_bar < 0) { const char *e = getenv("VICTORY_METAL_SERIAL_NO_BARRIER"); no_bar = e && strcmp(e, "0") != 0; }
                    if (no_bar && serial_compute && !compute_conc) { atomic_fetch_add(&bar_skipped, 1); compute_dirty = 0; }
                    else if (header & K_BARRIER_NO_COMPUTE) atomic_fetch_add(&bar_no_compute, 1);
                    else if (b_res) {
                        BR_BAR(0, [compute memoryBarrierWithResources:bres count:(NSUInteger)b_res]);
                        atomic_fetch_add(&bar_sent, 1);
                        atomic_fetch_add(&bar_res, 1);
                    } else {
                        const int eff = compute_dirty & b_scope;
                        if (eff) {
                            BR_BAR(0, [compute memoryBarrierWithScope:((eff & 1) ? MTLBarrierScopeBuffers : 0) | ((eff & 2) ? MTLBarrierScopeTextures : 0)]);
                            atomic_fetch_add(&bar_sent, 1);
                            if (eff != 3) atomic_fetch_add(&bar_narrow, 1);
                            compute_dirty &= ~eff;
                        } else { atomic_fetch_add(&bar_no_compute, 1); br_place_ends |= 1; }
                    }
                } else if (compute && !(header & K_BARRIER_NO_COMPUTE)) br_place_ends |= 1; // (not sent, one of ours stands there: the title's place)
                if (render && render_dirty) {
                    const MTLRenderStages before = (header & K_BARRIER_FRAGMENT) ? MTLRenderStageFragment : ALL_RENDER;
                    if (header & K_BARRIER_NO_RENDER) atomic_fetch_add(&bar_no_render, 1);
                    else if (b_res)
                        [render memoryBarrierWithResources:bres count:(NSUInteger)b_res afterStages:ALL_RENDER beforeStages:before];
                    else {
                        [render memoryBarrierWithScope:b_scope == 2 ? MTLBarrierScopeTextures : b_scope == 1 ? MTLBarrierScopeBuffers
                                                       : (MTLBarrierScopeBuffers | MTLBarrierScopeTextures)
                                           afterStages:ALL_RENDER
                                          beforeStages:before];
                        // (Only a whole barrier leaves nothing unsynced.)
                        if (b_scope == 3 && before == ALL_RENDER) render_dirty = 0;
                    }
                }
                END_BLIT
                break;
            }
            case K_COPY:
                atomic_fetch_add(&cmd_copy, 1);
                if (len != 6) { ok = 0; break; }
                // VICTORY_METAL_COPIES_IN_COMPUTE: (`at` is this command's first word: the run is taken whole.)
                if (copy_pipeline() && AB_ON("copies")) {
                    u64 end = at;
                    int dispatch = 0;
                    const u64 run = copy_run(w, a->words, at, &end, &dispatch);
                    if (run && (compute || dispatch)) {
                        COMPUTE
                        // (VICTORY_METAL_FENCE_DEPS=causes: until a dispatch behind it tells of it.)
                        if (fd_on() == 2 && gt_cur && gt_cur->kind == 0) gt_cur->told |= FD_TOLD_COPY;
                        if (compute_dirty) BR_BAR(BR_BY_COPY_BEFORE, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                        [compute setComputePipelineState:copy_pipeline()];
                        RESET_COMPUTE_CACHE();
                        u64 since = at; // the first copy no barrier has followed
                        for (u64 c = at; c < end; c += (w[c] >> 16) & 0xffff) {
                            if ((w[c] & 0xffff) != K_COPY) {
                                // The title's own barrier between two copies stays one (several in a row: one).
                                if (since < c) { BR_BAR(BR_BY_COPY_TITLES, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers]); br_place_ends |= 1; }
                                since = c + ((w[c] >> 16) & 0xffff);
                                continue;
                            }
                            const u64 *q = w + c + 1;
                            int meets = 0;
                            for (u64 d = since; d < c && !meets; d += (w[d] >> 16) & 0xffff) {
                                if ((w[d] & 0xffff) != K_COPY) continue;
                                const u64 *e = w + d + 1;
                                #define COPY_MEETS(b1_, o1_, b2_, o2_) ((b1_) == (b2_) && (o1_) < (o2_) + e[4] && (o2_) < (o1_) + q[4])
                                meets = COPY_MEETS(q[0], q[1], e[2], e[3]) || COPY_MEETS(q[2], q[3], e[2], e[3]) || COPY_MEETS(q[2], q[3], e[0], e[1]);
                                #undef COPY_MEETS
                            }
                            if (meets) { BR_BAR(BR_BY_COPY_MEET, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers]); since = c; }
                            const uint32_t n = (uint32_t)(q[4] / 4);
                            [compute setBuffer:OBJ(q[0]) offset:q[1] atIndex:0];
                            [compute setBuffer:OBJ(q[2]) offset:q[3] atIndex:1];
                            [compute setBytes:&n length:sizeof n atIndex:2];
                            [compute dispatchThreadgroups:MTLSizeMake((n + 63) / 64, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                        }
                        BR_BAR(BR_BY_COPY_AFTER, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                        compute_dirty = 0;
                        atomic_fetch_add(&copies_made, run);
                        atomic_fetch_add(&copy_runs, 1);
                        len = end - at; // (what the loop goes on by)
                        break;
                    }
                }
                BLIT
                [blit copyFromBuffer:OBJ(o[0]) sourceOffset:o[1] toBuffer:OBJ(o[2]) destinationOffset:o[3] size:o[4]];
                break;
            case K_FILL:
                atomic_fetch_add(&cmd_fill, 1);
                if (len != 5) { ok = 0; break; }
                BLIT
                [blit fillBuffer:OBJ(o[0]) range:NSMakeRange(o[1], o[2]) value:(uint8_t)o[3]];
                break;
            case K_PASS: {
                sw_chain = 0; // a render pass ends a VICTORY_METAL_SPLIT_FNV chain
                if (len >= 53) {
                    if (ab_clearpass()) {
                        cp_of |= o[42] & K_PASS_HALF_B ? 2 : 1;
                        atomic_store(&cp_last, o[42] & K_PASS_HALF_B ? 2 : 1);
                    }
                    atomic_fetch_add(&bp_passes, 1);
                    if (adj) {
                        atomic_fetch_add(&bp_pairs, 1);
                        int same = 1, clear = 0;
                        for (int q = 0; q < 8; q++) {
                            if (o[5 * q] != prev_begin[5 * q] || o[5 * q + 1] != prev_begin[5 * q + 1]) same = 0;
                            if (o[5 * q] && (o[5 * q + 2] & 0xff) % 3 == 1) clear = 1;
                        }
                        if (o[40] != prev_begin[40] || o[41] != prev_begin[41] || o[44] != prev_begin[44] || o[45] != prev_begin[45]) same = 0;
                        if (o[48] != prev_begin[48] || o[49] != prev_begin[49] || o[50] != prev_begin[50] || o[51] != prev_begin[51]) same = 0;
                        if (o[40] && (o[42] & 0xff) % 3 == 1) clear = 1;
                        if (o[44] && (o[46] & 0xff) % 3 == 1) clear = 1;
                        if (same) { atomic_fetch_add(&bp_same, 1); if (!clear) atomic_fetch_add(&bp_merge, 1); }
                    }
                    memcpy(cur_begin, o, 52 * sizeof(u64)); have_cur = 1; adj = 0;
                }
                // The pass against the one before it, whatever lay between (`bpx_*`).
                int bpx_cont = 0;
                if (len >= 53) {
                    if (bpx_have) {
                        const unsigned bw = bpx_between;
                        const int b = bw == 0 ? BPB_NONE : bw == 1 ? BPB_BARRIER : (bw & ~1u) == 2 ? BPB_COMPUTE
                                    : (bw & ~1u) == 4 ? BPB_BLIT : BPB_MIXED;
                        int clear = 0, clear2 = 0;
                        const int same = bpx_same_targets(o, bpx_prev, &clear);
                        atomic_fetch_add(&bpx_pairs[b], 1);
                        if (same) { atomic_fetch_add(&bpx_same[b], 1); if (!clear) atomic_fetch_add(&bpx_merge[b], 1); }
                        bpx_cont = same && !clear && b <= BPB_BARRIER;
                        if (!same && bpx_have2 && bpx_same_targets(o, bpx_prev2, &clear2)) atomic_fetch_add(&bpx_aba, 1);
                    }
                    memcpy(bpx_prev2, bpx_prev, sizeof bpx_prev2); bpx_have2 = bpx_have;
                    memcpy(bpx_prev, o, sizeof bpx_prev); bpx_have = 1;
                    bpx_between = 0; bpx_open = 1;
                }
                if (!hl_passes++ && bpx_cont && hl_is_piece(&sent_hl) && sent_hl.piece) sent_hl.cut = 1;
                if (len != 53) { ok = 0; break; }
                // VICTORY_METAL_MERGE_PASSES: the pass continues the open one (`mp_continues` at its K_END_PASS):
                // the encoder stays. Nothing below opens a compute encoder for such a pass (it has no indirect
                // draw, no pulled draw and no rectangle expansion); its runs of direct mesh draws are still found.
                const int mp_join = mp_next && render != nil;
                mp_next = 0;
                if (!mp_join) {
                END_BLIT
                END_RENDER
                }
                // VICTORY_METAL_PASS_HOIST: a pass of the open group (its prep was made by the group's first pass);
                // else, at a pass that opens an encoder, the group it begins: the clamp and mesh pull scans below
                // then run to the end of the group's last pass (`ph_end`), the rectangle expansions' alone not
                // (a group has none after its first pass).
                const int ph_in = mp_join && ph_end && at <= ph_end;
                if (!ph_in && ph_end && at <= ph_end) { atomic_fetch_add(&ph_broken, 1); atomic_fetch_add(&ph_all[4], 1); }
                if (!ph_in) ph_end = 0;
                else atomic_fetch_add(&ph_all[3], 1);
                if (ph_now && !mp_join) {
                    int first_prep = 0;
                    for (u64 i = at + len; i < a->words;) {
                        const u64 hk = w[i] & 0xffff, l = (w[i] >> 16) & 0xffff;
                        if (!l || hk == K_END_PASS || hk == K_PASS) break;
                        if (hk == K_INDIRECT || hk == K_PARGS) { first_prep = 1; break; }
                        i += l;
                    }
                    // (Without pulled draws in this command buffer the prep is clamps alone, in its scratch: no
                    // place in the ring, no limit.)
                    const struct ph_found f = ph_group(w, a->words, at + len, o, mp_level, first_prep, ph_level,
                                                       pull_draws ? ph_largest() : 1, pull_draws ? PULL_RING_BYTES : ~0ull);
                    if (f.end) {
                        ph_end = f.end;
                        atomic_fetch_add(&ph_all[0], 1);
                        atomic_fetch_add(&ph_all[1], (u64)f.passes);
                        atomic_fetch_add(&ph_all[2], (u64)f.hoisted);
                        atomic_fetch_add(&ph_groups, 1);
                        atomic_fetch_add(&ph_window_groups, 1);
                        atomic_fetch_add(&ph_passes, (u64)f.passes);
                        atomic_fetch_add(&ph_hoisted, (u64)f.hoisted);
                        atomic_fetch_add(&ph_ended[f.why], 1);
                    } else if (f.why == PH_LIMIT || f.why == PH_BARRIER || f.why == PH_RECTS) atomic_fetch_add(&ph_none[f.why], 1);
                }
                // The scans' end: the open pass's K_END_PASS, or with a group the one after `ph_end`.
                #define PH_SCAN_END(i_, hk_) (((hk_) == K_END_PASS || (hk_) == K_PASS) && (i_) > ph_end)
                // VICTORY_MERGE_DRAWS: the pass's runs of indirect mesh draws to merge, their tables and jobs.
                u64 merge_jobs_off = 0, merge_jobs = 0;
                u64 prep_jobs = 0; // the pass's clamp, merge and rectangle jobs, for VICTORY_METAL_GPU_TIMES
                if (merge_role && clamped_at && scratch && merge_runs_pipeline()) {
                    u64 run_k[MERGE_MAX_RUN];
                    const u64 *run_m[MERGE_MAX_RUN][4];
                    const u64 *run_c[MERGE_MAX_RUN];
                    u64 run_n = 0;
                    const u64 *pend[4] = {NULL, NULL, NULL, NULL}; // K_MARGS since the last indirect draw
                    int args_only = 0;
                    u64 breaker = 0; // the first command other than arguments since the last indirect draw
                    struct merge_job jobs_here[512];
                    u64 jobs_n = 0;
                    // Ends the run collected so far: two draws or more become a merged run.
                    #define MERGE_CLOSE() do { \
                        if (run_n >= 2 && jobs_n < 512) { \
                            const u64 *mm = run_m[0][2], *mf = run_m[0][1]; \
                            u64 sm = mm[6], sp = mf ? mf[6] : 0; \
                            u64 rows_m = (8 + run_n + 1 + 3) & ~3ull, rows_p = rows_m + run_n * sm; \
                            u64 words = rows_p + run_n * sp; \
                            u64 t_off = (scratch_used + 15) & ~15ull; \
                            u64 a_off = (t_off + 4 * words + 15) & ~15ull; \
                            u64 g_off = (a_off + 8 * run_n + 15) & ~15ull; \
                            if (g_off + 16 <= scratch.length) { \
                                scratch_used = g_off + 16; \
                                uint32_t *t = (uint32_t *)((uint8_t *)scratch.contents + t_off); \
                                uint64_t *ad = (uint64_t *)((uint8_t *)scratch.contents + a_off); \
                                memset(t, 0, 32); \
                                t[0] = (uint32_t)run_n; t[1] = (uint32_t)sm; t[2] = (uint32_t)rows_m; t[3] = (uint32_t)sp; t[4] = (uint32_t)rows_p; \
                                for (u64 d = 0; d < run_n; d++) { \
                                    const uint8_t *bm = (const uint8_t *)(uintptr_t)run_m[d][2][1]; \
                                    memcpy(t + rows_m + d * sm, bm + run_m[d][2][5], 4 * sm); \
                                    if (sp) { \
                                        const uint8_t *bp = (const uint8_t *)(uintptr_t)run_m[d][1][1]; \
                                        memcpy(t + rows_p + d * sp, bp + run_m[d][1][5], 4 * sp); \
                                    } \
                                    __unsafe_unretained id<MTLBuffer> ib = OBJ(run_c[d][1]); \
                                    ad[d] = ib.gpuAddress + run_c[d][2]; \
                                } \
                                if (merge_runs_n == merge_runs_cap) { \
                                    merge_runs_cap = merge_runs_cap ? 2 * merge_runs_cap : 64; \
                                    merge_runs = realloc(merge_runs, merge_runs_cap * sizeof *merge_runs); \
                                } \
                                struct merge_run *mr = &merge_runs[merge_runs_n++]; \
                                mr->pipeline = mm[8]; mr->table_off = t_off; mr->args_off = g_off; \
                                for (int st = 0; st < 4; st++) mr->margs[st] = run_m[0][st]; \
                                merge_role[run_k[0]] = (int32_t)merge_runs_n; \
                                for (u64 d = 1; d < run_n; d++) merge_role[run_k[d]] = -1; \
                                jobs_here[jobs_n++] = (struct merge_job){(uint32_t)t_off, (uint32_t)a_off, (uint32_t)g_off, (uint32_t)run_n}; \
                                atomic_fetch_add(&merge_n[MERGE_RUNS], 1); \
                                atomic_fetch_add(&merge_n[MERGE_MERGED], run_n); \
                            } else atomic_fetch_add(&merge_n[MERGE_NO_SPACE], run_n); \
                        } else if (run_n >= 2) atomic_fetch_add(&merge_n[MERGE_NO_SPACE], run_n); \
                        run_n = 0; \
                    } while (0)
                    for (u64 i = at + len, k = indirect_seen; i < a->words;) {
                        u64 h = w[i], l = (h >> 16) & 0xffff, hk = h & 0xffff;
                        if (l == 0 || hk == K_END_PASS || hk == K_PASS) break;
                        const u64 *c = w + i + 1;
                        if (hk == K_MARGS && l == 10) {
                            if (c[0] < 4) pend[c[0]] = c;
                        } else if (hk == K_INDIRECT && l == 17) {
                            if (c[0] == 3) {
                                atomic_fetch_add(&merge_n[MERGE_IN], 1);
                                const u64 *mm = pend[2];
                                if (c[4] != 1 || c[5]) {
                                    MERGE_CLOSE();
                                    atomic_fetch_add(&merge_n[MERGE_COUNTED], 1);
                                } else if (!mm || !mm[8]) {
                                    MERGE_CLOSE();
                                    atomic_fetch_add(&merge_n[MERGE_NO_VARIANT], 1);
                                } else {
                                    int joins = run_n > 0;
                                    if (joins && !args_only) {
                                        joins = 0;
                                        atomic_fetch_add(&merge_n[MERGE_NOT_ARGS_ONLY], 1);
                                        atomic_fetch_add(&merge_break[breaker < 32 ? breaker : 31], 1);
                                    } else if (joins && (!margs_alike(run_m[0][2], mm) || !margs_alike(run_m[0][1], pend[1]))) {
                                        joins = 0; atomic_fetch_add(&merge_n[MERGE_OUTSIDE], 1);
                                    } else if (joins && run_n >= MERGE_MAX_RUN) { joins = 0; atomic_fetch_add(&merge_n[MERGE_SPLIT], 1); }
                                    if (!joins) MERGE_CLOSE();
                                    run_k[run_n] = k;
                                    for (int st = 0; st < 4; st++) run_m[run_n][st] = pend[st];
                                    run_c[run_n] = c;
                                    run_n++;
                                }
                            } else MERGE_CLOSE();
                            k++;
                            for (int st = 0; st < 4; st++) pend[st] = NULL;
                            args_only = 1;
                        } else if (hk != K_ARGS) {
                            if (args_only) breaker = hk;
                            args_only = 0;
                        }
                        i += l;
                    }
                    MERGE_CLOSE();
                    #undef MERGE_CLOSE
                    if (jobs_n) {
                        merge_jobs_off = (scratch_used + 15) & ~15ull;
                        if (merge_jobs_off + jobs_n * sizeof(struct merge_job) <= scratch.length) {
                            memcpy((uint8_t *)scratch.contents + merge_jobs_off, jobs_here, jobs_n * sizeof(struct merge_job));
                            scratch_used = merge_jobs_off + jobs_n * sizeof(struct merge_job);
                            merge_jobs = jobs_n;
                        } else {
                            // No room for the jobs: none of these runs is merged after all.
                            for (u64 r = merge_runs_n - jobs_n; r < merge_runs_n; r++)
                                for (u64 q = 0; q < indirect; q++)
                                    if (merge_role[q] == (int32_t)(r + 1)) merge_role[q] = 0;
                            for (u64 q = 0; q < indirect; q++) if (merge_role[q] == -1 && q >= indirect_seen) merge_role[q] = 0;
                            atomic_fetch_add(&merge_n[MERGE_NO_SPACE], jobs_n);
                        }
                    }
                }
                // Runs of direct mesh draws to merge (`dm_role`): the same test as for indirect ones (a merged
                // pipeline, the same arguments outside the user data, only arguments between two draws), and groups
                // in x alone with one thread group size. The table is whole here: each draw's first group, the end.
                if (dm_role && scratch) {
                    u64 run_k[MERGE_MAX_RUN], run_g[MERGE_MAX_RUN], run_n = 0;
                    const u64 *run_m[MERGE_MAX_RUN][4];
                    const u64 *run_c0 = NULL;
                    const u64 *pend[4] = {NULL, NULL, NULL, NULL};
                    int args_only = 0;
                    #define DIRECT_CLOSE() do { \
                        if (run_n >= 2) { \
                            const u64 *mm = run_m[0][2], *mf = run_m[0][1]; \
                            u64 sm = mm[6], sp = mf ? mf[6] : 0; \
                            u64 rows_m = (8 + run_n + 1 + 3) & ~3ull, rows_p = rows_m + run_n * sm; \
                            u64 words = rows_p + run_n * sp; \
                            u64 t_off = (scratch_used + 15) & ~15ull; \
                            if (t_off + 4 * words + 16 <= scratch.length) { \
                                scratch_used = t_off + 4 * words; \
                                uint32_t *t = (uint32_t *)((uint8_t *)scratch.contents + t_off); \
                                memset(t, 0, 32); \
                                t[0] = (uint32_t)run_n; t[1] = (uint32_t)sm; t[2] = (uint32_t)rows_m; t[3] = (uint32_t)sp; t[4] = (uint32_t)rows_p; \
                                u64 first = 0; \
                                for (u64 d = 0; d < run_n; d++) { \
                                    t[8 + d] = (uint32_t)first; first += run_g[d]; \
                                    const uint8_t *bm = (const uint8_t *)(uintptr_t)run_m[d][2][1]; \
                                    memcpy(t + rows_m + d * sm, bm + run_m[d][2][5], 4 * sm); \
                                    if (sp) { \
                                        const uint8_t *bp = (const uint8_t *)(uintptr_t)run_m[d][1][1]; \
                                        memcpy(t + rows_p + d * sp, bp + run_m[d][1][5], 4 * sp); \
                                    } \
                                } \
                                t[8 + run_n] = (uint32_t)first; \
                                if (merge_runs_n == merge_runs_cap) { \
                                    merge_runs_cap = merge_runs_cap ? 2 * merge_runs_cap : 64; \
                                    merge_runs = realloc(merge_runs, merge_runs_cap * sizeof *merge_runs); \
                                } \
                                struct merge_run *mr = &merge_runs[merge_runs_n++]; \
                                mr->pipeline = mm[8]; mr->table_off = t_off; mr->args_off = 0; mr->groups = first; \
                                for (int st = 0; st < 4; st++) mr->margs[st] = run_m[0][st]; \
                                dm_role[run_k[0]] = (int32_t)merge_runs_n; \
                                for (u64 d = 1; d < run_n; d++) dm_role[run_k[d]] = -1; \
                                atomic_fetch_add(&dmm_runs, 1); \
                                atomic_fetch_add(&dmm_draws, run_n); \
                            } \
                        } \
                        run_n = 0; \
                    } while (0)
                    for (u64 i = at + len, k = dmesh_seen; i < a->words;) {
                        u64 h = w[i], l = (h >> 16) & 0xffff, hk = h & 0xffff;
                        if (l == 0 || hk == K_END_PASS || hk == K_PASS) break;
                        const u64 *c = w + i + 1;
                        if (hk == K_MARGS && l == 10) {
                            if (c[0] < 4) pend[c[0]] = c;
                        } else if (hk == K_DRAW_MESH && l == 7) {
                            const u64 *mm = pend[2];
                            // The merged draw needs every member's mesh-stage rows and, where the first has a
                            // fragment stage, each one's fragment rows too.
                            if (!mm || !mm[8] || c[1] != 1 || c[2] != 1 || c[0] > 0xffffff) {
                                DIRECT_CLOSE();
                            } else {
                                int joins = run_n > 0 && args_only && run_n < MERGE_MAX_RUN
                                    && c[3] == run_c0[3] && c[4] == run_c0[4] && c[5] == run_c0[5]
                                    && margs_alike(run_m[0][2], mm) && margs_alike(run_m[0][1], pend[1]);
                                if (!joins) DIRECT_CLOSE();
                                if (!run_n) run_c0 = c;
                                run_k[run_n] = k; run_g[run_n] = c[0];
                                for (int st = 0; st < 4; st++) run_m[run_n][st] = pend[st];
                                run_n++;
                            }
                            k++;
                            for (int st = 0; st < 4; st++) pend[st] = NULL;
                            args_only = 1;
                        } else if (hk != K_ARGS) {
                            args_only = 0;
                        }
                        i += l;
                    }
                    DIRECT_CLOSE();
                    #undef DIRECT_CLOSE
                }
                // VICTORY_METAL_MESH_PULL: the pass's mesh draws recorded with K_PARGS (direct with groups in x alone,
                // indirect with one record and no count; not in a merged run): each one's 64 bytes of scratch, its
                // arguments with the addresses of its record and of the ring, and its prep job.
                const u64 pull_first = pull_n;
                if (pull_draws && scratch && !ph_in) {
                    const u64 *pp = NULL; // the K_PARGS since the last mesh draw
                    // VICTORY_METAL_PULL_CULL: the pass's K_RASTER and K_VIEWPORTS before the draw at hand (the pass
                    // is encoded after this, so they are read here as the scan meets them), in this half.
                    const u64 *cull_raster = NULL, *cull_viewports = NULL;
                    const int cull_on = pull_cull() && AB_ON("cull");
                    u64 pr_draws = 0; // the draw commands of the pass (VICTORY_METAL_PULL_REPEATS), those of no group left out
                    #define PULL_TAKE(role, gpu, n_groups) do { \
                        u64 plen = pp[1], o_off = (scratch_used + 15) & ~15ull; \
                        if (pull_n < pargs && tlab_ptr && plen && tlab_used + plen <= tlab_cap && pp[4] + 8 <= plen && pp[5] + 8 <= plen \
                            && pp[6] && pp[7] >= 4 && pp[7] <= 4096 && !(pp[7] & 3) && o_off + 64 <= scratch.length && o_off + 64 <= 0xffffffffull) { \
                            u64 t_off = tlab_used, rec = scratch.gpuAddress + o_off, ring = pull_ring_buf.gpuAddress; \
                            memcpy(tlab_ptr + t_off, (const void *)(uintptr_t)pp[0], plen); \
                            memcpy(tlab_ptr + t_off + pp[4], &rec, 8); \
                            memcpy(tlab_ptr + t_off + pp[5], &ring, 8); \
                            tlab_used += (plen + 15) & ~15ull; \
                            scratch_used = o_off + 64; \
                            pull_draws[pull_n] = (struct pull_draw){ pp, o_off, t_off, (gpu), (n_groups), 0, 0, \
                                                                     cull_on ? pull_cull_mode(cull_raster, cull_viewports) : 0 }; \
                            (role) = (int32_t)++pull_n; \
                        } \
                    } while (0)
                    for (u64 i = at + len, k = indirect_seen, dk = dmesh_seen; i < a->words;) {
                        u64 h = w[i], l = (h >> 16) & 0xffff, hk = h & 0xffff;
                        if (l == 0 || PH_SCAN_END(i, hk)) break;
                        const u64 *c = w + i + 1;
                        if (hk == K_PARGS && l == 17) pp = c;
                        else if (hk == K_RASTER && l == 8) cull_raster = c;
                        else if (hk == K_VIEWPORTS && l >= 2 && c[0] <= 16 && l == 2 + 3 * c[0]) cull_viewports = c;
                        else if (hk == K_INDIRECT && l == 17) {
                            if (pp && c[0] == 3 && c[4] == 1 && !c[5] && c[1] && pull_ind && !(merge_role && merge_role[k])) {
                                __unsafe_unretained id<MTLBuffer> ib = OBJ(c[1]);
                                PULL_TAKE(pull_ind[k], ib.gpuAddress + c[2], 0);
                            }
                            pp = NULL;
                            k++;
                            pr_draws += c[0] != 2;
                        } else if (hk == K_DRAW_MESH && l == 7) {
                            if (pp && c[1] == 1 && c[2] == 1 && c[0] == 0 && pull_dir && dk < dmesh) {
                                pull_dir[dk] = -1; // a direct draw of no group: no kernel, no draw
                                atomic_fetch_add(&pull_none, 1);
                            } else if (pp && c[1] == 1 && c[2] == 1 && c[0] <= 65535 && pull_dir && dk < dmesh && !(dm_role && dm_role[dk]))
                                PULL_TAKE(pull_dir[dk], 0, c[0]);
                            pp = NULL;
                            dk++;
                            pr_draws += c[0] && c[1] && c[2];
                        } else if (hk == K_DRAW || hk == K_DRAW_INDEXED || hk == K_DRAW_GEOMETRY) pr_draws++;
                        i += l;
                    }
                    #undef PULL_TAKE
                    u64 pulled = pull_n - pull_first, jobs_off = (scratch_used + 15) & ~15ull;
                    if (pulled && jobs_off + pulled * sizeof(struct pull_job) > scratch.length) {
                        // No room for the jobs: none of these draws is pulled after all.
                        for (u64 q = 0; q < indirect && pull_ind; q++) if (pull_ind[q] > (int32_t)pull_first) pull_ind[q] = 0;
                        for (u64 q = 0; q < dmesh && pull_dir; q++) if (pull_dir[q] > (int32_t)pull_first) pull_dir[q] = 0;
                        atomic_fetch_add(&pull_unplaced, pulled);
                        pull_n = pull_first;
                        pulled = 0;
                    }
                    if (pulled && pr_lines) {
                        const u64 pr_began = now_ns();
                        uint32_t flags = pr_draws > pulled ? PR_OTHERS : 0;
                        for (int q = 0; q < 10; q++) {
                            const int i = q < 8 ? 5 * q : q == 8 ? 40 : 44;
                            if (o[i] && (o[i + 2] & 0xff) == 1) flags |= PR_CLEARING;
                        }
                        pr_pass_no++;
                        for (u64 q = pull_first; q < pull_n; q++) {
                            pr_lines[q] = pr_note(&pull_draws[q], pull_draws[q].args_gpu != 0, flags);
                            if (pr_args) pr_note_args(&pr_args[q], pull_draws[q].pa);
                        }
                        atomic_fetch_add(&pr_note_ns, now_ns() - pr_began);
                    }
                    if (pulled) {
                        struct pull_job *jobs = (struct pull_job *)((uint8_t *)scratch.contents + jobs_off);
                        scratch_used = jobs_off + pulled * sizeof(struct pull_job);
                        for (u64 q = 0; q < pulled; q++) {
                            const struct pull_draw *pd = &pull_draws[pull_first + q];
                            const uint32_t threads = (uint32_t)(pd->pa[8] * pd->pa[9] * pd->pa[10]);
                            // (A group of more than 255 threads has no room for the cull word: none.)
                            jobs[q] = (struct pull_job){ pd->args_gpu, (uint32_t)pd->groups, threads <= 0xff ? threads | pd->mode << 8 : threads, (uint32_t)pd->pa[7],
                                                         (uint32_t)pd->out_off };
                        }
                        // VICTORY_METAL_PULL_MERGE: the pass's runs and their tables. Whether this window merges
                        // (VICTORY_METAL_AB) is read here alone: the kernels go by the draws' `run`.
                        u64 run_jobs_off = 0, run_jobs = 0;
                        if (pull_merge_on() && ab_for("merge") && pull_runs_pipeline()) {
                            // Half as many runs as draws at most. No room for the jobs or a run's table: its draws
                            // run one by one.
                            run_jobs_off = (scratch_used + 15) & ~15ull;
                            const u64 most = pulled / 2;
                            struct pull_run_job *rj = NULL;
                            if (most && run_jobs_off + most * sizeof *rj <= scratch.length) {
                                rj = (struct pull_run_job *)((uint8_t *)scratch.contents + run_jobs_off);
                                scratch_used = run_jobs_off + most * sizeof *rj;
                            } else if (most) atomic_fetch_add(&pull_merge_n[PM_NO_ROOM], 1);
                            for (u64 q = pull_first; rj && q < pull_n;) {
                                const u64 *p0 = pull_draws[q].pa;
                                u64 n = 1;
                                int why = -1;
                                for (; q + n < pull_n; n++) {
                                    if (n == PULL_RUN_MAX) { why = PM_SPLIT; break; }
                                    if (pull_draws[q + n].out_off != pull_draws[q].out_off + 64 * n) { why = PM_ARGS; break; }
                                    if ((why = pull_run_breaks(p0, pull_draws[q + n].pa)) >= 0) break;
                                }
                                if (why >= 0) atomic_fetch_add(&pull_merge_n[why], 1);
                                if (n >= 2) {
                                    const u64 words = p0[13], rows = (8 + n + 1 + 3) & ~3ull;
                                    const u64 t_off = (scratch_used + 15) & ~15ull;
                                    const u64 g_off = (t_off + 4 * (rows + n * words) + 15) & ~15ull;
                                    if (g_off + 16 <= scratch.length && g_off + 16 <= 0xffffffffull) {
                                        scratch_used = g_off + 16;
                                        uint32_t *t = (uint32_t *)((uint8_t *)scratch.contents + t_off);
                                        memset(t, 0, 32);
                                        t[0] = (uint32_t)n; t[1] = (uint32_t)words; t[2] = (uint32_t)rows;
                                        for (u64 d = 0; d < n; d++)
                                            memcpy(t + rows + d * words, (const uint8_t *)(uintptr_t)pull_draws[q + d].pa[0] + p0[12], 4 * words);
                                        ((uint32_t *)((uint8_t *)scratch.contents + pull_draws[q].out_off))[PULL_TABLE_DWORD] = (uint32_t)(t_off - pull_draws[q].out_off);
                                        rj[run_jobs++] = (struct pull_run_job){ (uint32_t)pull_draws[q].out_off, (uint32_t)t_off, (uint32_t)g_off, (uint32_t)n };
                                        pull_draws[q].run = (uint32_t)n;
                                        pull_draws[q].run_off = g_off;
                                        for (u64 d = 1; d < n; d++) pull_draws[q + d].run = PULL_IN_RUN;
                                        atomic_fetch_add(&pull_merge_n[PM_RUNS], 1);
                                        atomic_fetch_add(&pull_merge_n[PM_DRAWS], n);
                                    } else atomic_fetch_add(&pull_merge_n[PM_NO_ROOM], 1);
                                }
                                q += n;
                            }
                        }
                        // VICTORY_METAL_PULL_CULL=count: the ring's last 64 bytes are the counting cells.
                        const int cull_cells = pull_cull() == 2;
                        struct pull_params prm = { (uint32_t)pulled, (uint32_t)(PULL_RING_BYTES - (cull_cells ? 64 : 0)), (uint32_t)pull_ahead(),
                                                   (uint32_t)(n00_count() | cull_cells << 1) };
                        compute_cause = ENC_PASS_PREP;
                        COMPUTE
                        if (compute_dirty) {
                            BR_BAR(BR_BY_PREP_BEFORE, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                            compute_dirty = 0;
                        }
                        if (ed) [compute insertDebugSignpost:[NSString stringWithFormat:@"mesh pull prep of ours, %llu draws", (unsigned long long)pulled]];
                        [compute setComputePipelineState:pull_prep_pipeline()];
                        [compute setBuffer:scratch offset:jobs_off atIndex:0];
                        [compute setBuffer:scratch offset:0 atIndex:1];
                        [compute setBuffer:pull_head_buf offset:0 atIndex:2];
                        [compute setBytes:&prm length:sizeof prm atIndex:3];
                        [compute setBuffer:pull_ring_buf offset:0 atIndex:4];
                        // One thread group: it takes the pass's place in the ring, then each draw's by prefix sums.
                        [compute dispatchThreadgroups:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                        if (run_jobs) {
                            // The runs' sums read the groups the prep just wrote.
                            BR_BAR(BR_BY_PREP_IN, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers]);
                            [compute setComputePipelineState:pull_runs_pipeline()];
                            [compute setBuffer:scratch offset:run_jobs_off atIndex:0];
                            [compute setBuffer:scratch offset:0 atIndex:1];
                            [compute dispatchThreadgroups:MTLSizeMake(run_jobs, 1, 1) threadsPerThreadgroup:MTLSizeMake(PULL_RUN_MAX, 1, 1)];
                        }
                        compute_dirty = 3;
                        RESET_COMPUTE_CACHE();
                        prep_jobs += pulled;
                    }
                }
                // The pass's indirect draws, clamped in one batched compute dispatch before it starts (not the
                // merged ones: `merge_runs` reads their arguments; nor the pulled ones, whose prep reads theirs).
                if (clamped_at && scratch && !ph_in) {
                    u64 n_jobs = 0;
                    for (u64 i = at + len, k = indirect_seen; i < a->words;) {
                        u64 h = w[i], l = (h >> 16) & 0xffff;
                        if (l == 0 || PH_SCAN_END(i, h & 0xffff)) break;
                        if ((h & 0xffff) == K_INDIRECT && l == 17) {
                            if (w[i + 1] != 2 && w[i + 5] && w[i + 2] && !(merge_role && merge_role[k]) && !(pull_ind && pull_ind[k])) n_jobs++;
                            k++;
                        }
                        i += l;
                    }
                    if (n_jobs > 0) {
                        u64 jobs_off = scratch_used;
                        scratch_used += n_jobs * sizeof(struct clamp_job);
                        struct clamp_job *jobs = (struct clamp_job *)((uint8_t *)scratch.contents + jobs_off);
                        u64 ji = 0;
                        for (u64 i = at + len, k = indirect_seen; i < a->words && ji < n_jobs;) {
                            u64 h = w[i], l = (h >> 16) & 0xffff;
                            if (l == 0 || PH_SCAN_END(i, h & 0xffff)) break;
                            if ((h & 0xffff) == K_INDIRECT && l == 17) {
                                const u64 *c = w + i + 1;
                                if (c[0] != 2 && c[4] && c[1] && !(merge_role && merge_role[k]) && !(pull_ind && pull_ind[k])) {
                                    u64 rec_bytes = c[0] >= 4 ? 32 : 20;
                                    u64 out_off = scratch_used;
                                    scratch_used += (c[4] * rec_bytes + 15) & ~15ull;
                                    __unsafe_unretained id<MTLBuffer> inb = OBJ(c[1]);
                                    __unsafe_unretained id<MTLBuffer> cntb = c[5] ? OBJ(c[5]) : nil;
                                    jobs[ji++] = (struct clamp_job){
                                        .in_gpu = inb.gpuAddress + c[2],
                                        .count_gpu = cntb ? (cntb.gpuAddress + c[6]) : 0,
                                        .out_off = (uint32_t)out_off,
                                        .kind = (uint32_t)c[0],
                                        .stride = (uint32_t)c[3],
                                        .records = (uint32_t)c[4],
                                        .counted = c[5] != 0,
                                        .widest = (uint32_t)c[7],
                                        .vertices = (uint32_t)(c[0] >= 4 ? c[8] : c[0] == 0 ? c[9] : 0),
                                        ._pad = 0,
                                    };
                                    clamped_at[k] = out_off;
                                }
                                k++;
                            }
                            i += l;
                        }
                        compute_cause = ENC_PASS_PREP;
                        COMPUTE
                        if (compute_dirty) {
                            BR_BAR(BR_BY_PREP_BEFORE, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                            compute_dirty = 0;
                        }
                        dispatch_clamp_batch(compute, scratch, jobs_off, ji);
                        RESET_COMPUTE_CACHE();
                        prep_jobs += ji;
                    }
                    if (merge_jobs) {
                        prep_jobs += merge_jobs;
                        compute_cause = ENC_PASS_PREP;
                        COMPUTE
                        if (compute_dirty) {
                            BR_BAR(BR_BY_PREP_BEFORE, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                            compute_dirty = 0;
                        }
                        if (ed) [compute insertDebugSignpost:[NSString stringWithFormat:@"merged runs' sums of ours, %llu runs", (unsigned long long)merge_jobs]];
                        [compute setComputePipelineState:merge_runs_pipeline()];
                        [compute setBuffer:scratch offset:merge_jobs_off atIndex:0];
                        [compute setBuffer:scratch offset:0 atIndex:1];
                        [compute dispatchThreadgroups:MTLSizeMake(merge_jobs, 1, 1) threadsPerThreadgroup:MTLSizeMake(MERGE_MAX_RUN, 1, 1)];
                        compute_dirty = 3;
                        RESET_COMPUTE_CACHE();
                    }
                    // GPU-side indirect RECTANGLE_LIST vertex expansion right after clamping.
                    if (rect_scratch && rect_offs) {
                        u64 n_rects_pass = 0;
                        for (u64 i = at + len; i < a->words;) {
                            u64 h = w[i], l = (h >> 16) & 0xffff;
                            if (l == 0 || (h & 0xffff) == K_END_PASS || (h & 0xffff) == K_PASS) break;
                            if ((h & 0xffff) == K_EXPAND_RECTS_INDIRECT && l >= 9) n_rects_pass++;
                            i += l;
                        }
                        if (n_rects_pass > 0) {
                            prep_jobs += n_rects_pass;
                            id<MTLComputePipelineState> ep = expand_rects_pipeline(0);
                            id<MTLComputePipelineState> rp = expand_rects_pipeline(1);
                            compute_cause = ENC_PASS_PREP;
                            COMPUTE
                            BR_BAR(BR_BY_RECTS, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers]);
                            for (u64 i = at + len, k = indirect_seen; i < a->words;) {
                                u64 h = w[i], l = (h >> 16) & 0xffff;
                                if (l == 0 || (h & 0xffff) == K_END_PASS || (h & 0xffff) == K_PASS) break;
                                if ((h & 0xffff) == K_EXPAND_RECTS_INDIRECT && l >= 9) {
                                    // Find the immediately following K_INDIRECT's clamped slot `k` and rewrite once.
                                    u64 group_start = i, group_end = i;
                                    u64 min_max_rects = ~0ull;
                                    uint32_t group_indexed = 0;
                                    while (group_end < a->words) {
                                        u64 gh = w[group_end], gl = (gh >> 16) & 0xffff;
                                        if (gl == 0 || (gh & 0xffff) != K_EXPAND_RECTS_INDIRECT || gl < 9) break;
                                        if (w[group_end + 5] < min_max_rects) min_max_rects = w[group_end + 5];
                                        if ((w[group_end + 1] >> 33) & 1u) group_indexed = 1;
                                        group_end += gl;
                                    }
                                    u64 args_off = (k < indirect) ? clamped_at[k] : 0;
                                    for (u64 gi = group_start; gi < group_end;) {
                                        u64 gl = (w[gi] >> 16) & 0xffff;
                                        const u64 *ro = w + gi + 1;
                                        u64 stride = ro[3] & 0xffffffffu, src_verts = ro[3] >> 32;
                                        u64 max_rects = ro[4], elen = ro[5];
                                        uint32_t is_idx = (uint32_t)((ro[0] >> 33) & 1u);
                                        uint32_t wide_idx = (uint32_t)((ro[0] >> 32) & 1u);
                                        if (elen > 16) elen = 16;
                                        u64 out_b = (max_rects * 6ull * stride + 15) & ~15ull;
                                        u64 out_off = rect_scratch_used;
                                        rect_scratch_used += out_b;
                                        if (rect_prepped < rect_expands) rect_offs[rect_prepped++] = out_off;
                                        if (ep && args_off && ro[1] && (!is_idx || ro[6]) && max_rects > 0 && stride > 0) {
                                            struct rect_expand_params prm = {0};
                                            prm.stride = (uint32_t)stride;
                                            prm.max_rects = (uint32_t)max_rects;
                                            prm.elems_len = (uint32_t)elen;
                                            prm.indexed = is_idx ? (wide_idx ? 2u : 1u) : 0u;
                                            prm.src_verts = (uint32_t)src_verts;
                                            for (u64 ei = 0; ei < elen; ei++) {
                                                u64 ew = ro[8 + ei];
                                                prm.elem_off[ei] = (uint32_t)(ew & 0xffffffffu);
                                                prm.elem_kind[ei] = (uint32_t)((ew >> 32) & 0xffu);
                                                prm.elem_n[ei] = (uint32_t)((ew >> 40) & 0xffu);
                                            }
                                            [compute setComputePipelineState:ep];
                                            [compute setBuffer:scratch offset:args_off atIndex:0];
                                            [compute setBuffer:OBJ(ro[1]) offset:ro[2] atIndex:1];
                                            [compute setBuffer:rect_scratch offset:out_off atIndex:2];
                                            [compute setBytes:&prm length:sizeof(prm) atIndex:3];
                                            [compute setBuffer:(is_idx ? OBJ(ro[6]) : scratch) offset:(is_idx ? ro[7] : 0) atIndex:4];
                                            [compute dispatchThreadgroups:MTLSizeMake((max_rects + 63) / 64, 1, 1)
                                                    threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                                        }
                                        gi += gl;
                                    }
                                    if (rp && args_off && min_max_rects != ~0ull) {
                                        struct rect_rewrite_params rw = { (uint32_t)min_max_rects, group_indexed };
                                        BR_BAR(BR_BY_RECTS, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers]);
                                        [compute setComputePipelineState:rp];
                                        [compute setBuffer:scratch offset:args_off atIndex:0];
                                        [compute setBytes:&rw length:sizeof(rw) atIndex:1];
                                        [compute dispatchThreadgroups:MTLSizeMake(1, 1, 1)
                                                threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
                                        BR_BAR(BR_BY_RECTS, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers]);
                                    }
                                    RESET_COMPUTE_CACHE();
                                    i = group_end;
                                    continue;
                                }
                                if ((h & 0xffff) == K_INDIRECT && l == 17) k++;
                                i += l;
                            }
                        }
                    }
                }
                // VICTORY_METAL_MESH_PULL: the pulled draws' kernels, a dispatch a draw in a concurrent encoder of
                // their own after the prep's (their groups and records are read in fence order). After a prep encoder
                // that waited for `gfence` alone (level 3), this one does too.
                if (pull_n > pull_first) {
                    int in_title = 0;
                    // VICTORY_METAL_PULL_ONE_ENC: into the prep's encoder; its level 3 wait (`prep_gonly`) stays as it is.
                    const int conc_enc = compute && (!serial_compute || compute_conc);
                    const int one_enc = pull_one_enc() && AB_ON("one_enc") && conc_enc && compute_opened == ENC_PASS_PREP;
                    // VICTORY_METAL_PULL_IN_TITLE: into the title's (its dispatches, copies or clears opened it), which waited
                    // for `fence` (not `prep_gonly`).
                    const int may_title = pull_in_title() && conc_enc && compute_opened != ENC_PASS_PREP && !prep_gonly;
                    in_title = may_title && ab2_now;
                    // (In the half without: the kernels' own encoder, next, is timed together with this one, `ap_note`.)
                    if (may_title && !in_title && gt_cur && gt_cur->kind == 0) gt_cur->kern_next = 1;
                    if (in_title) {
                        BR_BAR(BR_BY_PULL, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                        compute_dirty = 0;
                        RESET_COMPUTE_CACHE();
                        atomic_fetch_add(&pull_titled, 1);
                    } else if (one_enc) {
                        BR_BAR(BR_BY_PULL, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                        compute_dirty = 0;
                        RESET_COMPUTE_CACHE();
                        if (gt_cur && gt_cur->kind == 0) gt_cur->cause = ENC_MESH_PULL;
                        atomic_fetch_add(&pull_one, 1);
                    } else {
                        const int was_gonly = prep_gonly;
                        END_COMPUTE
                        if (was_gonly) last_enc = 3;
                        compute_cause = ENC_MESH_PULL;
                        want_conc = 1;
                        COMPUTE
                        want_conc = 0;
                    }
                    atomic_fetch_add(&pull_encs, 1);
                    // (Log only: this pass goes on the run of pulled passes, or begins one.)
                    if (pull_run_broken) pull_run_close();
                    pull_run_broken = 0;
                    pull_run_len++;
                    // What these write may take the place of what an earlier pulled pass's vertex stage reads: the
                    // last pass's (fence 0 always), or with VICTORY_METAL_MESH_PULL_AHEAD the one before the last
                    // (the fence of this pass's parity, which that pass updated; the prep kept this pass's place out
                    // of the last one's). A fence no pass updated since it was last waited for is not waited for.
                    pull_slot = pull_ahead() ? (int)(pull_seq & 1) : 0;
                    pull_seq++;
                    if (pfence_armed[pull_slot]) {
                        [compute waitForFence:pfence[pull_slot]];
                        pfence_armed[pull_slot] = 0;
                        atomic_fetch_add(&pull_waits, 1);
                    }
                    [compute useResource:pull_ring_buf usage:MTLResourceUsageWrite];
                    [compute useResource:scratch usage:MTLResourceUsageRead];
                    // One signpost an encoder (VICTORY_METAL_ERROR_DETAIL), not one a pipeline set.
                    if (ed) [compute insertDebugSignpost:[NSString stringWithFormat:@"mesh pull kernels of ours, %llu draws", (unsigned long long)(pull_n - pull_first)]];
                    ED_POST(compute, "mesh pull kernel (the first)", pull_draws[pull_first].run ? pull_draws[pull_first].pa[11] : pull_draws[pull_first].pa[6]);
                    u64 psets = 0, kernels = 0;
                    #define PULL_PIPE(pd_) ((pd_)->run ? (pd_)->pa[11] : (pd_)->pa[6])
                    // (A draw's heap of 0, `pa[2]` or `pa[3]`: the list had none set, so its program reads none, and
                    // the buffer the kernel before left there stays: whichever kernel that is, in either order.)
                    #define PULL_KERNEL(q_) do { \
                        const struct pull_draw *pd = &pull_draws[(q_)]; \
                        if (pd->run == PULL_IN_RUN) break; /* its run's kernel writes its vertices */ \
                        const u64 *pa = pd->pa; \
                        const u64 pipe_ = PULL_PIPE(pd); \
                        kernels++; \
                        if (cur_cpipe != pipe_) { [compute setComputePipelineState:OBJ(pipe_)]; cur_cpipe = pipe_; psets++; } \
                        if (pa[2] && cur_ch0 != pa[2]) { [compute setBuffer:OBJ(pa[2]) offset:0 atIndex:0]; cur_ch0 = pa[2]; } \
                        if (pa[3] && cur_ch1 != pa[3]) { [compute setBuffer:OBJ(pa[3]) offset:0 atIndex:1]; cur_ch1 = pa[3]; } \
                        if (!cur_ctlab) { [compute setBuffer:tlab offset:pd->toff atIndex:2]; cur_ctlab = 1; } \
                        else [compute setBufferOffset:pd->toff atIndex:2]; \
                        [compute dispatchThreadgroupsWithIndirectBuffer:scratch indirectBufferOffset:(pd->run ? pd->run_off : pd->out_off + 16) \
                                                 threadsPerThreadgroup:MTLSizeMake(pa[8], pa[9], pa[10])]; \
                    } while (0)
                    // VICTORY_METAL_MESH_PULL_SORT: the draws by compute pipeline, the pipelines in the order they
                    // first come and a pipeline's draws in theirs (`pull_next` chains them). A dispatch's record,
                    // groups and arguments are its own draw's (`out_off`, `toff`), and its place in the ring is the
                    // prep's, by the draw's place among the jobs: the order of the dispatches changes neither.
                    // Past PG_MAX pipelines in a pass the draws run in their own order.
                    enum { PG_MAX = 256, PG_HASH = 1024 };
                    int grouped = pull_next != NULL && AB_ON("sort"), pg_n = 0;
                    u64 pg_pipe[PG_MAX];
                    uint32_t pg_head[PG_MAX], pg_tail[PG_MAX];
                    if (grouped) {
                        int16_t pg_at[PG_HASH];
                        memset(pg_at, 0xff, sizeof pg_at);
                        for (u64 q = pull_first; q < pull_n; q++) {
                            if (pull_draws[q].run == PULL_IN_RUN) continue;
                            const u64 pipe = PULL_PIPE(&pull_draws[q]);
                            uint32_t h = (uint32_t)((pipe * 0x9e3779b97f4a7c15ull) >> 54);
                            int g;
                            while ((g = pg_at[h]) >= 0 && pg_pipe[g] != pipe) h = (h + 1) & (PG_HASH - 1);
                            pull_next[q] = ~0u;
                            if (g < 0) {
                                if (pg_n == PG_MAX) { grouped = 0; break; }
                                g = pg_n++;
                                pg_at[h] = (int16_t)g;
                                pg_pipe[g] = pipe;
                                pg_head[g] = (uint32_t)q;
                            } else pull_next[pg_tail[g]] = (uint32_t)q;
                            pg_tail[g] = (uint32_t)q;
                        }
                    }
                    if (grouped) {
                        for (int g = 0; g < pg_n; g++)
                            for (uint32_t q = pg_head[g]; q != ~0u; q = pull_next[q]) PULL_KERNEL(q);
                    } else {
                        for (u64 q = pull_first; q < pull_n; q++) PULL_KERNEL(q);
                    }
                    #undef PULL_KERNEL
                    atomic_fetch_add(&pull_psets, psets);
                    atomic_fetch_add(&pull_psets_ab[ab_now], psets);
                    atomic_fetch_add(&pull_merge_n[PM_KERNELS], kernels);
                    if (in_title) {
                        // (The title's record stays its own; `pr_lines` know no time for these draws.)
                        if (gt_cur && gt_cur->kind == 0) gt_cur->kern += (uint32_t)kernels;
                    } else if (gt_cur && gt_cur->kind == 0) {
                        // (Its time goes by the first kernel's pipeline in the "gpu by compute pipeline" lines.)
                        gt_cur->pull = (uint32_t)(pull_n - pull_first);
                        gt_cur->calls = (uint32_t)kernels;
                        gt_cur->pipe = PULL_PIPE(&pull_draws[pull_first]);
                        gt_cur->tx = (uint32_t)pull_draws[pull_first].pa[8]; gt_cur->ty = (uint32_t)pull_draws[pull_first].pa[9];
                        gt_cur->tz = (uint32_t)pull_draws[pull_first].pa[10];
                        for (u64 q = pull_first; pr_lines && q < pull_n; q++) pr_lines[q].enc = (int32_t)(gt_cur - gt_rec);
                    }
                    #undef PULL_PIPE
                    compute_dirty = 3;
                }
                #undef PH_SCAN_END
                END_COMPUTE
                if (mp_join && render) {
                    // (Were a compute encoder opened above after all, the pass before is ended and this one
                    // begins as any other.)
                    atomic_fetch_add(&mp_merged, 1);
                    if (bpx_cont) {
                        atomic_fetch_add(&bpx_one, 1);
                        if (o[48] * o[49] >= 300000) atomic_fetch_add(&bpx_one_big, 1);
                    }
                    break;
                }
                MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor renderPassDescriptor];
                static const MTLLoadAction loads[3] = {MTLLoadActionLoad, MTLLoadActionClear, MTLLoadActionDontCare};
                static const MTLStoreAction stores[2] = {MTLStoreActionStore, MTLStoreActionDontCare};
                for (int i = 0; i < 8; i++) {
                    const u64 *c = o + 5 * i;
                    if (!c[0]) continue;
                    __unsafe_unretained MTLRenderPassColorAttachmentDescriptor *d = pass.colorAttachments[i];
                    __unsafe_unretained id<MTLTexture> ct = TOBJ(c[0]);
                    d.texture = ct;
                    d.level = c[1] & 0xffff;
                    // A 3D texture's slices are its depth planes.
                    if (ct.textureType == MTLTextureType3D) d.depthPlane = c[1] >> 16 & 0xffff;
                    else d.slice = c[1] >> 16 & 0xffff;
                    d.loadAction = loads[(c[2] & 0xff) % 3];
                    d.storeAction = stores[(c[2] >> 8 & 0xff) % 2];
                    d.clearColor = MTLClearColorMake(as_float(c[3]), as_float(c[3] >> 32), as_float(c[4]), as_float(c[4] >> 32));
                }
                const u64 *dp = o + 40, *st = o + 44;
                if (dp[0]) {
                    __unsafe_unretained MTLRenderPassDepthAttachmentDescriptor *da = pass.depthAttachment;
                    da.texture = TOBJ(dp[0]);
                    da.level = dp[1] & 0xffff;
                    da.slice = dp[1] >> 16 & 0xffff;
                    da.loadAction = loads[(dp[2] & 0xff) % 3];
                    da.storeAction = stores[(dp[2] >> 8 & 0xff) % 2];
                    da.clearDepth = as_float(dp[3]);
                }
                if (st[0]) {
                    __unsafe_unretained MTLRenderPassStencilAttachmentDescriptor *sa = pass.stencilAttachment;
                    sa.texture = TOBJ(st[0]);
                    sa.level = st[1] & 0xffff;
                    sa.slice = st[1] >> 16 & 0xffff;
                    sa.loadAction = loads[(st[2] & 0xff) % 3];
                    sa.storeAction = stores[(st[2] >> 8 & 0xff) % 2];
                    sa.clearStencil = (uint32_t)st[3];
                }
                // A pass with no attachment (rasterizing for its side effects)
                // needs its size and sample count given.
                pass.renderTargetWidth = o[48];
                pass.renderTargetHeight = o[49];
                pass.defaultRasterSampleCount = o[50] ? o[50] : 1;
                // VICTORY_METAL_TILE16: a small pass's tiles.
                if (tile16_max() && o[48] * o[49] <= tile16_max() && ab_for("tile16")) {
                    pass.tileWidth = 16;
                    pass.tileHeight = 16;
                    atomic_fetch_add(&tile16_passes, 1);
                }
                if (o[51] > 1) pass.renderTargetArrayLength = o[51];
                if (mesh_count_on()) { // what it loads and stores (`pa_say`)
                    for (int i = 0; i < 8; i++)
                        if (o[5 * i]) pa_note(pass.colorAttachments[i].texture, pass.colorAttachments[i].loadAction, pass.colorAttachments[i].storeAction, o[48], o[49], o[51], 0, 0);
                    if (dp[0]) pa_note(pass.depthAttachment.texture, pass.depthAttachment.loadAction, pass.depthAttachment.storeAction, o[48], o[49], o[51], 1, 0);
                    if (st[0]) pa_note(pass.stencilAttachment.texture, pass.stencilAttachment.loadAction, pass.stencilAttachment.storeAction, o[48], o[49], o[51], 1, 1);
                }
                if (gt_sb && gt_n < GT_MAX) {
                    pass.sampleBufferAttachments[0].sampleBuffer = gt_sb;
                    pass.sampleBufferAttachments[0].startOfVertexSampleIndex = GT_AT(gt_n);
                    pass.sampleBufferAttachments[0].endOfFragmentSampleIndex = GT_AT(gt_n) + 1;
                    if (gt_q == 4) {
                        pass.sampleBufferAttachments[0].endOfVertexSampleIndex = GT_AT(gt_n) + 2;
                        pass.sampleBufferAttachments[0].startOfFragmentSampleIndex = GT_AT(gt_n) + 3;
                    }
                    gt_cur = &gt_rec[gt_n++]; memset(gt_cur, 0, sizeof *gt_cur);
                    gt_cur->kind = 1; gt_cur->w = (uint32_t)o[48]; gt_cur->h = (uint32_t)o[49];
                    gt_cur->prep = (uint32_t)(prep_jobs < 0xffffffffull ? prep_jobs : 0xffffffffull);
                    gt_cur->cont = bpx_cont ? (prep_jobs ? 2 : 1) : 0;
                    // Attachments loaded (load code 0, Load) and stored (store code 0, Store): 8 colours, depth, stencil.
                    for (int q = 0; q < 10; q++) {
                        const u64 *at = q < 8 ? o + 5 * q : q == 8 ? o + 40 : o + 44;
                        if (!at[0]) continue;
                        if ((at[2] & 0xff) % 3 == 0) gt_cur->loads++;
                        if ((at[2] >> 8 & 0xff) % 2 == 0) gt_cur->stores++;
                    }
                } else {
                    gt_cur = NULL;
                    if (gt_sb) gt_untimed++;
                }
                if (bpx_cont) {
                    atomic_fetch_add(&bpx_one, 1);
                    if (prep_jobs) atomic_fetch_add(&bpx_one_prep, 1);
                    if (o[48] * o[49] >= 300000) atomic_fetch_add(&bpx_one_big, 1);
                }
                render = [commands renderCommandEncoderWithDescriptor:pass];
                if (!render) { ok = 0; break; }
                if (ed) render.label = [NSString stringWithFormat:@"render %u (%llux%llu)", ed_n++, (unsigned long long)o[48], (unsigned long long)o[49]];
                if (shot_dir()) shot_note_pass(pass);
                RESET_RENDER_CACHE();
                pull_vb = 0; pull_pass = 0;
                mp_vp = 0; mp_sc = 0;
                if (after_gonly) {
                    // Level 3: the geometry after this pass's prep (which waited for the compute and blit work
                    // before the pass before), the fragment stage after the pass before.
                    [render waitForFence:gfence beforeStages:MTLRenderStageVertex | MTLRenderStageObject | MTLRenderStageMesh];
                    [render waitForFence:fence beforeStages:MTLRenderStageFragment];
                    atomic_fetch_add(&rr_frag_waits, 1);
                } else if (rr_frag_wait && last_enc == 3 && (rr_frag_wait >= 2 || !bar_since_render)) {
                    // Level 3: the geometry still after the compute and blit work before the pass before (done
                    // already, mostly), which levels 1 and 2 leave unordered.
                    if (g3) [render waitForFence:gfence beforeStages:MTLRenderStageVertex | MTLRenderStageObject | MTLRenderStageMesh];
                    [render waitForFence:fence beforeStages:MTLRenderStageFragment];
                    atomic_fetch_add(&rr_frag_waits, 1);
                } else [render waitForFence:fence beforeStages:ALL_RENDER];
                after_gonly = 0;
                bar_since_render = 0;
                pass_w = o[48];
                pass_h = o[49];
                break;
            }
            case K_END_PASS:
                if (have_cur) { memcpy(prev_begin, cur_begin, sizeof prev_begin); adj = 1; }
                bpx_open = 0;
                // (VICTORY_METAL_PASS_HOIST: the next pass is of the open group, as its first pass found.)
                if (mp_level && render && have_cur
                    && (at < ph_end || mp_continues(w, a->words, at + len, cur_begin, mp_vp, mp_sc, mp_level))) {
                    mp_next = 1; // the next K_PASS goes on in this encoder
                    rect_expanded_next = 0;
                    break;
                }
                END_RENDER
                break;
            case K_RENDER_PIPELINE:
                if (len != 3 || !render) { ok = 0; break; }
                if (gt_cur && gt_cur->kind == 1 && !gt_cur->pipe) gt_cur->pipe = o[0];
                if (gt_cur && gt_cur->kind == 1 && gt_cur->lastp != o[0]) { gt_cur->pchg++; gt_cur->lastp = o[0]; }
                if (cur_rpipe != o[0]) {
                    cur_rrun = rb_now ? rb_swap(o[0]) : o[0];
                    [render setRenderPipelineState:OBJ(cur_rrun)];
                    cur_rpipe = o[0];
                    ED_POST(render, "draws", o[0]);
                }
                if (cur_rdstate != o[1]) { [render setDepthStencilState:o[1] ? OBJ(o[1]) : default_depth]; cur_rdstate = o[1]; }
                break;
            case K_RASTER:
                if (len != 8 || !render) { ok = 0; break; }
                if (!cur_has_raster || memcmp(cur_raster, o, sizeof(cur_raster)) != 0) {
                    memcpy(cur_raster, o, sizeof(cur_raster));
                    cur_has_raster = 1;
                    [render setCullMode:(MTLCullMode)o[0]];
                    [render setFrontFacingWinding:(MTLWinding)o[1]];
                    [render setTriangleFillMode:(MTLTriangleFillMode)o[2]];
                    [render setDepthBias:as_float(o[3]) slopeScale:as_float(o[4]) clamp:as_float(o[5])];
                    [render setDepthClipMode:(MTLDepthClipMode)o[6]];
                }
                break;
            case K_VIEWPORTS: {
                if (len < 2 || !render || len != 2 + 3 * o[0] || o[0] > 16) { ok = 0; break; }
                MTLViewport v[16];
                for (u64 i = 0; i < o[0]; i++) {
                    const u64 *x = o + 1 + 3 * i;
                    v[i] = (MTLViewport){as_float(x[0]), as_float(x[0] >> 32), as_float(x[1]), as_float(x[1] >> 32),
                                         as_float(x[2]), as_float(x[2] >> 32)};
                }
                [render setViewports:v count:o[0]];
                mp_vp = 1;
                break;
            }
            case K_SCISSORS: {
                if (len < 2 || !render || len != 2 + 2 * o[0] || o[0] > 16) { ok = 0; break; }
                MTLScissorRect r[16];
                for (u64 i = 0; i < o[0]; i++) {
                    const u64 *x = o + 1 + 2 * i;
                    NSUInteger sx = (NSUInteger)(x[0] & 0xffffffff), sy = (NSUInteger)(x[0] >> 32);
                    NSUInteger sw = (NSUInteger)(x[1] & 0xffffffff), sh = (NSUInteger)(x[1] >> 32);
                    if (pass_w && sx > pass_w) sx = pass_w;
                    if (pass_h && sy > pass_h) sy = pass_h;
                    if (pass_w && sx + sw > pass_w) sw = pass_w - sx;
                    if (pass_h && sy + sh > pass_h) sh = pass_h - sy;
                    r[i] = (MTLScissorRect){sx, sy, sw, sh};
                }
                [render setScissorRects:r count:o[0]];
                mp_sc = 1;
                break;
            }
            case K_BLEND_COLOR:
                if (len != 3 || !render) { ok = 0; break; }
                if (!cur_has_blend || cur_blend[0] != o[0] || cur_blend[1] != o[1]) {
                    cur_blend[0] = o[0]; cur_blend[1] = o[1]; cur_has_blend = 1;
                    [render setBlendColorRed:as_float(o[0]) green:as_float(o[0] >> 32) blue:as_float(o[1]) alpha:as_float(o[1] >> 32)];
                }
                break;
            case K_STENCIL_REF:
                if (len != 3 || !render) { ok = 0; break; }
                if (!cur_has_sref || cur_sref[0] != o[0] || cur_sref[1] != o[1]) {
                    cur_sref[0] = o[0]; cur_sref[1] = o[1]; cur_has_sref = 1;
                    [render setStencilFrontReferenceValue:(uint32_t)o[0] backReferenceValue:(uint32_t)o[1]];
                }
                break;
            case K_MARGS:
                if (len != 10) ok = 0;
                break;
            case K_PARGS:
                if (len != 17) ok = 0;
                pargs_pending = 1;
                break;
            case K_ARGS: {
                if (len != 6 || !render) { ok = 0; break; }
                if (o[0] < 4) last_args[o[0]] = o;
                const void *bytes = (const void *)(uintptr_t)o[1];
                int use_tlab = (tlab_ptr && o[2] && tlab_used + o[2] <= tlab_cap);
                u64 toff = 0;
                if (use_tlab) {
                    toff = tlab_used;
                    memcpy(tlab_ptr + toff, bytes, o[2]);
                    tlab_used += (o[2] + 15) & ~15ull;
                }
                switch (o[0]) {
                case 0:
                    pull_vb = 0; // (the pulled draws' ring address was at buffer 2)
                    if (o[3] && cur_rh[0][0] != o[3]) { [render setVertexBuffer:OBJ(o[3]) offset:0 atIndex:0]; cur_rh[0][0] = o[3]; }
                    if (o[4] && cur_rh[0][1] != o[4]) { [render setVertexBuffer:OBJ(o[4]) offset:0 atIndex:1]; cur_rh[0][1] = o[4]; }
                    if (use_tlab) {
                        if (!cur_rtlab[0]) { [render setVertexBuffer:tlab offset:toff atIndex:2]; cur_rtlab[0] = 1; }
                        else [render setVertexBufferOffset:toff atIndex:2];
                    } else { [render setVertexBytes:bytes length:o[2] atIndex:2]; cur_rtlab[0] = 0; }
                    break;
                case 1:
                    if (o[3] && cur_rh[1][0] != o[3]) { [render setFragmentBuffer:OBJ(o[3]) offset:0 atIndex:0]; cur_rh[1][0] = o[3]; }
                    if (o[4] && cur_rh[1][1] != o[4]) { [render setFragmentBuffer:OBJ(o[4]) offset:0 atIndex:1]; cur_rh[1][1] = o[4]; }
                    if (use_tlab) {
                        if (!cur_rtlab[1]) { [render setFragmentBuffer:tlab offset:toff atIndex:2]; cur_rtlab[1] = 1; }
                        else [render setFragmentBufferOffset:toff atIndex:2];
                    } else { [render setFragmentBytes:bytes length:o[2] atIndex:2]; cur_rtlab[1] = 0; }
                    break;
                case 2:
                    if (o[3] && cur_rh[2][0] != o[3]) { [render setMeshBuffer:OBJ(o[3]) offset:0 atIndex:0]; cur_rh[2][0] = o[3]; }
                    if (o[4] && cur_rh[2][1] != o[4]) { [render setMeshBuffer:OBJ(o[4]) offset:0 atIndex:1]; cur_rh[2][1] = o[4]; }
                    if (use_tlab) {
                        if (!cur_rtlab[2]) { [render setMeshBuffer:tlab offset:toff atIndex:2]; cur_rtlab[2] = 1; }
                        else [render setMeshBufferOffset:toff atIndex:2];
                    } else { [render setMeshBytes:bytes length:o[2] atIndex:2]; cur_rtlab[2] = 0; }
                    break;
                case 3:
                    if (o[3] && cur_rh[3][0] != o[3]) { [render setObjectBuffer:OBJ(o[3]) offset:0 atIndex:0]; cur_rh[3][0] = o[3]; }
                    if (o[4] && cur_rh[3][1] != o[4]) { [render setObjectBuffer:OBJ(o[4]) offset:0 atIndex:1]; cur_rh[3][1] = o[4]; }
                    if (use_tlab) {
                        if (!cur_rtlab[3]) { [render setObjectBuffer:tlab offset:toff atIndex:2]; cur_rtlab[3] = 1; }
                        else [render setObjectBufferOffset:toff atIndex:2];
                    } else { [render setObjectBytes:bytes length:o[2] atIndex:2]; cur_rtlab[3] = 0; }
                    break;
                default:
                    ok = 0;
                }
                break;
            }
            case K_DRAW:
                if (len != 6 || !render) { ok = 0; break; }
                render_dirty = 1;
                [render drawPrimitives:(MTLPrimitiveType)o[0] vertexStart:o[1] vertexCount:o[2] instanceCount:o[3] baseInstance:o[4]];
                break;
            case K_DRAW_INDEXED:
                if (len != 9 || !render) { ok = 0; break; }
                render_dirty = 1;
                [render drawIndexedPrimitives:(MTLPrimitiveType)o[0] indexCount:o[1]
                                    indexType:o[2] ? MTLIndexTypeUInt32 : MTLIndexTypeUInt16
                                  indexBuffer:OBJ(o[3]) indexBufferOffset:o[4]
                                instanceCount:o[5] baseVertex:(NSInteger)o[6] baseInstance:o[7]];
                break;
            case K_UPLOAD:
                atomic_fetch_add(&cmd_upload, 1);
                if (len != 14) { ok = 0; break; }
                BLIT
                [blit copyFromBuffer:OBJ(o[0]) sourceOffset:o[1] sourceBytesPerRow:o[2] sourceBytesPerImage:o[3]
                          sourceSize:MTLSizeMake(o[10], o[11], o[12]) toTexture:TOBJ(o[4]) destinationSlice:o[6]
                    destinationLevel:o[5] destinationOrigin:MTLOriginMake(o[7], o[8], o[9])];
                break;
            case K_COPY_TEXTURE:
                atomic_fetch_add(&cmd_copytex, 1);
                if (len != 16) { ok = 0; break; }
                BLIT
                [blit copyFromTexture:TOBJ(o[0]) sourceSlice:o[1] sourceLevel:o[2] sourceOrigin:MTLOriginMake(o[3], o[4], o[5])
                           sourceSize:MTLSizeMake(o[6], o[7], o[8]) toTexture:TOBJ(o[9]) destinationSlice:o[10]
                     destinationLevel:o[11] destinationOrigin:MTLOriginMake(o[12], o[13], o[14])];
                break;
            case K_DOWNLOAD:
                atomic_fetch_add(&cmd_download, 1);
                if (len != 14) { ok = 0; break; }
                BLIT
                [blit copyFromTexture:TOBJ(o[0]) sourceSlice:o[2] sourceLevel:o[1] sourceOrigin:MTLOriginMake(o[3], o[4], o[5])
                           sourceSize:MTLSizeMake(o[6], o[7], o[8]) toBuffer:OBJ(o[9]) destinationOffset:o[10]
               destinationBytesPerRow:o[11] destinationBytesPerImage:o[12]];
                break;
            case K_VERTEX_BUFFERS: {
                if (len < 2 || !render || len != 2 + 4 * o[0]) { ok = 0; break; }
                for (u64 i = 0; i < o[0]; i++) {
                    const u64 *b = o + 1 + 4 * i;
                    [render setVertexBuffer:OBJ(b[1]) offset:b[2] attributeStride:b[3] atIndex:6 + b[0]];
                }
                break;
            }
            case K_DRAW_GEOMETRY: {
                if (len != 11 || !render) { ok = 0; break; }
                uint32_t count = (uint32_t)o[2], instances = (uint32_t)o[3];
                uint32_t vertices = (uint32_t)o[7], prims = (uint32_t)o[8];
                if (!count || !instances || !vertices || !prims) break;
                // {count, instances, first, base instance} drawn, {count,
                // instances, first index, base vertex, base instance} indexed.
                uint32_t args[5] = {count, instances, (uint32_t)o[4], (uint32_t)(o[0] ? o[5] : o[6]), (uint32_t)(o[0] ? o[6] : 0)};
                struct draw_info info = {
                    .index_type = (uint16_t)o[0], .topology = 3,
                    .primitives_per_mesh_group = (uint16_t)prims, .object_group_vertices = (uint16_t)vertices,
                    .mesh_group_primitives = (uint16_t)prims, .geometry_instances = (uint16_t)(o[9] ? o[9] : 1),
                    .index_buffer = o[1],
                };
                [render setObjectBytes:args length:sizeof(args) atIndex:4];
                [render setObjectBytes:&info length:sizeof(info) atIndex:5];
                [render setMeshBytes:&info length:sizeof(info) atIndex:5];
                render_dirty = 1;
                [render drawMeshThreadgroups:MTLSizeMake((count + vertices - 1) / vertices, instances, 1)
                 threadsPerObjectThreadgroup:MTLSizeMake(vertices, 1, 1)
                   threadsPerMeshThreadgroup:MTLSizeMake(prims, 1, 1)];
                if (mq_on) mq_note(MQ_DIRECT, (u64)((count + vertices - 1) / vertices) * instances, prims);
                break;
            }
            case K_DRAW_MESH: {
                if (len != 7 || !render) { ok = 0; break; }
                const u64 dk = dmesh_seen++;
                {
                    // VICTORY_METAL_MESH_PULL: as for an indirect draw (K_INDIRECT).
                    const int was_pulled = pargs_pending;
                    pargs_pending = 0;
                    if (pull_dir && dk < dmesh && pull_dir[dk] > 0) {
                        PULL_DRAW(&pull_draws[pull_dir[dk] - 1]);
                        break;
                    }
                    if (pull_dir && dk < dmesh && pull_dir[dk] < 0) break; // no group: nothing to draw
                    if (was_pulled) { atomic_fetch_add(&pull_unplaced, 1); break; }
                }
                if (dm_role && dk < dmesh && dm_role[dk] < 0) break; // drawn by its run's merged draw
                if (dm_role && dk < dmesh && dm_role[dk] > 0) {
                    struct merge_run *mr = &merge_runs[dm_role[dk] - 1];
                    u64 table = scratch.gpuAddress + mr->table_off;
                    for (int st = 1; st <= 2; st++) {
                        const u64 *m = mr->margs[st];
                        if (m) merge_bind(render, st, tlab, tlab_ptr, &tlab_used, tlab_cap, cur_rtlab, cur_rh,
                                          (const void *)(uintptr_t)m[1], m[2], m[3], m[4], m[7], table);
                    }
                    [render useResource:scratch usage:MTLResourceUsageRead stages:MTLRenderStageMesh | MTLRenderStageFragment];
                    [render setRenderPipelineState:OBJ(mr->pipeline)];
                    if (mr->groups)
                        [render drawMeshThreadgroups:MTLSizeMake(mr->groups, 1, 1)
                         threadsPerObjectThreadgroup:MTLSizeMake(1, 1, 1)
                           threadsPerMeshThreadgroup:MTLSizeMake(o[3], o[4], o[5])];
                    if (mq_on) mq_note(MQ_MERGED, mr->groups, o[3] * o[4] * o[5]);
                    // Back to the title's pipeline and the last draw's arguments, for what follows.
                    if (cur_rpipe) [render setRenderPipelineState:OBJ(cur_rrun)];
                    for (int st = 1; st <= 2; st++) {
                        const u64 *la = last_args[st];
                        if (la) merge_bind(render, st, tlab, tlab_ptr, &tlab_used, tlab_cap, cur_rtlab, cur_rh,
                                           (const void *)(uintptr_t)la[1], la[2], la[3], la[4], ~0ull, 0);
                    }
                    render_dirty = 1;
                    break;
                }
                render_dirty = 1;
                [render drawMeshThreadgroups:MTLSizeMake(o[0], o[1], o[2])
                 threadsPerObjectThreadgroup:MTLSizeMake(1, 1, 1)
                   threadsPerMeshThreadgroup:MTLSizeMake(o[3], o[4], o[5])];
                if (mq_on) mq_note(MQ_DIRECT, o[0] * o[1] * o[2], o[3] * o[4] * o[5]);
                break;
            }
            case K_WIRE_RESOLVE: {
                // VICTORY_WIRE_OVERLAY: the upscaled output darkened by the wires' coverage.
                if (len != 7) { ok = 0; break; }
                if (!o[0] || !o[1]) break;
                compute_cause = ENC_CLEAR_UAV;
                COMPUTE
                if (compute_dirty) [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures];
                RESET_COMPUTE_CACHE();
                if (wire_resolve(compute, TOBJ(o[0]), TOBJ(o[1]), o)) compute_dirty = 0;
                break;
            }
            case K_SYNC_DEPTH: {
                if (len != 6) { ok = 0; break; }
                u64 mode = o[0], w = o[3], h = o[4];
                if (!o[1] || !o[2] || !w || !h) break;
                if (mode < 6) {
                    atomic_fetch_add(&sync_depth_n[mode], 1);
                    atomic_fetch_add(&sync_depth_bytes, w * h * (mode <= 1 ? 2 : mode <= 3 ? 4 : 1));
                }
                if (mode == 1 || mode == 3 || mode == 5) {
                    // Depth/stencil -> color uint twin: compute read of depth/stencil is valid on Metal.
                    u64 pidx = mode == 1 ? 1 : (mode == 3 ? 2 : 3);
                    __unsafe_unretained id<MTLComputePipelineState> sp = sync_depth_pipeline(pidx);
                    if (!sp) break;
                    compute_cause = ENC_DEPTH_SYNC;
                    COMPUTE
                    if (compute_dirty) BR_BAR(BR_BY_DEPTH, [compute memoryBarrierWithScope:MTLBarrierScopeTextures]);
                    [compute setComputePipelineState:sp];
                    cur_cpipe = 0;
                    [compute setTexture:TOBJ(o[1]) atIndex:0];
                    [compute setTexture:TOBJ(o[2]) atIndex:1];
                    [compute dispatchThreadgroups:MTLSizeMake((w + 7) / 8, (h + 7) / 8, 1)
                            threadsPerThreadgroup:MTLSizeMake(8, 8, 1)];
                    BR_BAR(BR_BY_DEPTH, [compute memoryBarrierWithScope:MTLBarrierScopeTextures]);
                } else if (mode == 0 || mode == 2 || mode == 4) {
                    // Color uint twin -> depth/stencil: use blit via scratch buffer (Apple Silicon forbids
                    // compute shader writes directly to depth/stencil pixel formats).
                    __unsafe_unretained id<MTLTexture> sv = TOBJ(o[1]);
                    __unsafe_unretained id<MTLTexture> dv = TOBJ(o[2]);
                    __unsafe_unretained id<MTLTexture> st = sv.parentTexture ?: sv;
                    NSUInteger sl = sv.parentTexture ? sv.parentRelativeLevel : 0;
                    NSUInteger ss = sv.parentTexture ? sv.parentRelativeSlice : 0;
                    __unsafe_unretained id<MTLTexture> dt = dv.parentTexture ?: dv;
                    NSUInteger dl = dv.parentTexture ? dv.parentRelativeLevel : 0;
                    NSUInteger ds = dv.parentTexture ? dv.parentRelativeSlice : 0;
                    MTLPixelFormat dfmt = dt.pixelFormat;
                    MTLBlitOption bopt = MTLBlitOptionNone;
                    if (dfmt == MTLPixelFormatDepth32Float_Stencil8) {
                        bopt = (mode == 4) ? MTLBlitOptionStencilFromDepthStencil : MTLBlitOptionDepthFromDepthStencil;
                    }
                    if (mode == 0 && dfmt != MTLPixelFormatDepth16Unorm) {
                        // Upgraded D16 -> Depth32Float / Depth32Float_Stencil8: expand u16 to float32 in scratch.
                        __unsafe_unretained id<MTLComputePipelineState> sp = sync_depth_pipeline(0);
                        u64 bpr = ((w * 4) + 255ull) & ~255ull;
                        u64 bytes = bpr * h;
                        id<MTLBuffer> scratch = sp ? sync_depth_scratch_buf(bytes) : nil;
                        if (!scratch) break;
                        uint32_t stride = (uint32_t)(bpr / 4);
                        compute_cause = ENC_DEPTH_SYNC;
                        COMPUTE
                        if (compute_dirty) BR_BAR(BR_BY_DEPTH, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                        [compute setComputePipelineState:sp];
                        RESET_COMPUTE_CACHE();
                        [compute setTexture:sv atIndex:0];
                        [compute setBuffer:scratch offset:0 atIndex:0];
                        [compute setBytes:&stride length:sizeof(stride) atIndex:1];
                        [compute dispatchThreadgroups:MTLSizeMake((w + 7) / 8, (h + 7) / 8, 1)
                                threadsPerThreadgroup:MTLSizeMake(8, 8, 1)];
                        BLIT
                        [blit copyFromBuffer:scratch sourceOffset:0 sourceBytesPerRow:bpr sourceBytesPerImage:bytes
                                  sourceSize:MTLSizeMake(w, h, 1)
                                   toTexture:dt destinationSlice:ds destinationLevel:dl
                           destinationOrigin:MTLOriginMake(0, 0, 0) options:bopt];
                    } else {
                        u64 bpp = (mode == 0) ? 2 : (mode == 2 ? 4 : 1);
                        u64 bpr = ((w * bpp) + 255ull) & ~255ull;
                        u64 bytes = bpr * h;
                        id<MTLBuffer> scratch = sync_depth_scratch_buf(bytes);
                        if (!scratch) break;
                        BLIT
                        [blit copyFromTexture:st sourceSlice:ss sourceLevel:sl
                                 sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(w, h, 1)
                                     toBuffer:scratch destinationOffset:0
                         destinationBytesPerRow:bpr destinationBytesPerImage:bytes];
                        [blit copyFromBuffer:scratch sourceOffset:0 sourceBytesPerRow:bpr sourceBytesPerImage:bytes
                                  sourceSize:MTLSizeMake(w, h, 1)
                                   toTexture:dt destinationSlice:ds destinationLevel:dl
                           destinationOrigin:MTLOriginMake(0, 0, 0) options:bopt];
                    }
                }
                break;
            }
            case K_AMBIENT: {
                if (len != 10) { ok = 0; break; }
                __unsafe_unretained id<MTLComputePipelineState> ap = ambient_pipeline(o[0]);
                if (!ap || !ambient_cells || !ambient_points || !o[4] || !o[5] || !o[6]) break;
                static const MTLSize tgs[8] = {
                    {8, 4, 1}, {1, 1, 1}, {8, 4, 1}, {8, 2, 1}, {8, 8, 1}, {8, 8, 2}, {8, 8, 1}, {1, 1, 1}
                };
                // VICTORY_METAL_AMBIENT_OPT (`ambient_opt`; as before without it). depth: a gather of the whole
                // 160 x 90 (20 x 45 groups of 8x2) keeps its depth, and the shading pass right after it in the stream,
                // with the same depth view and constants, reads it there (`ambient_gathered`).
                // VICTORY_METAL_LIGHT_EVERY: decided at the placing, which the gathering follows.
                if (light_every() && (o[0] == 2 || o[0] == 3)) {
                    if (o[0] == 2) {
                        const uint32_t *c = (const uint32_t *)(uintptr_t)o[7];
                        const uint32_t of[4] = {o[8] >= 36 ? c[3] : 0, o[8] >= 36 ? c[4] : 0, o[8] >= 36 ? c[7] : 0, o[8] >= 36 ? c[8] : 0};
                        light_last.now = AB_ON("light2") && light_last.depth && light_last.in + 1 == atomic_load(&present_no) &&
                            memcmp(of, light_last.of, sizeof of) == 0;
                        memcpy(light_last.of, of, sizeof of);
                    } else atomic_fetch_add(&light_n[light_last.now], 1);
                    if (light_last.now) { ambient_gathered = NULL; break; }
                    if (o[0] == 3) light_last.in = atomic_load(&present_no);
                }
                MTLSize ag = MTLSizeMake(o[4], o[5], o[6]), at_ = tgs[o[0]];
                const int store_depth = ambient_depth && o[0] == 3 && o[2] && o[4] == 20 && o[5] == 45 && o[6] == 1;
                const int late = o[0] == 4 && light_last.now; // shaded with the points of the frame before
                const int use_depth = late ? ambient_depth && light_last.depth && o[2] : ambient_depth && o[0] == 4 && ambient_gathered && o == ambient_gathered + 10 &&
                    o[2] == ambient_gathered[2] && o[8] && o[8] == ambient_gathered[8] &&
                    !memcmp((const void *)(uintptr_t)o[7], (const void *)(uintptr_t)ambient_gathered[7], o[8]);
                if (o[0] == 3) light_last.depth = store_depth;
                if (o[0] == 4) light_last.now = 0;
                ambient_gathered = store_depth ? o : NULL;
                if (store_depth) ap = ambient_cached_gather;
                if (use_depth) ap = ambient_cached_raise;
                if (o[0] == 3 && (ambient_opt() & AO_G84)) {
                    // The stream counts 8x2 groups: the same threads in 8x4 ones (the kernel checks its bounds).
                    ag.height = (ag.height * 2 + 3) / 4;
                    at_ = MTLSizeMake(8, 4, 1);
                } else if (o[0] == 4 && ambient_large_groups) {
                    // The stream counts 8x8 groups: 4x4 of them a group.
                    ag.width = (ag.width + 3) / 4;
                    ag.height = (ag.height + 3) / 4;
                    at_ = MTLSizeMake(32, 32, 1);
                }
                compute_cause = ENC_CLEAR_UAV;
                COMPUTE
                if (compute_dirty) BR_BAR(BR_BY_AMBIENT, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                [compute setComputePipelineState:ap];
                RESET_COMPUTE_CACHE();
                [compute setBuffer:ambient_cells offset:0 atIndex:0];
                [compute setBuffer:ambient_points offset:0 atIndex:1];
                [compute setBytes:(const void *)(uintptr_t)o[7] length:o[8] atIndex:2];
                if (o[1]) [compute setTexture:TOBJ(o[1]) atIndex:0];
                if (o[2]) [compute setTexture:TOBJ(o[2]) atIndex:1];
                if (o[3]) [compute setTexture:TOBJ(o[3]) atIndex:2];
                if (store_depth || use_depth) [compute setBuffer:ambient_depth offset:0 atIndex:3];
                [compute dispatchThreadgroups:ag threadsPerThreadgroup:at_];
                BR_BAR(BR_BY_AMBIENT, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                compute_dirty = 0;
                break;
            }
            case K_UPSCALE: {
                if (len != 8) { ok = 0; break; }
                const uint32_t *uc = (const uint32_t *)(uintptr_t)o[5];
                if (!uc || o[6] < 64 || !o[0] || !o[1] || !o[2] || !o[4]) break;
                id<MTLTexture> ucolor = TOBJ(o[0]), udepth = TOBJ(o[1]), umotion = TOBJ(o[2]), uout = TOBJ(o[4]);
                id<MTLTexture> uexposure = o[3] ? TOBJ(o[3]) : nil;
                id<MTLTexture> uscratch = nil;
                id<MTLFXTemporalScaler> us = upscale_scaler(ucolor, udepth, umotion, uout, uc, &uscratch);
                // Without an upscaler (being made, or refused): the plain enlargement of the title's picture.
                id<MTLComputePipelineState> up = upscale_pipeline(uout.pixelFormat, us == nil);
                if (!up) break;
                union { uint32_t u; float f; } uf[11];
                for (int i = 0; i < 11; i++) uf[i].u = uc[i];
                if (us) {
                    id<MTLTexture> uread = ucolor;
                    if (up_clamp_on() || up_clamp_counts()) {
                        want_conc = 0;
                        compute_cause = ENC_CLEAR_UAV;
                        COMPUTE
                        // (The title's own dispatches before it in this encoder may have written the colour.)
                        if (compute_dirty) BR_BAR(BR_BY_UPSCALE, [compute memoryBarrierWithScope:MTLBarrierScopeTextures]);
                        id<MTLTexture> clamped = up_clamped(compute, ucolor, up_clamp_counter(ucolor, uout));
                        RESET_COMPUTE_CACHE();
                        up_clamp_say(ucolor, clamped != nil);
                        if (clamped && up_clamp_on()) uread = clamped;
                    }
                    // MetalFX encodes into the command buffer with encoders of its own: ours end first, and it waits
                    // for and updates the fence they share.
                    END_COMPUTE END_BLIT END_RENDER
                    us.colorTexture = uread;
                    us.depthTexture = udepth;
                    us.motionTexture = umotion;
                    us.outputTexture = uscratch;
                    us.exposureTexture = (uc[8] & 4) ? nil : uexposure;
                    if (up_content) { us.inputContentWidth = uc[0]; us.inputContentHeight = uc[1]; }
                    us.jitterOffsetX = uf[4].f;
                    us.jitterOffsetY = uf[5].f;
                    us.motionVectorScaleX = uf[6].f;
                    us.motionVectorScaleY = uf[7].f;
                    us.depthReversed = (uc[8] & 2) != 0;
                    us.preExposure = uf[9].f;
                    // Its history starts anew with a new context of the title's and with a new upscaler.
                    us.reset = (uc[8] & 8) != 0 || up_context != uc[11] || up_last != (__bridge void *)us;
                    up_context = uc[11];
                    up_last = (__bridge void *)us;
                    us.fence = fence;
                    [us encodeToCommandBuffer:commands];
                    last_enc = 2; after_gonly = 0;
                }
                struct { uint32_t w, h; float strength; uint32_t hdr; float sx, sy; } uk = {
                    uc[2], uc[3], uf[10].f, uc[8] & 1,
                    (float)uc[0] / (float)(ucolor.width ?: 1), (float)uc[1] / (float)(ucolor.height ?: 1) };
                want_conc = 0;
                compute_cause = ENC_CLEAR_UAV;
                COMPUTE
                [compute setComputePipelineState:up];
                RESET_COMPUTE_CACHE();
                [compute setBytes:&uk length:sizeof uk atIndex:0];
                [compute setTexture:us ? uscratch : ucolor atIndex:0];
                [compute setTexture:uout atIndex:1];
                [compute dispatchThreadgroups:MTLSizeMake((uc[2] + 7) / 8, (uc[3] + 7) / 8, 1)
                        threadsPerThreadgroup:MTLSizeMake(8, 8, 1)];
                BR_BAR(BR_BY_UPSCALE, [compute memoryBarrierWithScope:MTLBarrierScopeTextures]);
                compute_dirty = 0;
                // VICTORY_FRAMEGEN=mvfg: the frame's depth and motion vectors, kept for the frame generated at its present
                // (the depth through a buffer, into an R32Float texture: a blit does not change a format).
                if (fg_mvfg()) {
                    MTLBlitOption fg_opt = MTLBlitOptionNone;
                    if (o[6] < 80) {
                        static atomic_int fg_said;
                        if (!atomic_exchange(&fg_said, 1))
                            fprintf(stderr, "victory_metal: framegen: the upscaling command has no camera planes (%llu bytes of constants); no frames are generated\n", o[6]);
                    } else if (fg_capture_fit(udepth, umotion, uc[0], uc[1], &fg_opt)) {
                        BLIT
                        MTLSize fg_sz = MTLSizeMake(uc[0], uc[1], 1);
                        MTLOrigin fg_at = MTLOriginMake(0, 0, 0);
                        NSUInteger fg_row = (NSUInteger)uc[0] * 4, fg_all = fg_row * uc[1];
                        [blit copyFromTexture:udepth sourceSlice:0 sourceLevel:0 sourceOrigin:fg_at sourceSize:fg_sz toBuffer:fg_pbuf
                            destinationOffset:0 destinationBytesPerRow:fg_row destinationBytesPerImage:fg_all options:fg_opt];
                        [blit copyFromBuffer:fg_pbuf sourceOffset:0 sourceBytesPerRow:fg_row sourceBytesPerImage:fg_all sourceSize:fg_sz
                                   toTexture:fg_pdepth destinationSlice:0 destinationLevel:0 destinationOrigin:fg_at];
                        [blit copyFromTexture:umotion sourceSlice:0 sourceLevel:0 sourceOrigin:fg_at sourceSize:fg_sz
                                    toTexture:fg_pmotion destinationSlice:0 destinationLevel:0 destinationOrigin:fg_at];
                        fg_capture_note(uc, udepth, umotion);
                    }
                }
                break;
            }
            case K_CLEAR_UAV: {
                atomic_fetch_add(&cmd_clearuav, 1);
                if (len != 8) { ok = 0; break; }
                u64 mode = o[0];
                __unsafe_unretained id<MTLComputePipelineState> cp = clear_uav_pipeline(mode);
                if (!cp || !o[1]) break;
                struct clear_uav_args ca = {
                    .v = { (uint32_t)o[5], (uint32_t)(o[5] >> 32), (uint32_t)o[6], (uint32_t)(o[6] >> 32) },
                    .x0 = (uint32_t)o[2],
                    .y0 = (uint32_t)(o[2] >> 32),
                    .w = (uint32_t)o[3],
                    .h = (uint32_t)(o[3] >> 32),
                    .slices = (uint32_t)o[4],
                    .channels = (uint32_t)(o[3] >> 32),
                };
                if (mode == 0) {
                    if (!ca.w) break;
                    compute_cause = ENC_CLEAR_UAV;
                    COMPUTE
                    // Both scopes, before and after: a typed view of the buffer is a texture to Metal, and dispatches
                    // that run beside each other read its old texels else (WinMac #254, 3056cd6, GPL-3.0).
                    if (compute_dirty) BR_BAR(BR_BY_CLEAR_BEFORE, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                    [compute setComputePipelineState:cp];
                    RESET_COMPUTE_CACHE();
                    [compute setBuffer:OBJ(o[1]) offset:o[2] atIndex:0];
                    [compute setBytes:&ca length:sizeof(ca) atIndex:1];
                    [compute dispatchThreadgroups:MTLSizeMake((ca.w + 63) / 64, 1, 1)
                            threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
                    BR_BAR(BR_BY_CLEAR_AFTER, [compute memoryBarrierWithScope:MTLBarrierScopeBuffers | MTLBarrierScopeTextures]);
                    compute_dirty = 0;
                } else if (mode <= 10) {
                    if (!ca.w || !ca.h) break;
                    u64 z = (mode >= 4) ? (ca.slices ? ca.slices : 1) : 1;
                    compute_cause = ENC_CLEAR_UAV;
                    COMPUTE
                    if (compute_dirty) BR_BAR(BR_BY_CLEAR_BEFORE, [compute memoryBarrierWithScope:MTLBarrierScopeTextures]);
                    [compute setComputePipelineState:cp];
                    RESET_COMPUTE_CACHE();
                    [compute setTexture:TOBJ(o[1]) atIndex:0];
                    [compute setBytes:&ca length:sizeof(ca) atIndex:0];
                    if (mode <= 3) {
                        [compute dispatchThreadgroups:MTLSizeMake((ca.w + 7) / 8, (ca.h + 7) / 8, 1)
                                threadsPerThreadgroup:MTLSizeMake(8, 8, 1)];
                    } else {
                        [compute dispatchThreadgroups:MTLSizeMake((ca.w + 7) / 8, (ca.h + 7) / 8, z)
                                threadsPerThreadgroup:MTLSizeMake(8, 8, 1)];
                    }
                    compute_dirty = 3;
                }
                break;
            }
            case K_EXPAND_RECTS_INDIRECT: {
                if (len < 9 || !render) { ok = 0; break; }
                if (rect_scratch && rect_offs && rect_seen < rect_expands) {
                    [render setVertexBuffer:rect_scratch offset:rect_offs[rect_seen++] atIndex:6 + (o[0] & 0xffffffffu)];
                    rect_expanded_next = 1;
                }
                break;
            }
            default:
                ok = 0;
            }
            if (!ok) break;
            at += len;
        }
        END_COMPUTE
        END_BLIT
        END_RENDER
        // VICTORY_METAL_SPLIT_FNV: the clamped arguments of this command buffer's indirect dispatches, copied
        // after all of its work for the completed handler to count their thread groups.
        id<MTLBuffer> gq_buf = nil;
        if (ok && gq_n && gt_sb) {
            u64 bytes = 0;
            for (int q = 0; q < gq_n; q++) bytes += 20ull * gq[q].records;
            gq_buf = bytes ? [device newBufferWithLength:bytes options:MTLResourceStorageModeShared] : nil;
            if (gq_buf) {
                id<MTLBlitCommandEncoder> copy = [commands blitCommandEncoder];
                [copy waitForFence:fence];
                u64 to = 0;
                for (int q = 0; q < gq_n; q++) {
                    [copy copyFromBuffer:scratch sourceOffset:gq[q].off toBuffer:gq_buf destinationOffset:to size:20ull * gq[q].records];
                    to += 20ull * gq[q].records;
                }
                [copy endEncoding];
            }
        }
        if (!gq_buf) { free(gq); gq = NULL; gq_n = 0; }
        // VICTORY_METAL_BARRIER_FREE_CHECK: both looks' records, copied after all of the buffer's work for the
        // completed handler to compare (the scratch itself may be another command buffer's by then): a pair's first
        // look, then its second, one pair after another.
        id<MTLBuffer> bfc_buf = nil;
        if (ok && bfc_pairs_ok) {
            u64 bytes = 0;
            for (int q = 0; q < bfc_pairs_ok; q++) bytes += 40ull * bfc_pairs[3 * q + 2];
            bfc_buf = bytes ? [device newBufferWithLength:bytes options:MTLResourceStorageModeShared] : nil;
            if (bfc_buf) {
                id<MTLBlitCommandEncoder> copy = [commands blitCommandEncoder];
                [copy waitForFence:fence];
                u64 to = 0;
                for (int q = 0; q < bfc_pairs_ok; q++) {
                    const u64 size = 20ull * bfc_pairs[3 * q + 2];
                    [copy copyFromBuffer:scratch sourceOffset:bfc_pairs[3 * q] toBuffer:bfc_buf destinationOffset:to size:size];
                    [copy copyFromBuffer:scratch sourceOffset:bfc_pairs[3 * q + 1] toBuffer:bfc_buf destinationOffset:to + size size:size];
                    to += 2 * size;
                }
                [copy endEncoding];
            }
        }
        // The mesh draws' arguments (`mq_*`): the scratch up to the last of them, copied after all of the buffer's
        // work for the completed handler to read.
        id<MTLBuffer> mq_buf = nil;
        if (ok && mq_n && scratch) {
            u64 bytes = 0;
            for (int q = 0; q < mq_n; q++) if (mq[q].off + 12 > bytes) bytes = mq[q].off + 12;
            if (bytes > scratch.length) bytes = scratch.length;
            mq_buf = bytes ? [device newBufferWithLength:bytes options:MTLResourceStorageModeShared] : nil;
            if (mq_buf) {
                id<MTLBlitCommandEncoder> copy = [commands blitCommandEncoder];
                [copy waitForFence:fence];
                [copy copyFromBuffer:scratch sourceOffset:0 toBuffer:mq_buf destinationOffset:0 size:bytes];
                [copy endEncoding];
            }
        }
        if (!mq_buf) { free(mq); mq = NULL; mq_n = 0; }
#undef MQ_ADD
        free(clamped_at);
        free(merge_role);
        free(dm_role);
        free(pull_draws);
        free(pull_ind);
        free(pull_dir);
        free(pull_next);
        free(merge_runs);
        free(rect_offs);
#undef ED_POST
#undef RESET_COMPUTE_CACHE
#undef RESET_RENDER_CACHE
#undef END_COMPUTE
#undef END_BLIT
#undef END_RENDER
#undef COMPUTE
#undef BLIT
        if (!ok) {
            free(bfc_pairs);
            free(gq);
            free(mq);
            free(pr_lines);
            free(pr_args);
            pull_seq = pull_seq_0;
            pfence_armed[0] = pfence_armed_0[0]; pfence_armed[1] = pfence_armed_0[1];
            a->bad = at;
            pthread_mutex_unlock(&submit_lock);
            return 0;
        }
        os_unfair_lock_lock(&residency_lock);
        if (res_batch() && res_pending_remove.count && now_ns() - res_last_flush > 500000000ull) {
            const NSUInteger all = res_pending_remove.count;
            for (NSUInteger i = 0; i < all; i++) [residency removeAllocation:res_pending_remove[i]];
            lg_mark();
            [res_pending_remove removeObjectsInRange:NSMakeRange(0, all)];
            lg_mark();
            res_last_flush = now_ns();
            residency_dirty = 1;
        }
        if (residency_dirty) {
            u64 rc0 = now_ns();
            [residency commit];
            if (detach_on()) { keep_resident(); residency_unrequested = 0; }
            else if (res_batch()) { keep_resident(); residency_unrequested = 0; }
            residency_dirty = 0;
            atomic_fetch_add(&res_commits, 1);
            atomic_fetch_add(&res_commit_ns, now_ns() - rc0);
            if (rs_on()) { atomic_fetch_add(&rs_ns[2], now_ns() - rc0); atomic_fetch_add(&rs_n[2], 1); }
        } else if (ask_after_commit() && residency_unrequested) {
            // Committed by the background thread since: still to be asked for before this buffer goes.
            keep_resident();
            residency_unrequested = 0;
        }
        os_unfair_lock_unlock(&residency_lock);
        if (rs_on() && keep_ms() == 0) residency_say(now_ns());
        u64 serial = ++last_serial;
        if (scratch_slot >= 0) scratch_serial[scratch_slot] = serial;
        if (tlab_slot >= 0) tlab_serial[tlab_slot] = serial;
        [commands encodeSignalEvent:event value:serial];
        struct gt_rec *gt_copy = NULL;
        if (gt_sb && gt_n) {
            const u64 own0 = now_ns();
            gt_copy = malloc(gt_n * sizeof *gt_copy); memcpy(gt_copy, gt_rec, gt_n * sizeof *gt_copy);
            atomic_fetch_add(&gt_own_ns[0], now_ns() - own0);
        }
        int gt_count = gt_n, gt_missed = gt_untimed;
        double tl_commit = tl_on() ? tl_now() : 0;
        const double sent_committed = tl_now();
        if (sent_hl.of == HL_TITLE) {
            atomic_fetch_add(&hl_sent_n[!sent_hl.segments ? 3 : sent_hl.piece > 0], 1);
            if (sent_hl.joined) atomic_fetch_add(&hl_sent_n[4], sent_hl.joined);
            if (sent_hl.cut) atomic_fetch_add(&hl_sent_n[2], 1);
        }
        const u64 sm_of = sm_commit(0, 0);
        unsigned tl_nec = 0, tl_nd = 0, tl_ner = 0, tl_ndraw = 0;
        for (int q = 0; tl_commit > 0 && gt_copy && q < gt_count; q++) {
            if (gt_copy[q].kind == 0) { tl_nec++; tl_nd += gt_copy[q].calls; }
            else if (gt_copy[q].kind == 1) { tl_ner++; tl_ndraw += gt_copy[q].calls; }
        }
        const u64 pr_count = pull_n, pr_frame_no = pr_lines ? atomic_load(&present_no) + 1 : 0;
        if (pr_lines && scratch_slot >= 0) atomic_fetch_add(&scratch_held[scratch_slot], 1);
        [commands addCompletedHandler:^(id<MTLCommandBuffer> done) {
            // Keep pooled scratch and TLAB buffers alive until the GPU finishes.
            (void)scratch;
            (void)tlab;
            // VICTORY_METAL_BARRIER_FREE_CHECK: each record of the clamp's second look against its first.
            if (bfc_pairs) {
                if (done.status == MTLCommandBufferStatusCompleted && bfc_buf) {
                    const uint8_t *sc = bfc_buf.contents;
                    u64 checked = 0, changed = 0;
                    for (int q = 0; q < bfc_pairs_ok; q++) {
                        const u64 records = bfc_pairs[3 * q + 2];
                        for (u64 r = 0; r < records; r++, checked++) changed += memcmp(sc + 20 * r, sc + 20 * (records + r), 20) != 0;
                        sc += 40 * records;
                    }
                    atomic_fetch_add(&bf_checked, checked);
                    atomic_fetch_add(&bf_changed, changed);
                    atomic_fetch_add(&bf_all[2], checked);
                    atomic_fetch_add(&bf_all[3], changed);
                }
                free(bfc_pairs);
            }
            if (gt_copy && gq && done.status == MTLCommandBufferStatusCompleted) {
                // Each record's thread groups (x, y, z first in its 20 bytes), to its encoder's.
                const uint8_t *g = gq_buf.contents;
                for (int q = 0; q < gq_n; q++) {
                    for (uint32_t r = 0; r < gq[q].records; r++, g += 20) {
                        const uint32_t *xyz = (const uint32_t *)(const void *)g;
                        if (gq[q].rec >= 0 && gq[q].rec < gt_count) gt_copy[gq[q].rec].groups += (u64)xyz[0] * xyz[1] * xyz[2];
                    }
                }
            }
            free(gq);
            if (mq) {
                if (done.status == MTLCommandBufferStatusCompleted) {
                    const uint8_t *base = mq_buf.contents;
                    const u64 length = mq_buf.length;
                    for (int q = 0; q < mq_n; q++) {
                        if (mq[q].off + 12 > length) continue;
                        const uint32_t *xyz = (const uint32_t *)(const void *)(base + mq[q].off);
                        mq_note((int)mq[q].kind, (u64)xyz[0] * xyz[1] * xyz[2], mq[q].threads);
                    }
                }
                free(mq);
            }
            if (mq_on) mq_say();
            if (mq_on) pa_say();
            if (pull_ring_buf) pull_say();
            mp_say();
            light_say();
            br_say();
            bp_cb_note(done);
            if (gt_copy) {
                if (done.status == MTLCommandBufferStatusCompleted)
                    gt_account(gt_sb, gt_copy, gt_count, gt_missed, gt_q, (done.GPUEndTime - done.GPUStartTime) * 1e3, nb_half, cp_of, ap_of);
                for (u64 q = 0; pr_lines && q < pr_count; q++) {
                    const int32_t e = pr_lines[q].enc;
                    if (e >= 0 && e < gt_count && gt_copy[e].took > 0) pr_lines[q].ms = (float)gt_copy[e].took;
                }
                free(gt_copy);
            }
            if (pr_lines) {
                // (On a queue of its own: the title waits for this handler.)
                const int whole = done.status == MTLCommandBufferStatusCompleted;
                dispatch_async(pr_queue(), ^{
                    if (whole && pr_count) pr_take(pr_lines, pr_args, pr_count, pr_frame_no, scratch.contents);
                    free(pr_lines);
                    free(pr_args);
                    if (scratch_slot >= 0) atomic_fetch_sub(&scratch_held[scratch_slot], 1);
                });
            }
            if (ap_of >= 0) {
                char text[3400];
                os_unfair_lock_lock(&gt_lock);
                const int due = ap_say(ap_of, text, sizeof text);
                os_unfair_lock_unlock(&gt_lock);
                if (due) fputs(text, stderr);
            }
            if (nb_half || nb_listed || atomic_load(&nb_first)) nb_say(nb_half);
            if (atomic_load(&rb_n) || atomic_load(&rb_sets)) rb_say();
            if (ab_clearpass() || ab_by_frames()) {
                char text[1900];
                os_unfair_lock_lock(&gt_lock);
                cp_ring(cp_of);
                const int due = cp_note(cp_of, text, sizeof text);
                os_unfair_lock_unlock(&gt_lock);
                if (due) fputs(text, stderr);
            }
            if (done.status == MTLCommandBufferStatusError && error_word) {
                atomic_fetch_add(error_word, 1);
                report_error(done, serial);
            }
            if (gpu_word && done.status == MTLCommandBufferStatusCompleted
                && done.GPUEndTime > done.GPUStartTime && (done.GPUEndTime - done.GPUStartTime) < 60.0) {
                atomic_fetch_add(gpu_word, (u64)((done.GPUEndTime - done.GPUStartTime) * 1e9));
                atomic_fetch_add(&ab_gpu_ns, (u64)((done.GPUEndTime - done.GPUStartTime) * 1e9));
            }
            if (done.status == MTLCommandBufferStatusCompleted && done.GPUEndTime > done.GPUStartTime && (done.GPUEndTime - done.GPUStartTime) < 60.0)
                sp_done(sp_at, (u64)((done.GPUEndTime - done.GPUStartTime) * 1e9));
            if (tl_commit > 0 && done.GPUEndTime > done.GPUStartTime) {
                double hdl = tl_now();
                os_unfair_lock_lock(&tl_lock);
                tl_ring[tl_head++ % 64] = (struct tl_ev){ serial, tl_commit, done.GPUStartTime, done.GPUEndTime, hdl, tl_nec, tl_nd, tl_ner, tl_ndraw };
                if (tl_slow && tl_head >= 40 && hdl - tl_slow_at > 0.12) {
                    fprintf(stderr, "victory_metal: timeline SLOW FRAME (a present %.1f ms after the one before, limit %.0f ms; presents before it %.1f %.1f %.1f ms apart)\n", tl_slow_gap * 1e3, tl_limit_s * 1e3,
                            tl_slow_before[2] * 1e3, tl_slow_before[1] * 1e3, tl_slow_before[0] * 1e3);
                    tl_dump(); tl_slow = 0; tl_last_dump = hdl;
                }
                else if (!tl_slow_only && hdl - tl_last_dump > 60.0) { if (tl_last_dump > 0 && tl_head >= 40) tl_dump(); tl_last_dump = hdl; }
                os_unfair_lock_unlock(&tl_lock);
            }
            if (rs_on()) gap_note(done, sent_prepared, sent_queued, sent_encoded, 0, sent_committed, cp_of);
            if (hl_on()) hl_note(done, &sent_hl, sent_committed);
            sm_done(sm_of, 0, done);
            if (!completion_word) return;
            u64 seen = atomic_load(completion_word);
            while (seen < serial && !atomic_compare_exchange_weak(completion_word, &seen, serial)) {}
        }];
        [commands commit];
        pthread_mutex_unlock(&submit_lock);
        a->serial = serial;
        a->ok = 1;
    }
    return 0;
}

// 8: waits until the GPU has finished serial `serial` or `timeout_ms` passed;
// `done` is the last serial finished.
struct wait_args { u64 serial, timeout_ms, done; };
static NTSTATUS wait_serial(void *p)
{
    struct wait_args *a = p;
    @autoreleasepool {
        u64 t0 = now_ns();
        [event waitUntilSignaledValue:a->serial timeoutMS:a->timeout_ms];
        // The event is signalled when the GPU finishes the command buffer; the completion word the caller
        // checks is set by the buffer's completed handler, a little later. Returning before it is set made
        // the completion thread loop at full speed (millions of calls a second, one core busy), so wait for
        // the word, sleeping in between, within the same timeout.
        static int early = -1;
        if (early < 0) { const char *e = getenv("VICTORY_METAL_COMPLETION_EARLY"); early = !(e && strcmp(e, "0") == 0); }
        if (completion_word && early && event.signaledValue >= a->serial) {
            // The event is the last thing in the buffer, signalled once its commands have run: the work up to
            // the signalled serial is done, so the word can move now instead of when the completed handler
            // gets to run (it sets it too, never lower). Saves the handler's delay on every fence the title waits for.
            u64 sig = event.signaledValue, seen = atomic_load(completion_word);
            while (seen < sig && !atomic_compare_exchange_weak(completion_word, &seen, sig)) {}
        } else if (completion_word && getenv("VICTORY_METAL_COMPLETION_SPIN") == NULL) {
            u64 limit = t0 + a->timeout_ms * 1000000ull;
            while (atomic_load(completion_word) < a->serial && now_ns() < limit) usleep(30);
        }
        a->done = event.signaledValue;
    }
    return 0;
}

// Private texture heap pools: separate long-lived render/depth targets (64 MiB
// heaps) from streamed CPU-fed textures (32 MiB heaps) so transient loading
// textures never pin render-target heaps and empty heaps reclaim cleanly.
// Smaller texture heaps fragment less: a heap goes back to the system once its
// last texture dies, so 16 MiB heaps empty out far more often than 64 MiB ones.
// VICTORY_METAL_TEX_HEAP_MB overrides (default 16).
static NSUInteger tex_heap_bytes(void)
{
    static NSUInteger v;
    if (!v) { const char *e = getenv("VICTORY_METAL_TEX_HEAP_MB"); int mb = e ? atoi(e) : 16; v = (NSUInteger)(mb < 4 ? 4 : mb > 64 ? 64 : mb) << 20; }
    return v;
}
static const NSUInteger RT_HEAP_BYTES = 64ull << 20;
static const NSUInteger TEX_HEAP_MAX_ALLOC = 64ull << 20;

static void prune_heap_pool_locked(NSMutableArray<id<MTLHeap>> *pool, NSUInteger keep)
{
    if (!pool || pool.count <= keep) return;
    for (NSInteger k = (NSInteger)pool.count - 1; k >= 0 && pool.count > keep; k--) {
        id<MTLHeap> eh = pool[(NSUInteger)k];
        if (eh.usedSize == 0) {
            os_unfair_lock_lock(&residency_lock);
            [residency removeAllocation:eh];
            residency_dirty = 1;
            os_unfair_lock_unlock(&residency_lock);
            lg_mark();
            eh = nil;
            [pool removeObjectAtIndex:(NSUInteger)k];
            lg_mark();
        }
    }
}

// Memory policy (24 GB Macs): VICTORY_METAL_BUDGET_GB caps the device's
// allocated size. Above it, empty heaps are given back at once (keep 0) instead
// of staying resident; below it the pools keep 2 (textures), 1 (render targets) and 2 (buffers) empty heaps.
static double budget_gb(void)
{
    static double v = -1;
    if (v < 0) { const char *e = getenv("VICTORY_METAL_BUDGET_GB"); v = e ? atof(e) : 0; }
    return v;
}
static int over_budget(void)
{
    double b = budget_gb();
    return b > 0 && device.currentAllocatedSize / 1073741824.0 > b;
}
static void keep_heaps(NSUInteger out[3])
{
    static const NSUInteger k[3] = {2, 1, 2};
    int over = over_budget();
    for (int i = 0; i < 3; i++) out[i] = over ? 0 : k[i];
}

static void prune_empty_tex_heaps(void)
{
    static _Atomic u64 last_say;
    if (getenv("VICTORY_METAL_MEMLOG")) {
        u64 n = now_ns(), l = atomic_load(&last_say);
        if (n - l > 5000000000ull) { atomic_store(&last_say, n); say_memory("periodic"); }
    }
    NSUInteger keep[3];
    keep_heaps(keep);
    os_unfair_lock_lock(&tex_heap_lock);
    prune_heap_pool_locked(tex_heaps, keep[0]);
    prune_heap_pool_locked(rt_heaps, keep[1]);
    os_unfair_lock_unlock(&tex_heap_lock);
    os_unfair_lock_lock(&buf_heap_lock);
    prune_heap_pool_locked(buf_heaps, keep[2]);
    os_unfair_lock_unlock(&buf_heap_lock);
}

static id<MTLTexture> alloc_private_texture(MTLTextureDescriptor *d)
{
    MTLSizeAndAlign sa = [device heapTextureSizeAndAlignWithDescriptor:d];
    if (sa.size == 0 || sa.size > TEX_HEAP_MAX_ALLOC) return nil;
    int is_rt = (d.usage & MTLTextureUsageRenderTarget) != 0;
    os_unfair_lock_lock(&tex_heap_lock);
    if (!tex_heaps) tex_heaps = [NSMutableArray new];
    if (!rt_heaps) rt_heaps = [NSMutableArray new];
    NSMutableArray<id<MTLHeap>> *pool = is_rt ? rt_heaps : tex_heaps;
    NSUInteger heap_bytes = is_rt ? RT_HEAP_BYTES : tex_heap_bytes();
    id<MTLTexture> t = nil;
    NSUInteger count = pool.count;
    // First-fit from oldest heap so long-lived textures pack into early heaps
    // and newer heaps empty out cleanly after loading bursts.
    for (NSUInteger k = 0; k < count; k++) {
        id<MTLHeap> h = pool[k];
        if ([h maxAvailableSizeWithAlignment:sa.align] >= sa.size) {
            t = [h newTextureWithDescriptor:d];
            if (t) break;
        }
    }
    if (!t) {
        { NSUInteger kp[3]; keep_heaps(kp); prune_heap_pool_locked(pool, is_rt ? kp[1] : kp[0]); }
        MTLHeapDescriptor *hd = [MTLHeapDescriptor new];
        hd.type = MTLHeapTypeAutomatic;
        hd.storageMode = MTLStorageModePrivate;
        hd.cpuCacheMode = MTLCPUCacheModeDefaultCache;
        hd.hazardTrackingMode = MTLHazardTrackingModeUntracked;
        hd.size = sa.size > heap_bytes ? sa.size : heap_bytes;
        lg_mark();
        id<MTLHeap> h = [device newHeapWithDescriptor:hd];
        lg_mark();
        if (h) {
            make_resident(h);
            [pool addObject:h];
            t = [h newTextureWithDescriptor:d];
        }
    }
    os_unfair_lock_unlock(&tex_heap_lock);
    return t;
}

// 30: the title's pool of render targets as a placement heap (VICTORY_METAL_ALIAS_SHARE=1, victory-gpu
// metal/poolheap.rs; after winmac's entry 21, GPL-3.0, tools/macos/metal-bridge.sh). By `op`:
// 0: the size and alignment a private texture of the description takes in a heap (`size`, `align` out; size 0: not
//    one a heap can hold);
// 1: a private placement heap of `size` bytes, made resident at once (`handle` out, `size` as made), given back when
//    its handle and the handles of every texture in it are released;
// 2: a texture of the description placed in `heap` at `offset` (`handle`, `resource_id` out). Metal has two textures
//    whose ranges overlap share that memory: what one holds is undefined once the other is written. The caller keeps
//    the offset on `align` and the range inside the heap.
struct placed_args { u64 op, heap, offset, size, align, type, format, width, height, depth, layers, levels, samples, usage, ok, handle, resource_id; };
static void make_resident_now(id<MTLAllocation> allocation);
static NTSTATUS placed(void *p)
{
    struct placed_args *a = p;
    a->ok = 0;
    @autoreleasepool {
        if (!device) return 0;
        if (a->op == 1) {
            MTLHeapDescriptor *hd = [MTLHeapDescriptor new];
            hd.type = MTLHeapTypePlacement;
            hd.storageMode = MTLStorageModePrivate;
            hd.cpuCacheMode = MTLCPUCacheModeDefaultCache;
            hd.hazardTrackingMode = MTLHazardTrackingModeUntracked;
            hd.size = a->size;
            lg_mark();
            id<MTLHeap> h = [device newHeapWithDescriptor:hd];
            lg_mark();
            if (!h) return 0;
            h.label = @"render targets' pool";
            atomic_fetch_add(&placed_heaps, 1);
            atomic_fetch_add(&placed_heap_bytes, (long long)h.size);
            // As a buffer heap is: added, committed and asked for before a texture of it is handed out.
            make_resident_now(h);
            a->size = h.size;
            a->handle = hand_out(h);
            a->ok = 1;
            return 0;
        }
        MTLTextureDescriptor *d = [MTLTextureDescriptor new];
        d.textureType = (MTLTextureType)a->type;
        d.pixelFormat = (MTLPixelFormat)a->format;
        d.width = a->width;
        d.height = a->height;
        d.depth = a->depth ? a->depth : 1;
        d.arrayLength = a->layers ? a->layers : 1;
        d.mipmapLevelCount = a->levels ? a->levels : 1;
        d.sampleCount = a->samples ? a->samples : 1;
        d.usage = (MTLTextureUsage)a->usage;
        d.storageMode = MTLStorageModePrivate;
        d.cpuCacheMode = MTLCPUCacheModeDefaultCache;
        d.hazardTrackingMode = MTLHazardTrackingModeUntracked;
        MTLSizeAndAlign sa = [device heapTextureSizeAndAlignWithDescriptor:d];
        a->size = sa.size;
        a->align = sa.align;
        if (a->op == 0) { a->ok = sa.size != 0; return 0; }
        if (a->op != 2 || !a->heap || sa.size == 0 || sa.align == 0) return 0;
        id<MTLHeap> h = OBJ(a->heap);
        if (h.type != MTLHeapTypePlacement || a->offset % sa.align || a->offset + sa.size > h.size) return 0;
        id<MTLTexture> t = [h newTextureWithDescriptor:d offset:a->offset];
        if (!t) return 0;
        a->resource_id = t.gpuResourceID._impl;
        a->handle = hand_out(t);
        a->ok = 1;
    }
    return 0;
}

// 9: a texture, made resident. `usage` and `storage` are MTLTextureUsage and
// MTLStorageMode values; `resource_id` is its gpuResourceID for heap entries.
struct texture_args { u64 type, format, width, height, depth, layers, levels, samples, usage, storage, ok, handle, resource_id, size; };

static NTSTATUS make_texture(void *p)
{
    struct texture_args *a = p;
    @autoreleasepool {
        MTLTextureDescriptor *d = [MTLTextureDescriptor new];
        d.textureType = (MTLTextureType)a->type;
        d.pixelFormat = (MTLPixelFormat)a->format;
        d.width = a->width;
        d.height = a->height;
        d.depth = a->depth ? a->depth : 1;
        d.arrayLength = a->layers ? a->layers : 1;
        d.mipmapLevelCount = a->levels ? a->levels : 1;
        d.sampleCount = a->samples ? a->samples : 1;
        d.usage = (MTLTextureUsage)a->usage;
        d.storageMode = (MTLStorageMode)a->storage;
        d.cpuCacheMode = MTLCPUCacheModeDefaultCache;
        d.hazardTrackingMode = MTLHazardTrackingModeUntracked;
        id<MTLTexture> t = nil;
        int pooled = 0;
        if (a->storage == MTLStorageModePrivate) {
            t = alloc_private_texture(d);
            pooled = (t != nil);
        }
        if (!t) { lg_mark(); t = [device newTextureWithDescriptor:d]; lg_mark(); }
        if (!t) return 0;
        if (!pooled) { make_resident(t); atomic_fetch_add(&mem_tex, (long long)t.allocatedSize); }
        // (VICTORY_MEMORY_LEDGER: VIctory's count of its textures by kind.)
        a->size = t.allocatedSize;
        a->resource_id = t.gpuResourceID._impl;
        a->handle = hand_out(t);
        a->ok = 1;
    }
    return 0;
}

// 10: a sampler that heaps can hold. Filters, address modes and the compare
// function are MTLSampler* values; LOD clamps are float bits.
struct sampler_args { u64 min, mag, mip, u, v, w, compare, anisotropy, lod_min, lod_max, border, normalized, ok, handle, resource_id; };
static NTSTATUS make_sampler(void *p)
{
    struct sampler_args *a = p;
    @autoreleasepool {
        MTLSamplerDescriptor *d = [MTLSamplerDescriptor new];
        d.minFilter = (MTLSamplerMinMagFilter)a->min;
        d.magFilter = (MTLSamplerMinMagFilter)a->mag;
        d.mipFilter = (MTLSamplerMipFilter)a->mip;
        d.sAddressMode = (MTLSamplerAddressMode)a->u;
        d.tAddressMode = (MTLSamplerAddressMode)a->v;
        d.rAddressMode = (MTLSamplerAddressMode)a->w;
        d.compareFunction = (MTLCompareFunction)a->compare;
        d.maxAnisotropy = a->anisotropy ? a->anisotropy : 1;
        float lod_min, lod_max;
        uint32_t bits = (uint32_t)a->lod_min;
        memcpy(&lod_min, &bits, 4);
        bits = (uint32_t)a->lod_max;
        memcpy(&lod_max, &bits, 4);
        d.lodMinClamp = lod_min;
        d.lodMaxClamp = lod_max;
        d.borderColor = (MTLSamplerBorderColor)a->border;
        d.normalizedCoordinates = a->normalized != 0;
        d.supportArgumentBuffers = YES;
        id<MTLSamplerState> s = [device newSamplerStateWithDescriptor:d];
        if (!s) return 0;
        a->resource_id = s.gpuResourceID._impl;
        a->handle = hand_out(s);
        a->ok = 1;
    }
    return 0;
}

// 11: copies bytes between PE memory and a region of a shared texture on the
// CPU: `write` 1 uploads from `memory`, 0 reads into it. For tests and shots;
// the GPU must not be using the texture.
struct region_args { u64 texture, write, level, slice, x, y, z, width, height, depth, memory, row_bytes, image_bytes, ok; };
static NTSTATUS texture_region(void *p)
{
    struct region_args *a = p;
    @autoreleasepool {
        id<MTLTexture> t = OBJ(a->texture);
        MTLRegion r = MTLRegionMake3D(a->x, a->y, a->z, a->width, a->height, a->depth ? a->depth : 1);
        if (a->write)
            [t replaceRegion:r mipmapLevel:a->level slice:a->slice withBytes:(const void *)(uintptr_t)a->memory
                 bytesPerRow:a->row_bytes bytesPerImage:a->image_bytes];
        else
            [t getBytes:(void *)(uintptr_t)a->memory bytesPerRow:a->row_bytes bytesPerImage:a->image_bytes
                fromRegion:r mipmapLevel:a->level slice:a->slice];
        a->ok = 1;
    }
    return 0;
}

// 14: a view of a texture in another format, type, range of levels and
// slices, or channel order (`swizzle`: MTLTextureSwizzle red, green, blue,
// alpha in bytes 0-3; 0 keeps the identity).
struct view_args { u64 texture, format, type, level, levels, slice, slices, swizzle, ok, handle, resource_id; };
static NTSTATUS make_view(void *p)
{
    struct view_args *a = p;
    @autoreleasepool {
        id<MTLTexture> t = OBJ(a->texture);
        MTLTextureSwizzleChannels s = MTLTextureSwizzleChannelsDefault;
        if (a->swizzle)
            s = MTLTextureSwizzleChannelsMake(a->swizzle & 0xff, a->swizzle >> 8 & 0xff, a->swizzle >> 16 & 0xff, a->swizzle >> 24 & 0xff);
        id<MTLTexture> v = [t newTextureViewWithPixelFormat:(MTLPixelFormat)a->format textureType:(MTLTextureType)a->type
                                                     levels:NSMakeRange(a->level, a->levels)
                                                     slices:NSMakeRange(a->slice, a->slices)
                                                    swizzle:s];
        if (!v) return 0;
        a->resource_id = v.gpuResourceID._impl;
        a->handle = hand_out(v);
        a->ok = 1;
    }
    return 0;
}

// 17: promotes texture `old` to `neu`, a texture of the same shape made with more usage (mac,
// VICTORY_METAL_RT_LAZY_USAGE): one command buffer, committed as serial `serial` after everything
// committed before it and ordered after it by the fence, copies every level and slice of `old` into
// `neu` (a cube's six faces per element, a 3D level's depth); then the `count` pairs of handles at
// `pairs` (old, new: the texture's own and each of its views') take effect (`remap`), still under the
// submit lock, so every stream submitted after this call uses `neu` where it names `old`. Both stay
// alive while the command buffer runs: it retains them. `neu` is a texture of its own, never
// aliasable: Metal never places it over `old`, which is alive until its handle is released.
struct promote_args { u64 old, neu, pairs, count, ok, serial; char err[128]; };
static NTSTATUS promote_texture(void *p)
{
    struct promote_args *a = p;
    @autoreleasepool {
        id<MTLTexture> from = OBJ(a->old), to = OBJ(a->neu);
        if (from.textureType != to.textureType || from.pixelFormat != to.pixelFormat || from.width != to.width
            || from.height != to.height || from.depth != to.depth || from.arrayLength != to.arrayLength
            || from.mipmapLevelCount != to.mipmapLevelCount || from.sampleCount != to.sampleCount) {
            SAY(a->err, "the textures differ in shape");
            return 0;
        }
        if (from.sampleCount > 1 || from.parentTexture || to.parentTexture) {
            SAY(a->err, "a multisample texture or a view");
            return 0;
        }
        if (from.isAliasable || to.isAliasable || (from.heap && from.heap == to.heap && from.heap.type == MTLHeapTypePlacement)) {
            SAY(a->err, "the textures may share memory");
            return 0;
        }
        MTLTextureType type = from.textureType;
        NSUInteger faces = (type == MTLTextureTypeCube || type == MTLTextureTypeCubeArray) ? 6 : 1;
        NSUInteger slices = from.arrayLength * faces;
        const u64 *pairs = (const u64 *)(uintptr_t)a->pairs;
        pthread_mutex_lock(&submit_lock);
        recover_queue_locked();
        id<MTLCommandBuffer> commands = [queue commandBuffer];
        pr_epoch[PR_COPIES]++;
        id<MTLBlitCommandEncoder> blit = [commands blitCommandEncoder];
        [blit waitForFence:fence];
        for (NSUInteger level = 0; level < from.mipmapLevelCount; level++) {
            NSUInteger w = from.width >> level, h = from.height >> level, d = from.depth >> level;
            MTLSize size = MTLSizeMake(w ? w : 1, h ? h : 1, type == MTLTextureType3D ? (d ? d : 1) : 1);
            for (NSUInteger slice = 0; slice < slices; slice++)
                [blit copyFromTexture:from sourceSlice:slice sourceLevel:level sourceOrigin:MTLOriginMake(0, 0, 0)
                           sourceSize:size toTexture:to destinationSlice:slice destinationLevel:level
                    destinationOrigin:MTLOriginMake(0, 0, 0)];
        }
        [blit updateFence:fence];
        if (rr_frag_level() >= 3) [blit updateFence:gfence];
        [blit endEncoding];
        os_unfair_lock_lock(&remap_lock);
        if (!remap_map) remap_map = [NSMutableDictionary new];
        for (u64 i = 0; i < a->count; i++) {
            NSNumber *k = @(pairs[2 * i]);
            if (!remap_map[k]) atomic_fetch_add(&remap_n, 1);
            remap_map[k] = OBJ(pairs[2 * i + 1]);
        }
        os_unfair_lock_unlock(&remap_lock);
        u64 serial = ++last_serial;
        [commands encodeSignalEvent:event value:serial];
        [commands addCompletedHandler:^(id<MTLCommandBuffer> done) {
            if (done.status == MTLCommandBufferStatusError && error_word) {
                atomic_fetch_add(error_word, 1);
                report_error(done, serial);
            }
            if (!completion_word) return;
            u64 seen = atomic_load(completion_word);
            while (seen < serial && !atomic_compare_exchange_weak(completion_word, &seen, serial)) {}
        }];
        [commands commit];
        pthread_mutex_unlock(&submit_lock);
        a->serial = serial;
        a->ok = 1;
    }
    return 0;
}

// 15: a typed buffer view: a texture buffer of `width` texels of `format`
// over `buffer` from byte `offset` (16-byte aligned), read and written by
// shaders. The converter takes a typed view's heap entry as {address,
// the texture buffer's resource id, length}; it applies no element offset
// of its own, so the view starts where the title's does.
struct buffer_view_args { u64 buffer, offset, width, format, bytes_per_texel, ok, handle, resource_id; };
static NTSTATUS make_buffer_view(void *p)
{
    struct buffer_view_args *a = p;
    @autoreleasepool {
        id<MTLBuffer> b = OBJ(a->buffer);
        MTLTextureDescriptor *d = [MTLTextureDescriptor textureBufferDescriptorWithPixelFormat:(MTLPixelFormat)a->format
                                                                                         width:a->width
                                                                               resourceOptions:b.resourceOptions
                                                                                         usage:MTLTextureUsageShaderRead | MTLTextureUsageShaderWrite];
        id<MTLTexture> t = [b newTextureWithDescriptor:d offset:a->offset bytesPerRow:a->width * a->bytes_per_texel];
        if (!t) return 0;
        a->resource_id = t.gpuResourceID._impl;
        a->handle = hand_out(t);
        a->ok = 1;
    }
    return 0;
}

// Shared buffer heap pool for PhysicalHeap sections <= 32 MiB (64 KiB aligned),
// keeping the residency set small even when the title allocates many small
// physical-page sections.
// VICTORY_METAL_BUF_HEAP_MB=<32-256> (from WinMac's WINMAC_METAL_BUF_HEAP_MB, GPL-3.0): the heaps' size, 256
// without it. Smaller ones empty sooner and so go back to the system sooner. Rounded down to a multiple of 32,
// so that the largest section, a 32 MiB step of the streaming arena, always fits and leaves no rest behind.
static const NSUInteger BUF_HEAP_MAX_ALLOC = 32ull << 20;
static NSUInteger buf_heap_bytes(void)
{
    static NSUInteger v;
    if (!v) {
        const char *e = getenv("VICTORY_METAL_BUF_HEAP_MB");
        int mb = e ? atoi(e) : 0;
        v = (NSUInteger)(mb <= 0 || mb > 256 ? 256 : mb < 32 ? 32 : mb / 32 * 32) << 20;
    }
    return v;
}

// 16: allocates a shared, untracked Metal buffer of `len` bytes (zeroed) for
// backing a physical-page section, made resident (directly or via its heap).
// With `ok` 2 on entry (VICTORY_METAL_PHYS_LAZY) a buffer of its own, never in a
// heap, left out of the residency set until call 27 (`resident`) puts it there:
// a page no one wired or touched does not exist (Metal zeroes a new buffer, so
// no memset either, which would make every page exist).
struct new_buffer_args { u64 len, ok, handle, gpu, cpu; };
static NTSTATUS make_buffer(void *p)
{
    struct new_buffer_args *a = p;
    const int deferred = a->ok == 2;
    a->ok = 0;
    @autoreleasepool {
        if (a->len == 0) return 0;
        MTLResourceOptions opts = MTLResourceStorageModeShared | MTLResourceHazardTrackingModeUntracked;
        id<MTLBuffer> b = nil;
        int pooled = 0;
        // Suballocate 64 KiB-multiple sections up to 32 MiB from the shared
        // heaps (256 MiB, or VICTORY_METAL_BUF_HEAP_MB); verify 16 KiB page alignment required by mach_vm_remap.
        if (!deferred && a->len <= BUF_HEAP_MAX_ALLOC && (a->len & 0xffffull) == 0) {
            MTLSizeAndAlign sa = [device heapBufferSizeAndAlignWithLength:a->len options:opts];
            if (sa.size > 0 && sa.size <= buf_heap_bytes()) {
                os_unfair_lock_lock(&buf_heap_lock);
                if (!buf_heaps) buf_heaps = [NSMutableArray new];
                NSUInteger count = buf_heaps.count;
                for (NSUInteger k = 0; k < count; k++) {
                    id<MTLHeap> h = buf_heaps[k];
                    if ([h maxAvailableSizeWithAlignment:sa.align] >= sa.size) {
                        id<MTLBuffer> cand = [h newBufferWithLength:a->len options:opts];
                        if (cand && ((uintptr_t)cand.contents & 0x3fffull) == 0) {
                            b = cand;
                            pooled = 1;
                            break;
                        }
                    }
                }
                if (!b) {
                    { NSUInteger kp[3]; keep_heaps(kp); prune_heap_pool_locked(buf_heaps, kp[2]); }
                    MTLHeapDescriptor *hd = [MTLHeapDescriptor new];
                    hd.type = MTLHeapTypeAutomatic;
                    hd.storageMode = MTLStorageModeShared;
                    hd.cpuCacheMode = MTLCPUCacheModeDefaultCache;
                    hd.hazardTrackingMode = MTLHazardTrackingModeUntracked;
                    hd.size = buf_heap_bytes();
                    lg_mark();
                    id<MTLHeap> h = [device newHeapWithDescriptor:hd];
                    lg_mark();
                    if (h) {
                        make_resident_now(h);
                        [buf_heaps addObject:h];
                        id<MTLBuffer> cand = [h newBufferWithLength:a->len options:opts];
                        if (cand && ((uintptr_t)cand.contents & 0x3fffull) == 0) {
                            b = cand;
                            pooled = 1;
                        }
                    }
                }
                os_unfair_lock_unlock(&buf_heap_lock);
            }
        }
        if (pooled) {
            // Reused heap regions are not guaranteed zeroed by Metal.
            memset(b.contents, 0, a->len);
            atomic_fetch_add(&sb_made_n, 1); atomic_fetch_add(&sb_made_b, b.length);
        } else {
            lg_mark();
            b = [device newBufferWithLength:a->len options:opts];
            lg_mark();
            if (!b) return 0;
            atomic_fetch_add(&sb_solo_n, 1); atomic_fetch_add(&sb_solo_b, a->len);
            atomic_fetch_add(&mem_buf, (long long)a->len);
            if (!deferred) make_resident(b);
        }
        a->handle = hand_out(b);
        a->gpu = b.gpuAddress;
        a->cpu = (u64)(uintptr_t)b.contents;
        a->ok = 1;
    }
    return 0;
}

// VICTORY_METAL_CPU_TIMES=1: the time every call into this library takes on the calling thread, summed per
// entry and printed every 5 s with the call counts (threads overlap, so the sums can pass the wall time).
// For finding where a frame's CPU time goes when the GPU time does not explain it; off by default.
#define CT_N 18
static const char *const ct_names[CT_N] = { "init", "nop", "layer", "present", "wrap", "release", "pipeline", "submit", "wait", "texture", "sampler",
    "tex_region", "graphics", "depth", "view", "buffer_view", "buffer", "promote" };
static _Atomic u64 ct_ns[CT_N], ct_calls[CT_N], ct_last;
static int ct_on(void)
{
    static int on = -1;
    if (on < 0) on = getenv("VICTORY_METAL_CPU_TIMES") != NULL;
    return on;
}
static void ct_note(int i, u64 ns)
{
    atomic_fetch_add(&ct_ns[i], ns);
    atomic_fetch_add(&ct_calls[i], 1);
    u64 now = now_ns(), last = atomic_load(&ct_last);
    if (!last) { atomic_compare_exchange_strong(&ct_last, &last, now); return; }
    if (now - last < 5000000000ull || !atomic_compare_exchange_strong(&ct_last, &last, now)) return;
    // Room for every part below (about 1,400 bytes in all): a part that did not fit would leave `n` past the end.
    char line[4096]; int n = snprintf(line, sizeof line, "victory_metal: cpu in calls (5 s):");
    u64 submit_ns = 0, presents = 0;
    for (int k = 0; k < CT_N; k++) {
        u64 t = atomic_exchange(&ct_ns[k], 0), c = atomic_exchange(&ct_calls[k], 0);
        if (k == 7) submit_ns = t;
        if (k == 3) presents = c;
        if (c && k != 8 && n < (int)sizeof line - 60) n += snprintf(line + n, sizeof line - n, " %s %llu ms/%llu", ct_names[k], t / 1000000, c);
        else if (c && k == 8 && n < (int)sizeof line - 60) n += snprintf(line + n, sizeof line - n, " (wait %llu ms/%llu)", t / 1000000, c);
    }
    n += snprintf(line + n, sizeof line - n, " | wrap split: protect %llu ms newbuffer %llu ms resident %llu ms",
                  atomic_exchange(&wrap_split_ns[0], 0) / 1000000, atomic_exchange(&wrap_split_ns[1], 0) / 1000000, atomic_exchange(&wrap_split_ns[2], 0) / 1000000);
    n += snprintf(line + n, sizeof line - n, " | residency: lock wait %llu ms/%llu add %llu ms/%llu commit %llu ms/%llu bg commit %llu ms/%llu",
                  atomic_exchange(&rs_ns[0], 0) / 1000000, atomic_exchange(&rs_n[0], 0), atomic_exchange(&rs_ns[1], 0) / 1000000, atomic_exchange(&rs_n[1], 0),
                  atomic_exchange(&rs_ns[2], 0) / 1000000, atomic_exchange(&rs_n[2], 0),
                  atomic_exchange(&rs_ns[3], 0) / 1000000, atomic_exchange(&rs_n[3], 0));
    n += snprintf(line + n, sizeof line - n, " | dispatches %llu barriers sent %llu skipped %llu (with hints: of one scope %llu, for "
                  "resources %llu, none in compute %llu, none in render %llu)",
                  atomic_exchange(&disp_n, 0), atomic_exchange(&bar_sent, 0), atomic_exchange(&bar_skipped, 0),
                  atomic_exchange(&bar_narrow, 0), atomic_exchange(&bar_res, 0), atomic_exchange(&bar_no_compute, 0),
                  atomic_exchange(&bar_no_render, 0));
    {
        u64 ic[IC_COUNTERS];
        for (int q = 0; q < IC_COUNTERS; q++) ic[q] = atomic_exchange(&ic_n[q], 0);
        n += snprintf(line + n, sizeof line - n, " | indirect dispatch: clamp runs %llu (commands %llu; barriers before %llu after %llu, encoder splits %llu), "
                      "clamped commands %llu records %llu, direct commands %llu records %llu",
                      ic[IC_RUNS], ic[IC_JOBS], ic[IC_BAR_BEFORE], ic[IC_BAR_AFTER], ic[IC_SPLITS],
                      ic[IC_CLAMPED], ic[IC_CLAMPED_RECORDS], ic[IC_DIRECT], ic[IC_DIRECT_RECORDS]);
    }
    if (getenv("VICTORY_METAL_RR_FRAG_WAIT"))
        n += snprintf(line + n, sizeof line - n, " | passes waiting before fragment only %llu", atomic_exchange(&rr_frag_waits, 0));
    n += snprintf(line + n, sizeof line - n, " | encoders: compute %llu blit %llu (copy %llu fill %llu upload %llu copytex %llu download %llu clearuav %llu)",
                  atomic_exchange(&enc_compute, 0), atomic_exchange(&enc_blit, 0), atomic_exchange(&cmd_copy, 0), atomic_exchange(&cmd_fill, 0),
                  atomic_exchange(&cmd_upload, 0), atomic_exchange(&cmd_copytex, 0), atomic_exchange(&cmd_download, 0), atomic_exchange(&cmd_clearuav, 0));
    n += snprintf(line + n, sizeof line - n, " | compute encoders by cause: title %llu pass prep %llu indirect split %llu depth sync %llu clear uav %llu mesh pull %llu",
                  atomic_exchange(&enc_cause[ENC_TITLE], 0), atomic_exchange(&enc_cause[ENC_PASS_PREP], 0),
                  atomic_exchange(&enc_cause[ENC_INDIRECT_SPLIT], 0), atomic_exchange(&enc_cause[ENC_DEPTH_SYNC], 0),
                  atomic_exchange(&enc_cause[ENC_CLEAR_UAV], 0), atomic_exchange(&enc_cause[ENC_MESH_PULL], 0));
    n += snprintf(line + n, sizeof line - n, " | depth twin syncs u16->d %llu d->u16 %llu u32->d %llu d->u32 %llu u8->s %llu s->u8 %llu (%llu MB)",
                  atomic_exchange(&sync_depth_n[0], 0), atomic_exchange(&sync_depth_n[1], 0), atomic_exchange(&sync_depth_n[2], 0),
                  atomic_exchange(&sync_depth_n[3], 0), atomic_exchange(&sync_depth_n[4], 0), atomic_exchange(&sync_depth_n[5], 0),
                  atomic_exchange(&sync_depth_bytes, 0) >> 20);
    n += snprintf(line + n, sizeof line - n, " | passes %llu adjacent %llu same-targets %llu mergeable %llu (barrier between %llu)",
                  atomic_exchange(&bp_passes, 0), atomic_exchange(&bp_pairs, 0), atomic_exchange(&bp_same, 0), atomic_exchange(&bp_merge, 0), atomic_exchange(&bp_bar, 0));
    n += snprintf(line + n, sizeof line - n, " | barriers in a written compute encoder by what follows: buffer end %llu, blit %llu, pass %llu, compute %llu",
                  atomic_exchange(&fr_end, 0), atomic_exchange(&fr_blit, 0), atomic_exchange(&fr_pass, 0), atomic_exchange(&fr_compute, 0));
    n += snprintf(line + n, sizeof line - n, " | pass pairs by what lies between (pairs/same targets/same and no clear):");
    for (int b = 0; b < BPB_KINDS; b++)
        n += snprintf(line + n, sizeof line - n, " %s %llu/%llu/%llu%s", bpb_name[b], atomic_exchange(&bpx_pairs[b], 0),
                      atomic_exchange(&bpx_same[b], 0), atomic_exchange(&bpx_merge[b], 0), b + 1 < BPB_KINDS ? "," : "");
    n += snprintf(line + n, sizeof line - n, "; passes continuing the one before %llu (with pass prep jobs %llu, 0.3 MP or more %llu), "
                  "targets of the pass before the last %llu",
                  atomic_exchange(&bpx_one, 0), atomic_exchange(&bpx_one_prep, 0), atomic_exchange(&bpx_one_big, 0), atomic_exchange(&bpx_aba, 0));
    if (merge_passes_level()) n += mp_text(line + n, sizeof line - n, " | ");
    u64 idle_ns = atomic_exchange(&gap_idle_ns, 0), commit_ns = atomic_exchange(&res_commit_ns, 0);
    u64 pgpu_ns = atomic_exchange(&present_gpu_ns, 0);
    n += snprintf(line + n, sizeof line - n, " | gpu busy %llu ms idle %llu ms (gaps>1ms %llu ms/%llu) in %llu CBs",
                  atomic_exchange(&gap_busy_ns, 0) / 1000000, idle_ns / 1000000,
                  atomic_exchange(&gap_big_ns, 0) / 1000000, atomic_exchange(&gap_big_n, 0), atomic_exchange(&gap_cbs, 0));
    n += snprintf(line + n, sizeof line - n, " | residency commits %llu (%llu ms), views let go without one %llu",
                  atomic_exchange(&res_commits, 0), commit_ns / 1000000, atomic_exchange(&res_views_out, 0));
    // Per presented frame, to set beside the frame summary's frame_ms and gpu_ms (whose gpu_ms leaves out the present):
    // frame_ms ~ gpu_ms + present gpu + gpu idle; submit is encoding and committing (with the wait for submit_lock).
    if (presents)
        n += snprintf(line + n, sizeof line - n, " | per frame (%llu presents): present gpu %.2f ms gpu idle %.2f ms submit %.2f ms residency commit %.2f ms",
                      presents, pgpu_ns / 1e6 / presents, idle_ns / 1e6 / presents, submit_ns / 1e6 / presents, commit_ns / 1e6 / presents);
    fprintf(stderr, "%s\n", line);
}
OBJC
sh "$here/metal-bridge-mach.sh"
cat <<'OBJC'


// 26 (VICTORY_MEMORY_LEDGER=1): the bridge's half of the memory ledger, read by victory-gpu `metal::ledger` (its
// `LedgerArgs` names the words). With `census` set, also every region of the process's address space by kind
// (`lg_census`): a walk of some thousands of regions, made on the ledger's own thread, never a frame's.
enum { LA_CENSUS, LA_DEVICE, LA_WORKING_SET, LA_RESIDENT_SET, LA_RESIDENT_SET_N, LA_WRAPS, LA_BUFFERS, LA_TEXTURES,
       LA_TEX_HEAPS, LA_TEX_USED, LA_TEX_N, LA_RT_HEAPS, LA_RT_USED, LA_RT_N, LA_BUF_HEAPS, LA_BUF_USED, LA_BUF_N,
       LA_LG, LA_RING_PASS_MOST = LA_LG + LG_N, LA_ARCHIVES_N, LA_ARCHIVES_BYTES, LA_IR_CACHE_N, LA_ARCHIVE_SEGMENTS,
       LA_ARCHIVE_RUN_BYTES, LA_SEQ, LA_NOW, LA_AT_DEVICE = LA_NOW + LS_N, LA_BEFORE_ARCHIVES = LA_AT_DEVICE + LS_N,
       LA_AFTER_ARCHIVES = LA_BEFORE_ARCHIVES + LS_N, LA_REGIONS = LA_AFTER_ARCHIVES + LS_N, LC_KINDS = 7,
       LA_REGION_N = LA_REGIONS + 4 * LC_KINDS, LA_REGION_NS, LA_WORDS };
struct ledger_args { u64 w[LA_WORDS]; };
// (victory-gpu's `ledger_words` names them: the two change together.)
_Static_assert(LA_WORDS == 123 && LA_LG + LG_N == 30 && LA_NOW == 37 && LA_REGIONS == 93, "the ledger's words");
// Each region's resident, dirtied and swapped-out (compressed or on disk) pages, and its size, by kind: the pipeline
// archives' files (pipelines*.metallib), other mapped files, Metal's own memory (IOAccelerator and IOSurface tags),
// malloc's, Rosetta's, untagged anonymous memory (Wine's, the title's and ours), any other tag. A page shared by two
// mappings counts in each (the title's views of physical pages and their Metal buffer, for one).
static void lg_census(u64 *out, u64 *regions, u64 *ns)
{
    const u64 t0 = now_ns();
    task_vm_info_data_t vi;
    mach_msg_type_number_t vn = TASK_VM_INFO_COUNT;
    u64 page = 4096;
    if (task_info(mach_task_self(), TASK_VM_INFO, (task_info_t)&vi, &vn) == KERN_SUCCESS && vi.page_size > 0) page = (u64)vi.page_size;
    const int pid = getpid();
    mach_vm_address_t at = 0;
    u64 n = 0;
    for (;;) {
        mach_vm_size_t size = 0;
        vm_region_extended_info_data_t info;
        mach_msg_type_number_t count = VM_REGION_EXTENDED_INFO_COUNT;
        mach_port_t object = MACH_PORT_NULL;
        if (mach_vm_region(mach_task_self(), &at, &size, VM_REGION_EXTENDED_INFO, (vm_region_info_t)&info, &count, &object) != KERN_SUCCESS) break;
        if (object != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), object);
        n++;
        const unsigned tag = info.user_tag;
        int k;
        if (info.external_pager) {
            char path[1024];
            const int len = proc_regionfilename(pid, at, path, sizeof path - 1);
            if (len > 0) path[len] = 0;
            k = len > 0 && strstr(path, "/pipelines") && strstr(path, ".metallib") ? 0 : 1;
        } else if (tag == VM_MEMORY_IOACCELERATOR || tag == VM_MEMORY_IOSURFACE) k = 2;
        else if (tag >= 1 && tag <= 12) k = 3;
        else if (tag >= 230 && tag <= 239) k = 4;
        else if (tag == 0) k = 5;
        else k = 6;
        out[4 * k] += (u64)info.pages_resident * page;
        out[4 * k + 1] += (u64)info.pages_dirtied * page;
        out[4 * k + 2] += (u64)info.pages_swapped_out * page;
        out[4 * k + 3] += size;
        if (at + size < at) break;
        at += size;
    }
    *regions = n;
    *ns = now_ns() - t0;
}
static NTSTATUS ledger(void *p)
{
    struct ledger_args *a = p;
    u64 *w = a->w;
    // Word 0 in: 0 the light call (the device, the task's figures and the ring's counters, no lock of the pools), 1
    // the whole one, 2 the whole one with the walk of the address space, 3 the task's figures alone
    // (VICTORY_MEMORY_COUNT: no counter taken) and macOS malloc's, all its zones together, in the place of the
    // walk's kind for malloc: bytes in use, bytes kept from the system, and how long it took to ask. (Its count of
    // blocks is not handed on: it is not of live ones, it grows as threads take and give back.)
    const u64 how = w[LA_CENSUS];
    const int census = how == 2;
    memset(w, 0, sizeof a->w);
    if (!device) return 0;
    @autoreleasepool {
        lg_snap(&w[LA_NOW]);
        w[LA_DEVICE] = w[LA_NOW + LS_DEVICE];
        if (how == 3) {
            const u64 t0 = now_ns();
            malloc_statistics_t ms = { 0 };
            malloc_zone_statistics(NULL, &ms);
            w[LA_REGION_NS] = now_ns() - t0;
            w[LA_REGIONS + 4 * 3] = ms.size_in_use;
            w[LA_REGIONS + 4 * 3 + 3] = ms.size_allocated;
            return 0;
        }
        // (The most taken between two presents and the presents counted start again with each call.)
        w[LA_LG + LG_RING_FRAME_MOST] = atomic_exchange(&lg_v[LG_RING_FRAME_MOST], 0);
        w[LA_LG + LG_RING_FRAMES] = atomic_exchange(&lg_v[LG_RING_FRAMES], 0);
        w[LA_LG + LG_RING_UNITS] = atomic_exchange(&lg_v[LG_RING_UNITS], 0);
        if (how == 0) return 0;
        w[LA_WORKING_SET] = device.recommendedMaxWorkingSetSize;
        os_unfair_lock_lock(&residency_lock);
        w[LA_RESIDENT_SET] = residency.allocatedSize;
        w[LA_RESIDENT_SET_N] = residency.allocationCount;
        os_unfair_lock_unlock(&residency_lock);
        w[LA_WRAPS] = (u64)atomic_load(&mem_wrap);
        w[LA_BUFFERS] = (u64)atomic_load(&mem_buf);
        w[LA_TEXTURES] = (u64)atomic_load(&mem_tex);
        os_unfair_lock_lock(&tex_heap_lock);
        for (id<MTLHeap> h in tex_heaps) { w[LA_TEX_HEAPS] += h.size; w[LA_TEX_USED] += h.usedSize; w[LA_TEX_N]++; }
        for (id<MTLHeap> h in rt_heaps) { w[LA_RT_HEAPS] += h.size; w[LA_RT_USED] += h.usedSize; w[LA_RT_N]++; }
        os_unfair_lock_unlock(&tex_heap_lock);
        os_unfair_lock_lock(&buf_heap_lock);
        for (id<MTLHeap> h in buf_heaps) { w[LA_BUF_HEAPS] += h.size; w[LA_BUF_USED] += h.usedSize; w[LA_BUF_N]++; }
        os_unfair_lock_unlock(&buf_heap_lock);
        for (int i = 0; i < LG_N; i++) {
            if (i != LG_RING_FRAME_MOST && i != LG_RING_FRAMES && i != LG_RING_UNITS) w[LA_LG + i] = atomic_load(&lg_v[i]);
        }
        w[LA_RING_PASS_MOST] = pull_ring_buf || pull_head_buf ? ph_largest() : 0;
        w[LA_ARCHIVES_N] = (u64)arc_loaded_n;
        w[LA_ARCHIVES_BYTES] = arc_loaded;
        os_unfair_lock_lock(&ir_cache_lock);
        w[LA_IR_CACHE_N] = ir_cache.count;
        os_unfair_lock_unlock(&ir_cache_lock);
        w[LA_ARCHIVE_SEGMENTS] = (u64)arc_segs;
        w[LA_ARCHIVE_RUN_BYTES] = arc_run_done + arc_size;
        w[LA_SEQ] = atomic_load(&lg_seq);
        memcpy(&w[LA_AT_DEVICE], lg_at_device, sizeof lg_at_device);
        memcpy(&w[LA_BEFORE_ARCHIVES], lg_before_archives, sizeof lg_before_archives);
        memcpy(&w[LA_AFTER_ARCHIVES], lg_after_archives, sizeof lg_after_archives);
        if (census) lg_census(&w[LA_REGIONS], &w[LA_REGION_N], &w[LA_REGION_NS]);
    }
    return 0;
}
// VICTORY_MEMORY_LEDGER: a pipeline's making (entries 6 and 12, their libraries and archive lookups with them) counts
// the device's growth across it as its size if no allocation or free of ours, and no other making, came meanwhile.
static NTSTATUS lg_measured(NTSTATUS (*fn)(void *), void *p)
{
    if (!lg_on() || !device) return fn(p);
    const u64 s0 = atomic_fetch_add(&lg_seq, 1) + 1;
    const u64 d0 = device.currentAllocatedSize;
    const NTSTATUS r = fn(p);
    const u64 d1 = device.currentAllocatedSize;
    const u64 s1 = atomic_fetch_add(&lg_seq, 1);
    atomic_fetch_add(&lg_v[LG_PIPE_N], 1);
    if (s1 == s0 && d1 >= d0) {
        atomic_fetch_add(&lg_v[LG_PIPE_BYTES], d1 - d0);
        atomic_fetch_add(&lg_v[LG_PIPE_SAMPLES], 1);
    }
    return r;
}
#define CT(i, fn) static NTSTATUS fn##_ct(void *p) { if (!ct_on()) return fn(p); u64 t = now_ns(); NTSTATUS r = fn(p); ct_note(i, now_ns() - t); return r; }
CT(0, init) CT(1, nop) CT(2, make_layer) CT(3, present) CT(4, wrap) CT(5, release_handle) CT(6, make_pipeline) CT(7, submit) CT(8, wait_serial)
CT(9, make_texture) CT(10, make_sampler) CT(11, texture_region) CT(12, make_graphics) CT(13, make_depth) CT(14, make_view) CT(15, make_buffer_view)
CT(16, make_buffer) CT(17, promote_texture)
static NTSTATUS make_pipeline_lg(void *p) { return lg_measured(make_pipeline_ct, p); }
static NTSTATUS make_graphics_lg(void *p) { return lg_measured(make_graphics_ct, p); }

// 35 (VICTORY_EXIT_BY_HOST=1 in the layer; ABI 39): the process ends here and now, with the exit code at `p`
// (a 32-bit word): the system's own end of a process, not the Windows side's. (A run of 22 December hung in
// the Windows side's end: after NtTerminateProcess a thread waited for Wine's lock of the address space.)
static NTSTATUS process_exit(void *p)
{
    const int code = p ? (int)*(const uint32_t *)p : 0;
    fprintf(stderr, "victory_metal: the process ends here (_exit, code %d)\n", code);
    fflush(stderr);
    fflush(stdout);
    _exit(code);
}

// An entry whose function is gone: its place in the table stays, so that no entry after it changes its number.
static NTSTATUS entry_gone(void *p) { (void)p; return 0; }
__attribute__((visibility("default"))) const void *__wine_unix_call_funcs[] = {
    init_ct,
    nop_ct,
    make_layer_ct,
    present_ct,
    wrap_ct,
    release_handle_ct,
    make_pipeline_lg,
    submit_ct,
    wait_serial_ct,
    make_texture_ct,
    make_sampler_ct,
    texture_region_ct,
    make_graphics_lg,
    make_depth_ct,
    make_view_ct,
    make_buffer_view_ct,
    make_buffer_ct,
    promote_texture_ct,
    mach_match,
    mach_look,
    mach_name,
    mach_poll,
    thread_cpu,
    entry_gone, // 23: was the tests' count of a measure since removed; the place stays, the numbers after it too
    bf_count,
    ph_test,
    ledger,
    resident,
    pg_test,
    core_wait,
    placed,
    fg_pace_test,
    skip_test,
    tls_key,
    present_test,
    process_exit,
    pr_test,
    hdr_display,
    hdr_test,
    thread_level,
    fg_frame_test,
    up_clamp_test,
};
OBJC
} | /usr/bin/clang -arch x86_64 -mmacosx-version-min=15.0 -O3 -g -fobjc-arc -fvisibility=hidden \
    -Wall -Wno-unused-function -dynamiclib -install_name @rpath/victory_metal.so -o "$so" \
    -x objective-c - -framework Metal -framework MetalFX -framework QuartzCore -framework Foundation -framework ImageIO -framework CoreGraphics
codesign -s - -f "$so" 2>/dev/null

"$cc" -O2 -shared -o "$dll" -x c - <<'C'
/* The PE side of the Metal bridge: nothing but a module for Wine to bind
   victory_metal.so to. VIctory finds the library's calls through ntdll. */
#include <windows.h>
BOOL WINAPI DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved)
{
    (void)instance; (void)reason; (void)reserved;
    return TRUE;
}
C
# Wine treats a PE file as builtin when "Wine builtin DLL" and a NUL are at
# offset 0x40 (server/mapping.c). That is in the DOS stub, before the PE
# header (its offset is the 32-bit word at 0x3c), which must start at 0x60
# or later for the 32 bytes to fit.
pe=$(od -An -t u4 -j 60 -N 4 "$dll" | tr -d ' ')
[ "$pe" -ge 96 ] || { echo "$dll: PE header at $pe, inside the builtin mark" >&2; exit 1; }
{ printf 'Wine builtin DLL'; head -c 16 /dev/zero; } | dd of="$dll" bs=1 seek=64 conv=notrunc 2>/dev/null
nm -gU "$so" | grep -q ___wine_unix_call_funcs || { echo "$so: no __wine_unix_call_funcs" >&2; exit 1; }
