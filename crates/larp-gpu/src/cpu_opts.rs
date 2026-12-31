//! Host-side CPU switches. Resolve once before recording starts so every worker
//! sees the same policy, including paths reached during device initialization.

use std::sync::LazyLock;

macro_rules! switches {
    (
        on: { $($on_field:ident => $on_name:literal),+ $(,)? }
        off: { $($off_field:ident => $off_name:literal),* $(,)? }
    ) => {
        #[derive(Debug, PartialEq, Eq)]
        struct Options { $($on_field: bool,)+ $($off_field: bool,)* }

        impl Options {
            fn read(get: impl Fn(&str) -> Option<String>) -> Self {
                Self {
                    $($on_field: crate::perf_flags::default_on_flag(get($on_name).as_deref()),)+
                    $($off_field: crate::perf_flags::default_off_flag(get($off_name).as_deref()),)*
                }
            }
        }

        #[cfg(test)]
        pub(crate) const NAMES: &[&str] = &[$($on_name,)+ $($off_name,)*];

        static OPTIONS: LazyLock<Options> = LazyLock::new(|| Options::read(|name| std::env::var(name).ok()));

        $(#[inline]
        pub(crate) fn $on_field() -> bool { OPTIONS.$on_field })+
        $(#[inline]
        pub(crate) fn $off_field() -> bool { OPTIONS.$off_field })*

        /// Log the effective CPU policy once at title startup, outside the hot path.
        pub fn log_cpu_options() {
            tracing::info!($($on_field = $on_field(),)+ $($off_field = $off_field(),)* "GPU host CPU options");
        }

        #[test]
        fn each_switch_is_independent_and_respects_defaults() {
            let defaults = Options::read(|_| None);
            assert_eq!(defaults, Options { $($on_field: true,)+ $($off_field: false,)* });
            for disabled in [$($on_name),+] {
                for value in ["0", "off", "false", " NO "] {
                    let read = Options::read(|key| (disabled == key).then(|| value.to_owned()));
                    assert_eq!(read, Options { $($on_field: disabled != $on_name,)+ $($off_field: false,)* });
                }
            }
            for enabled in [$($off_name),*] {
                for value in ["1", "on", "true", " YES "] {
                    let read = Options::read(|key| (enabled == key).then(|| value.to_owned()));
                    assert_eq!(read, Options { $($on_field: true,)+ $($off_field: enabled == $off_name,)* });
                }
            }
            assert_eq!(Options::read(|_| Some("1".into())), Options { $($on_field: true,)+ $($off_field: true,)* });
            assert_eq!(Options::read(|_| Some("0".into())), Options { $($on_field: false,)+ $($off_field: false,)* });
        }
    };
}

switches! {
    on: {
        rt_fast_read => "LARP_RT_FAST_READ",
        rt_live_chunked => "LARP_RT_LIVE_CHUNKED",
        barriers_sorted_rt => "LARP_BARRIERS_SORTED_RT",
        heapfeed_fast => "LARP_HEAPFEED_FAST",
        desc_shape_fast => "LARP_DESC_SHAPE_FAST",
        upload_pool_v2 => "LARP_UPLOAD_POOL_V2",
    }
    off: {
        allocator_pool_opt => "LARP_ALLOCATOR_POOL_OPT",
        preload_16g_balanced => "LARP_PRELOAD_16G_BALANCED",
    }
}

#[test]
fn extra_allocator_retention_and_balanced_preload_require_explicit_opt_in() {
    let defaults = Options::read(|_| None);
    assert!(!defaults.allocator_pool_opt && !defaults.preload_16g_balanced);
    assert!(defaults.rt_fast_read && defaults.rt_live_chunked && defaults.barriers_sorted_rt);
    assert!(defaults.heapfeed_fast && defaults.desc_shape_fast && defaults.upload_pool_v2);

    let opt_in = Options::read(|key| (key == "LARP_ALLOCATOR_POOL_OPT").then(|| "1".into()));
    assert!(opt_in.allocator_pool_opt && !opt_in.preload_16g_balanced);
    let balanced = Options::read(|key| (key == "LARP_PRELOAD_16G_BALANCED").then(|| "1".into()));
    assert!(!balanced.allocator_pool_opt && balanced.preload_16g_balanced);
}
