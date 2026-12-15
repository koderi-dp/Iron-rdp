#![cfg(windows)]
#![expect(
    non_snake_case,
    non_camel_case_types,
    reason = "WDK and IddCx ABI names follow Windows header casing"
)]
#![cfg_attr(
    not(ironrdp_idd_link),
    expect(
        dead_code,
        reason = "non-WDK builds compile the ABI surface without linking the driver callbacks"
    )
)]
#![expect(
    clippy::as_conversions,
    reason = "IddCx and WDF ABI glue converts opaque handles and header-defined integer fields"
)]

mod adapter;
#[cfg(any(test, ironrdp_idd_link))]
mod iddcx;
mod monitor;
mod remote;
mod swapchain;
#[cfg(any(test, ironrdp_idd_link))]
mod wdf;

pub use adapter::IronRdpIddAdapter;
pub use monitor::IronRdpIddMonitor;
pub use remote::{handle_session_transition, set_display_config};
pub use swapchain::SwapChainProcessor;

use core::ffi::c_void;
use windows::Win32::Foundation::HINSTANCE;
use windows_core::BOOL;

pub type NTSTATUS = i32;

#[expect(
    clippy::cast_possible_truncation,
    reason = "The assertion guarantees each native ABI size fits its 32-bit Size field."
)]
pub(crate) const fn abi_size_u32<T>() -> u32 {
    let size = size_of::<T>();
    assert!(size <= 0xFFFF_FFFFusize);
    size as u32
}

pub const STATUS_SUCCESS: NTSTATUS = 0;

pub const fn ntstatus_from_u32(value: u32) -> NTSTATUS {
    i32::from_ne_bytes(value.to_ne_bytes())
}

pub const fn ntstatus_to_u32(value: NTSTATUS) -> u32 {
    u32::from_ne_bytes(value.to_ne_bytes())
}

pub const STATUS_NOT_SUPPORTED: NTSTATUS = ntstatus_from_u32(0xC000_00BB);
pub const STATUS_UNSUCCESSFUL: NTSTATUS = ntstatus_from_u32(0xC000_0001);

/// Runs the body of a callback Windows calls, so that a panic in it cannot unwind into Windows.
///
/// A panic that reaches an `extern "system"` boundary aborts the driver host and takes the
/// session's display with it; here it becomes `STATUS_UNSUCCESSFUL`. This is the last line: the
/// callbacks are written not to panic.
pub(crate) fn guard_callback(callback: &str, body: impl FnOnce() -> NTSTATUS) -> NTSTATUS {
    // The shared state the bodies touch is behind locks whose poisoning every user tolerates.
    match std::panic::catch_unwind(core::panic::AssertUnwindSafe(body)) {
        Ok(status) => status,
        Err(_) => {
            debug_trace(&format!("{callback}: panicked; returning STATUS_UNSUCCESSFUL"));
            STATUS_UNSUCCESSFUL
        }
    }
}

/// Like [`guard_callback`], for callbacks that return nothing.
pub(crate) fn guard_void_callback(callback: &str, body: impl FnOnce()) {
    if std::panic::catch_unwind(core::panic::AssertUnwindSafe(body)).is_err() {
        debug_trace(&format!("{callback}: panicked"));
    }
}

pub(crate) const IDD_RUNTIME_ROOT: &str = r"C:\ProgramData\IronRDP\Idd";
pub(crate) const IDD_RUNTIME_STATE_FILE: &str = r"C:\ProgramData\IronRDP\Idd\runtime-config.txt";
/// The driver's debug log is written only when this environment variable of the driver host names
/// a file. It is off by default.
pub(crate) const IDD_DEBUG_TRACE_SETTING: &str = "IRONRDP_IDD_DEBUG_TRACE_FILE";

/// The debug log stops growing at this size; later lines are dropped.
pub(crate) const IDD_DEBUG_TRACE_CAP: u64 = 4 * 1024 * 1024;

pub(crate) fn debug_trace(message: &str) {
    debug_trace_to(std::env::var_os(IDD_DEBUG_TRACE_SETTING).as_deref(), message);
}

fn debug_trace_to(setting: Option<&std::ffi::OsStr>, message: &str) {
    let Some(path) = setting.filter(|path| !path.is_empty()) else {
        return;
    };

    // SAFETY: Reading the calling thread ID has no preconditions.
    let thread_id = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    let line = format!("pid={} tid={thread_id} {message}\n", std::process::id());
    let _ = append_capped(std::path::Path::new(path), line.as_bytes(), IDD_DEBUG_TRACE_CAP);
}

/// Appends `bytes` to the file at `path` unless that would take it past `cap` bytes.
///
/// Returns whether the bytes were written. Writers in this process are serialized, so the file
/// never passes the cap from this process.
fn append_capped(path: &std::path::Path, bytes: &[u8], cap: u64) -> std::io::Result<bool> {
    use std::io::Write as _;

    static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = WRITE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let length = file.metadata()?.len();
    let added = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if length.checked_add(added).is_none_or(|total| cap < total) {
        return Ok(false);
    }
    file.write_all(bytes)?;
    Ok(true)
}

// Opaque stand-ins for WDK types. The real UMDF/KMDF integration will replace these.
#[repr(C)]
pub struct DRIVER_OBJECT {
    _private: [u8; 0],
}

#[repr(C)]
pub struct UNICODE_STRING {
    pub Length: u16,
    pub MaximumLength: u16,
    pub Buffer: *mut u16,
}

// Size and offsets from `UNICODE_STRING` in the Windows SDK, as `wdf.h` uses it.
const _: () = {
    assert!(size_of::<UNICODE_STRING>() == 16);
    assert!(core::mem::offset_of!(UNICODE_STRING, Length) == 0);
    assert!(core::mem::offset_of!(UNICODE_STRING, MaximumLength) == 2);
    assert!(core::mem::offset_of!(UNICODE_STRING, Buffer) == 8);
};

// Opaque IDDCX handles (IddCx types come from WDK headers / import libs).
pub type IDDCX_ADAPTER = *mut c_void;
pub type IDDCX_MONITOR = *mut c_void;
pub type IDDCX_SWAPCHAIN = *mut c_void;

#[unsafe(no_mangle)]
pub extern "system" fn DllMain(_: HINSTANCE, _: u32, _: *mut c_void) -> BOOL {
    BOOL(1) // TRUE
}

#[unsafe(no_mangle)]
pub extern "system" fn DriverEntry(
    driver_object: *mut DRIVER_OBJECT,
    registry_path: *const UNICODE_STRING,
) -> NTSTATUS {
    guard_callback("DriverEntry", || driver_entry(driver_object, registry_path))
}

fn driver_entry(driver_object: *mut DRIVER_OBJECT, registry_path: *const UNICODE_STRING) -> NTSTATUS {
    #[cfg(ironrdp_idd_link)]
    {
        debug_trace("DriverEntry: entered");
        debug_trace("SESSION_PROOF_IDD_DRIVER_ENTRY");
        tracing::info!("SESSION_PROOF_IDD_DRIVER_ENTRY");
        let config = wdf::WDF_DRIVER_CONFIG {
            Size: abi_size_u32::<wdf::WDF_DRIVER_CONFIG>(),
            EvtDriverDeviceAdd: Some(adapter::device_add),
            EvtDriverUnload: None,
            DriverInitFlags: 0,
            // Pool tag "iIDD" — identifies driver allocations in WDK memory tools.
            DriverPoolTag: u32::from_ne_bytes(*b"iIDD"),
        };
        tracing::info!(
            config_size = config.Size,
            device_add_set = config.EvtDriverDeviceAdd.is_some(),
            "DriverEntry invoking WdfDriverCreate"
        );
        // SAFETY: driver_object and registry_path are valid pointers from the WDF kernel reflector.
        let status = unsafe { wdf::driver_create(driver_object, registry_path, &config) };
        debug_trace(&format!(
            "DriverEntry: WdfDriverCreate returned status=0x{:08X}",
            ntstatus_to_u32(status)
        ));
        if status < 0 {
            tracing::error!(
                status,
                status_hex = format_args!("0x{:08X}", ntstatus_to_u32(status)),
                "WdfDriverCreate failed"
            );
        } else {
            tracing::info!(
                status,
                status_hex = format_args!("0x{:08X}", ntstatus_to_u32(status)),
                "WdfDriverCreate succeeded"
            );
        }
        return status;
    }

    // Stub path for cargo check / non-WDK builds.
    let _ = (driver_object, registry_path);
    // Exercise the callback table to catch type mismatches at compile time.
    let _ = iddcx_callback_table();
    tracing::info!("ironrdp-idd DriverEntry called (stub \u{2014} build with IRONRDP_IDD_LINK=1 for real driver)");
    STATUS_SUCCESS
}

#[derive(Clone, Copy)]
struct IddCxCallbackTable {
    adapter_init_finished:
        extern "system" fn(IDDCX_ADAPTER, *const adapter::IDARG_IN_ADAPTER_INIT_FINISHED) -> NTSTATUS,
    adapter_commit_modes: extern "system" fn(IDDCX_ADAPTER, *const adapter::IDARG_IN_COMMITMODES) -> NTSTATUS,

    parse_monitor_description: extern "system" fn(
        *const monitor::IDARG_IN_PARSEMONITORDESCRIPTION,
        *mut monitor::IDARG_OUT_PARSEMONITORDESCRIPTION,
    ) -> NTSTATUS,
    monitor_get_default_description_modes: extern "system" fn(
        IDDCX_MONITOR,
        *const monitor::IDARG_IN_GETDEFAULTDESCRIPTIONMODES,
        *mut monitor::IDARG_OUT_GETDEFAULTDESCRIPTIONMODES,
    ) -> NTSTATUS,
    monitor_query_target_modes: extern "system" fn(
        IDDCX_MONITOR,
        *const monitor::IDARG_IN_QUERYTARGETMODES,
        *mut monitor::IDARG_OUT_QUERYTARGETMODES,
    ) -> NTSTATUS,
    monitor_assign_swapchain: extern "system" fn(IDDCX_MONITOR, *const monitor::IDARG_IN_SETSWAPCHAIN) -> NTSTATUS,
    monitor_unassign_swapchain: extern "system" fn(IDDCX_MONITOR) -> NTSTATUS,
    monitor_get_physical_size:
        extern "system" fn(IDDCX_MONITOR, *mut monitor::IDARG_OUT_MONITORGETPHYSICALSIZE) -> NTSTATUS,
}

fn iddcx_callback_table() -> IddCxCallbackTable {
    IddCxCallbackTable {
        adapter_init_finished: adapter::adapter_init_finished,
        adapter_commit_modes: adapter::adapter_commit_modes,
        parse_monitor_description: monitor::parse_monitor_description,
        monitor_get_default_description_modes: monitor::monitor_get_default_description_modes,
        monitor_query_target_modes: monitor::monitor_query_target_modes,
        monitor_assign_swapchain: monitor::monitor_assign_swapchain,
        monitor_unassign_swapchain: monitor::monitor_unassign_swapchain,
        monitor_get_physical_size: monitor::monitor_get_physical_size,
    }
}

#[cfg(test)]
mod adapter_tests;

#[cfg(test)]
mod callback_guard_tests {
    #[test]
    fn a_panicking_callback_body_returns_a_failure_status() {
        // oracle: plan 6 task 12, no panic unwinds across an extern "system" callback.
        let status = super::guard_callback("test callback", || panic!("callback body panicked"));
        assert_eq!(status, super::STATUS_UNSUCCESSFUL);
    }

    #[test]
    fn a_returning_callback_body_keeps_its_status() {
        // oracle: mutant replacing every status with the panic status.
        assert_eq!(super::guard_callback("test callback", || 0x4000_0000), 0x4000_0000);
    }

    #[test]
    fn a_panicking_void_callback_body_returns() {
        // oracle: plan 6 task 12, no panic unwinds across an extern "system" callback.
        super::guard_void_callback("test callback", || panic!("callback body panicked"));
    }
}

#[cfg(test)]
mod debug_trace_tests {
    use std::path::PathBuf;

    fn former_default_logs() -> Vec<PathBuf> {
        vec![
            PathBuf::from(r"C:\ProgramData\IronRDP\Idd\ironrdp-idd-debug.log"),
            PathBuf::from(r"C:\Windows\Temp\ironrdp-idd-debug.log"),
            std::env::temp_dir().join("ironrdp-idd-debug.log"),
        ]
    }

    fn lengths(paths: &[PathBuf]) -> Vec<Option<u64>> {
        paths
            .iter()
            .map(|path| std::fs::metadata(path).ok().map(|metadata| metadata.len()))
            .collect()
    }

    #[test]
    fn nothing_is_written_without_the_setting() {
        // oracle: plan 6 task 12, the log is off unless a setting turns it on.
        assert!(
            std::env::var_os("IRONRDP_IDD_DEBUG_TRACE_FILE").is_none(),
            "run the tests without IRONRDP_IDD_DEBUG_TRACE_FILE"
        );
        let paths = former_default_logs();
        let before = lengths(&paths);

        super::debug_trace("debug_trace_tests: must not be written");

        assert_eq!(lengths(&paths), before, "a log file was written without the setting");
    }

    fn test_log(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("ironrdp-idd-trace-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir(&directory).expect("create test directory");
        directory.join("trace.log")
    }

    #[test]
    fn the_setting_names_the_log_file() {
        // oracle: mutant writing elsewhere than the file the setting names.
        let path = test_log("named");

        super::debug_trace_to(Some(path.as_os_str()), "first line");
        let content = std::fs::read_to_string(&path).expect("read trace");
        std::fs::remove_dir_all(path.parent().expect("test directory")).expect("remove test directory");

        assert!(content.ends_with(" first line\n"), "unexpected trace: {content:?}");
    }

    #[test]
    fn an_empty_setting_writes_nothing() {
        // oracle: mutant treating an empty value as a relative file name.
        let paths = former_default_logs();
        let before = lengths(&paths);

        super::debug_trace_to(Some(std::ffi::OsStr::new("")), "must not be written");

        assert_eq!(lengths(&paths), before);
    }

    #[test]
    fn the_log_stops_growing_at_the_cap() {
        // oracle: plan 6 task 12, the log is capped in size.
        let path = test_log("cap");
        std::fs::write(
            &path,
            vec![b'x'; usize::try_from(super::IDD_DEBUG_TRACE_CAP - 8).expect("cap fits usize")],
        )
        .expect("fill trace to just under the cap");

        super::debug_trace_to(Some(path.as_os_str()), "a line longer than the room that is left");
        let after_one = std::fs::metadata(&path).expect("trace metadata").len();
        super::debug_trace_to(Some(path.as_os_str()), "another");
        let after_two = std::fs::metadata(&path).expect("trace metadata").len();
        std::fs::remove_dir_all(path.parent().expect("test directory")).expect("remove test directory");

        assert_eq!(super::IDD_DEBUG_TRACE_CAP, 4 * 1024 * 1024);
        assert_eq!(after_one, super::IDD_DEBUG_TRACE_CAP - 8);
        assert_eq!(after_two, super::IDD_DEBUG_TRACE_CAP - 8);
    }

    #[test]
    fn appends_fill_up_to_the_cap_and_no_further() {
        // oracle: mutant comparing against the cap before adding the new line's length.
        let path = test_log("fill");
        let mut written = 0u64;
        while super::append_capped(&path, b"0123456789", 95).expect("append") {
            written += 10;
        }
        let length = std::fs::metadata(&path).expect("trace metadata").len();
        std::fs::remove_dir_all(path.parent().expect("test directory")).expect("remove test directory");

        assert_eq!(written, 90);
        assert_eq!(length, 90);
    }
}
