//! Shared by the binary and the counting allocator in the isolated lib tests.
//! An explicit jemalloc build takes precedence when both features are enabled.
#[cfg(all(feature = "mimalloc", not(feature = "jemalloc")))]
pub(crate) use mimalloc::MiMalloc as Heap;
#[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
pub(crate) use std::alloc::System as Heap;
#[cfg(feature = "jemalloc")]
pub(crate) use tikv_jemallocator::Jemalloc as Heap;

#[cfg(feature = "jemalloc")]
mod decay {
    // Darwin lacks purge threads in this build. A short reuse window keeps
    // large list replies from repeatedly purging and faulting the same pages,
    // yet returns most of the burst before an idle reactor stops allocating.
    #[cfg(target_vendor = "apple")]
    const OPTIONS: &std::ffi::CStr =
        c"background_thread:false,dirty_decay_ms:1,muzzy_decay_ms:0,narenas:2";
    #[cfg(target_env = "musl")]
    const OPTIONS: &std::ffi::CStr =
        c"background_thread:false,dirty_decay_ms:0,muzzy_decay_ms:0,narenas:2";
    #[cfg(not(any(target_vendor = "apple", target_env = "musl")))]
    const OPTIONS: &std::ffi::CStr = c"dirty_decay_ms:250,muzzy_decay_ms:0,narenas:2";

    // SAFETY: this is jemalloc's documented weak const char * configuration
    // hook. Export a thin pointer to permanent NUL-terminated storage before
    // the first allocation. Match tikv-jemalloc-sys's prefixed target list.
    #[used]
    #[cfg_attr(
        any(
            target_vendor = "apple",
            target_os = "android",
            target_os = "dragonfly"
        ),
        unsafe(export_name = "_rjem_malloc_conf")
    )]
    #[cfg_attr(
        not(any(
            target_vendor = "apple",
            target_os = "android",
            target_os = "dragonfly"
        )),
        unsafe(export_name = "malloc_conf")
    )]
    static MALLOC_CONF: &u8 = &OPTIONS.to_bytes_with_nul()[0];
}
