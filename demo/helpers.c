/* demo/helpers.c - kernel-shaped C helpers, the C side of the demo.
 * Shaped like rust/helpers/ in Linux 6.18: thin wrappers the Rust side calls
 * through the FFI. The Sleepability pass summarises them into
 * helpers.clsc_summary, which guardstate reads.
 */
typedef unsigned int gfp_t;
typedef unsigned long size_t;
#define __GFP_DIRECT_RECLAIM 0x400u
#define GFP_KERNEL 0xcc0u
#define GFP_ATOMIC 0x820u

struct mutex;
struct spinlock;
extern void mutex_lock(struct mutex *m);          /* blocking primitive          */
extern void *kmalloc(size_t size, gfp_t flags);   /* allocator, flags argument 1 */
extern void _raw_spin_unlock(struct spinlock *l); /* not a sleeper               */

void rust_helper_mutex_lock(struct mutex *m) { mutex_lock(m); }
void rust_helper_spin_unlock(struct spinlock *l) { _raw_spin_unlock(l); }

/* Forwards the caller's flags, like rust_helper_krealloc_node_align. */
void *rust_helper_kmalloc(size_t n, gfp_t flags) { return kmalloc(n, flags); }

/* Calls a function pointer the pass cannot resolve. */
typedef void (*callback_t)(void *);
void rust_helper_run_callback(callback_t cb, void *arg) { cb(arg); }

/* A helper that sleeps two calls deep. */
__attribute__((noinline)) static void wait_for_device(struct mutex *m) { mutex_lock(m); }
void rust_helper_device_sync(struct mutex *m) { wait_for_device(m); }
