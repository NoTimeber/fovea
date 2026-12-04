//! Desktop single-instance lock (v0.3, delivered with the system tray): at most one Fovea process
//! per user and database, so two processes never write the same SQLite file.
//!
//! Windows: a named mutex in the session's `Local\` namespace whose name is derived from the
//! database path. That path already lives under the user's profile, so the lock is per user; a
//! different user (for example "Run as different user" in the same session) gets a different name
//! and keeps their own instance. The kernel destroys the mutex when its last handle closes,
//! including when the owning process crashes, so a crash never leaves a stale lock behind, unlike
//! a lock file.
//!
//! A second launch does not open the database. It finds the running instance's hidden tray host
//! window by its class name (derived from the same key), lets that process take the foreground,
//! posts it [`crate::tray::WM_FOVEA_ACTIVATE`], and exits successfully.
//!
//! Other platforms have no lock yet: every launch is the primary instance, as before.

use std::path::Path;
use std::time::Duration;

/// How long a second launch keeps looking for the running instance's window: covers a first
/// instance that holds the lock but is still opening (or migrating) the database.
pub(crate) const ACTIVATION_WAIT: Duration = Duration::from_secs(5);

/// The per-user, per-database key behind the lock name and the tray host window class.
pub(crate) fn instance_key_for_database(db_path: &Path) -> String {
    instance_key_from(&db_path.to_string_lossy(), cfg!(windows))
}

/// Pure form of [`instance_key_for_database`]. Windows paths are case-insensitive and accept
/// either slash, so they are normalised first; the hash is spelled out (FNV-1a, 64-bit) rather
/// than taken from `std`, whose hasher may change between Rust releases and would then let an old
/// and a new Fovea build miss each other.
pub(crate) fn instance_key_from(path: &str, case_insensitive: bool) -> String {
    let normalized = if case_insensitive {
        path.replace('/', "\\").to_lowercase()
    } else {
        path.to_owned()
    };
    format!("Fovea.{:016x}", fnv1a_64(normalized.as_bytes()))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(OFFSET_BASIS, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(PRIME)
    })
}

/// Kernel object name of the lock for `instance_key`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn mutex_name(instance_key: &str) -> String {
    format!("Local\\{instance_key}.Instance")
}

/// Whether this process may open the database.
pub(crate) enum InstanceRole {
    /// No other instance holds the lock; keep the guard alive until the process ends.
    Primary(InstanceLock),
    /// Another instance is running: hand over with [`activate_primary`] and exit.
    Secondary,
}

/// How a `CreateMutexW` call turned out.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MutexOutcome {
    /// Created the mutex: this is the primary instance.
    Created,
    /// The mutex already exists (`ERROR_ALREADY_EXISTS`), or exists but cannot be opened
    /// (`ERROR_ACCESS_DENIED`, for example created by an elevated instance of the same user).
    HeldElsewhere,
    /// The lock could not be checked at all. Startup goes on without it rather than locking the
    /// user out of their data; SQLite's own locking still keeps the file consistent.
    Unavailable,
}

#[cfg_attr(not(windows), allow(dead_code))]
const ERROR_ACCESS_DENIED: u32 = 5;
#[cfg_attr(not(windows), allow(dead_code))]
const ERROR_ALREADY_EXISTS: u32 = 183;

/// Pure classification of `CreateMutexW`'s result and the `GetLastError` read right after it.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn classify_create_mutex(handle_is_null: bool, last_error: u32) -> MutexOutcome {
    match (handle_is_null, last_error) {
        (false, ERROR_ALREADY_EXISTS) | (true, ERROR_ACCESS_DENIED) => MutexOutcome::HeldElsewhere,
        (false, _) => MutexOutcome::Created,
        (true, _) => MutexOutcome::Unavailable,
    }
}

/// Takes the single-instance lock for `instance_key`.
pub(crate) fn acquire(instance_key: &str) -> InstanceRole {
    #[cfg(windows)]
    {
        win32::acquire(instance_key)
    }
    #[cfg(not(windows))]
    {
        let _ = instance_key;
        InstanceRole::Primary(InstanceLock { _private: () })
    }
}

/// Asks the instance holding the lock for `instance_key` to show its main window, waiting up to
/// `wait` for its tray host window to appear. Returns whether the request was delivered.
pub(crate) fn activate_primary(instance_key: &str, wait: Duration) -> bool {
    #[cfg(windows)]
    {
        win32::activate_primary(instance_key, wait)
    }
    #[cfg(not(windows))]
    {
        let _ = (instance_key, wait);
        false
    }
}

/// Guard of the single-instance lock; released when dropped or when the process ends.
#[cfg(windows)]
pub(crate) struct InstanceLock {
    /// Mutex handle; null when the lock was [`MutexOutcome::Unavailable`].
    handle: *mut std::ffi::c_void,
}

/// Guard of the single-instance lock (nothing to hold on this platform yet).
#[cfg(not(windows))]
pub(crate) struct InstanceLock {
    _private: (),
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32 {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::time::{Duration, Instant};

    use super::{InstanceLock, InstanceRole, MutexOutcome, classify_create_mutex, mutex_name};
    use crate::tray::{WM_FOVEA_ACTIVATE, host_window_class};

    type Bool = i32;
    type Handle = *mut c_void;

    /// Pause between looks for the primary instance's window while it is still starting.
    const ACTIVATION_POLL: Duration = Duration::from_millis(100);

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(
            lp_mutex_attributes: *const c_void,
            b_initial_owner: Bool,
            lp_name: *const u16,
        ) -> Handle;
        fn CloseHandle(h_object: Handle) -> Bool;
        fn GetLastError() -> u32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn FindWindowW(lp_class_name: *const u16, lp_window_name: *const u16) -> Handle;
        fn GetWindowThreadProcessId(h_wnd: Handle, lpdw_process_id: *mut u32) -> u32;
        fn AllowSetForegroundWindow(dw_process_id: u32) -> Bool;
        fn PostMessageW(h_wnd: Handle, msg: u32, w_param: usize, l_param: isize) -> Bool;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn acquire(instance_key: &str) -> InstanceRole {
        let name = wide(&mutex_name(instance_key));
        // SAFETY: `name` is NUL-terminated and outlives the call; default security and no
        // initial ownership (only the object's existence matters). `GetLastError` is read
        // immediately after, before any other Win32 call can overwrite it.
        let (handle, last_error) = unsafe {
            let handle = CreateMutexW(null(), 0, name.as_ptr());
            (handle, GetLastError())
        };
        match classify_create_mutex(handle.is_null(), last_error) {
            MutexOutcome::Created => InstanceRole::Primary(InstanceLock { handle }),
            MutexOutcome::Unavailable => InstanceRole::Primary(InstanceLock { handle: null_mut() }),
            MutexOutcome::HeldElsewhere => {
                if !handle.is_null() {
                    // SAFETY: `handle` was opened above and is closed once here.
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                }
                InstanceRole::Secondary
            }
        }
    }

    pub(super) fn activate_primary(instance_key: &str, wait: Duration) -> bool {
        let class = wide(&host_window_class(instance_key));
        let deadline = Instant::now() + wait;
        loop {
            // SAFETY: `class` is NUL-terminated; a null title matches any window of the class.
            let hwnd = unsafe { FindWindowW(class.as_ptr(), null()) };
            if !hwnd.is_null() {
                let mut pid = 0u32;
                // SAFETY: `hwnd` came from `FindWindowW`; a window that has gone away since only
                // makes these calls fail. This process was just started by the user, so it may
                // pass its right to take the foreground on to the running instance.
                let posted = unsafe {
                    GetWindowThreadProcessId(hwnd, &mut pid);
                    if pid != 0 {
                        let _ = AllowSetForegroundWindow(pid);
                    }
                    PostMessageW(hwnd, WM_FOVEA_ACTIVATE, 0, 0) != 0
                };
                if posted {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(ACTIVATION_POLL);
        }
    }

    impl Drop for InstanceLock {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: the handle came from `CreateMutexW` and is closed exactly once.
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        MutexOutcome, classify_create_mutex, instance_key_for_database, instance_key_from,
        mutex_name,
    };

    #[test]
    fn instance_key_is_stable_per_database_and_case_insensitive_on_windows() {
        let alice = r"C:\Users\Alice\AppData\Roaming\Fovea\fovea.db";
        let key = instance_key_from(alice, true);
        assert!(key.starts_with("Fovea."), "{key}");
        assert_eq!(key.len(), "Fovea.".len() + 16);
        // Fixed algorithm: the same path gives the same key in every build.
        assert_eq!(key, instance_key_from(alice, true));
        assert_eq!(
            key,
            instance_key_from("c:/users/ALICE/appdata/roaming/fovea/FOVEA.DB", true),
            "Windows paths differ only in case and slashes"
        );
        let bob = instance_key_from(r"C:\Users\Bob\AppData\Roaming\Fovea\fovea.db", true);
        assert_ne!(key, bob, "each user's database gets its own lock");
        assert_ne!(
            instance_key_from("/home/alice/.local/share/fovea/fovea.db", false),
            instance_key_from("/home/alice/.local/share/fovea/FOVEA.db", false),
            "case matters on case-sensitive file systems"
        );
        // FNV-1a reference value for the empty input.
        assert_eq!(instance_key_from("", false), "Fovea.cbf29ce484222325");
        assert_eq!(
            instance_key_for_database(Path::new(alice)),
            instance_key_from(alice, cfg!(windows))
        );
        assert_eq!(mutex_name("Fovea.0123"), r"Local\Fovea.0123.Instance");
    }

    #[test]
    fn create_mutex_results_are_classified() {
        assert_eq!(classify_create_mutex(false, 0), MutexOutcome::Created);
        assert_eq!(
            classify_create_mutex(false, 183),
            MutexOutcome::HeldElsewhere
        );
        assert_eq!(classify_create_mutex(true, 5), MutexOutcome::HeldElsewhere);
        assert_eq!(classify_create_mutex(true, 87), MutexOutcome::Unavailable);
    }

    #[cfg(windows)]
    #[test]
    fn lock_admits_one_primary_and_is_released_with_its_guard() {
        use super::{InstanceRole, acquire};

        let key = format!("Fovea.test-{}", uuid::Uuid::new_v4().simple());
        let first = match acquire(&key) {
            InstanceRole::Primary(lock) => lock,
            InstanceRole::Secondary => panic!("a fresh key must make this the primary instance"),
        };
        assert!(
            matches!(acquire(&key), InstanceRole::Secondary),
            "a second launch must see the lock"
        );
        drop(first);
        // Dropping the guard closes the last handle, as a crash would: the next launch is primary.
        let again = acquire(&key);
        assert!(matches!(again, InstanceRole::Primary(_)));
        drop(again);
    }

    #[cfg(windows)]
    #[test]
    fn second_launch_activates_the_running_instance_through_its_tray_host() {
        use std::time::{Duration, Instant};

        use super::activate_primary;
        use crate::tray::TrayHost;

        let key = format!("Fovea.test-{}", uuid::Uuid::new_v4().simple());
        assert!(
            !activate_primary(&key, Duration::ZERO),
            "nothing to activate without a running instance"
        );

        let host = TrayHost::start_without_icon(&key).expect("create hidden tray host window");
        let second_launch = {
            let key = key.clone();
            std::thread::spawn(move || activate_primary(&key, Duration::from_secs(5)))
        };
        assert!(
            second_launch.join().expect("activation thread"),
            "the second launch must find the host window"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while host.activation_count() == 0 && Instant::now() < deadline {
            host.pump_messages();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(host.activation_count(), 1);
    }
}
