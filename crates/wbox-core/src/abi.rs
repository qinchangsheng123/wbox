//! 插件 ABI 版本（zip 包 Rust 插件契约）。
//! Plugin trait / TickEnv 布局变化时必须 +1；加载器拒载不匹配的 DLL。

pub const ABI_VERSION: u32 = 2;

/// 导出标准 WBOX Rust cdylib 插件入口（wbox_abi_version / wbox_plugin_new / wbox_plugin_drop）。
/// 构造与析构均包裹 catch_unwind，防止 panic 跨 FFI 边界 unwind，并确保在所属 DLL 堆内释放。
#[macro_export]
macro_rules! export_plugin {
    ($builder:path) => {
        #[no_mangle]
        pub extern "C" fn wbox_abi_version() -> u32 {
            $crate::abi::ABI_VERSION
        }

        #[no_mangle]
        pub extern "C" fn wbox_plugin_new() -> *mut ::std::ffi::c_void {
            match ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe($builder)) {
                Ok(plugin) => {
                    ::std::boxed::Box::into_raw(::std::boxed::Box::new(plugin))
                        as *mut ::std::ffi::c_void
                }
                Err(_) => ::std::ptr::null_mut(),
            }
        }

        #[no_mangle]
        pub extern "C" fn wbox_plugin_drop(ptr: *mut ::std::ffi::c_void) {
            if !ptr.is_null() {
                let _ = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| unsafe {
                    drop(::std::boxed::Box::from_raw(
                        ptr as *mut ::std::boxed::Box<dyn $crate::plugin::Plugin>,
                    ));
                }));
            }
        }
    };
}
