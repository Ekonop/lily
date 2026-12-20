//! Hears Windows say the internet is back, for a song stopped offline, and
//! whether the connection is metered.

use std::{
    ffi::c_void,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::Notify;
use windows_sys::{
    Win32::{
        Foundation::{HANDLE, NO_ERROR, WIN32_ERROR},
        NetworkManagement::IpHelper::{
            CancelMibChangeNotify2, PNETWORK_CONNECTIVITY_HINT_CHANGE_CALLBACK,
        },
        Networking::WinSock::{
            NL_NETWORK_CONNECTIVITY_COST_HINT, NL_NETWORK_CONNECTIVITY_HINT,
            NL_NETWORK_CONNECTIVITY_LEVEL_HINT, NetworkConnectivityCostHintFixed,
            NetworkConnectivityCostHintVariable,
            NetworkConnectivityLevelHintConstrainedInternetAccess,
            NetworkConnectivityLevelHintInternetAccess, NetworkConnectivityLevelHintLocalAccess,
            NetworkConnectivityLevelHintNone,
        },
    },
    w,
};

/// `NotifyNetworkConnectivityHintChange` and `GetNetworkConnectivityHint`,
/// looked up, as importing them would stop the app starting before Windows
/// 10 2004.
type NotifyHintChange = unsafe extern "system" fn(
    PNETWORK_CONNECTIVITY_HINT_CHANGE_CALLBACK,
    *const c_void,
    bool,
    *mut HANDLE,
) -> WIN32_ERROR;
type GetHint = unsafe extern "system" fn(*mut NL_NETWORK_CONNECTIVITY_HINT) -> WIN32_ERROR;

/// Whether Windows takes the internet connection as metered, as one set so
/// in its settings or a mobile one; not where it can't say.
pub fn metered() -> bool {
    let Some(get) = get_hint() else {
        return false;
    };
    let mut hint = NL_NETWORK_CONNECTIVITY_HINT::default();
    // SAFETY: Windows' own function, writing only to a live local.
    let error = unsafe { get(&mut hint) };
    error == NO_ERROR && costs(hint.ConnectivityCost)
}

/// Whether Windows reports no internet access; false when online or unknown.
pub fn offline() -> bool {
    let Some(get) = get_hint() else {
        return false;
    };
    let mut hint = NL_NETWORK_CONNECTIVITY_HINT::default();
    // SAFETY: Windows' own function, writing only to a live local.
    let error = unsafe { get(&mut hint) };
    let level = hint.ConnectivityLevel;
    error == NO_ERROR
        && (level == NetworkConnectivityLevelHintNone
            || level == NetworkConnectivityLevelHintLocalAccess
            || level == NetworkConnectivityLevelHintConstrainedInternetAccess)
}

/// Whether data costs by the byte or past a cap, as Windows' metered does.
fn costs(cost: NL_NETWORK_CONNECTIVITY_COST_HINT) -> bool {
    cost == NetworkConnectivityCostHintFixed || cost == NetworkConnectivityCostHintVariable
}

#[derive(Default)]
struct Context {
    back: Notify,
    /// So a change while still online, such as a VPN coming up, says nothing.
    offline: AtomicBool,
}

/// Registered for Windows' network changes until dropped.
pub struct Online {
    handle: HANDLE,
    /// On the heap, so its address holds as `Online` moves.
    context: Arc<Context>,
}

// SAFETY: the registration may be cancelled from any thread.
unsafe impl Send for Online {}

impl Online {
    /// Listens from now on, or `None` where Windows can't say.
    pub fn watch() -> Option<Self> {
        let notify = notify_hint_change()?;
        let context = Arc::new(Context::default());
        let mut handle = std::ptr::null_mut();
        // SAFETY: `context` outlives the registration, which `Drop` cancels
        // before letting it go; the out pointer is to a live local.
        let error = unsafe {
            notify(
                Some(changed),
                Arc::as_ptr(&context).cast(),
                // The first callback says where things stand, setting `offline`.
                true,
                &mut handle,
            )
        };
        if error != NO_ERROR {
            log::warn!("could not watch the network: error {error}");
            return None;
        }
        Some(Self { handle, context })
    }

    /// Waits for the internet, then stops listening.
    pub async fn back(self) {
        self.context.back.notified().await;
    }
}

impl Drop for Online {
    fn drop(&mut self) {
        // SAFETY: `watch`'s handle, cancelled only here; success waits out a
        // running callback, so none reads `context` after.
        let error = unsafe { CancelMibChangeNotify2(self.handle) };
        if error != NO_ERROR {
            // Still registered, so callbacks may yet read it.
            std::mem::forget(Arc::clone(&self.context));
            log::warn!("could not stop watching the network: error {error}");
        }
    }
}

unsafe extern "system" fn changed(context: *const c_void, hint: NL_NETWORK_CONNECTIVITY_HINT) {
    // SAFETY: the `Context` `watch` registered, alive until cancelled.
    let context = unsafe { &*context.cast::<Context>() };
    if came_back(&context.offline, hint.ConnectivityLevel) {
        context.back.notify_one();
    }
}

/// Whether `level` has the internet after it was seen without.
fn came_back(offline: &AtomicBool, level: NL_NETWORK_CONNECTIVITY_LEVEL_HINT) -> bool {
    let online = level == NetworkConnectivityLevelHintInternetAccess;
    offline.swap(!online, Ordering::Relaxed) && online
}

fn notify_hint_change() -> Option<NotifyHintChange> {
    static FOUND: OnceLock<Option<NotifyHintChange>> = OnceLock::new();
    // SAFETY: a null-terminated literal, and Windows' own signature for it.
    *FOUND.get_or_init(|| unsafe {
        super::system_function(w!("iphlpapi.dll"), c"NotifyNetworkConnectivityHintChange")
    })
}

fn get_hint() -> Option<GetHint> {
    static FOUND: OnceLock<Option<GetHint>> = OnceLock::new();
    // SAFETY: a null-terminated literal, and Windows' own signature for it.
    *FOUND.get_or_init(|| unsafe {
        super::system_function(w!("iphlpapi.dll"), c"GetNetworkConnectivityHint")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Networking::WinSock::{
        NetworkConnectivityLevelHintConstrainedInternetAccess, NetworkConnectivityLevelHintNone,
    };

    #[test]
    fn tells_only_the_internet_coming_back() {
        let offline = AtomicBool::new(false);
        let online = NetworkConnectivityLevelHintInternetAccess;
        assert!(
            !came_back(&offline, online),
            "still the network it stopped on"
        );
        assert!(!came_back(&offline, online), "a change while online");
        assert!(!came_back(&offline, NetworkConnectivityLevelHintNone));
        assert!(!came_back(
            &offline,
            NetworkConnectivityLevelHintConstrainedInternetAccess
        ));
        assert!(came_back(&offline, online));
        assert!(!came_back(&offline, online), "once");
    }

    #[test]
    fn only_a_cost_is_metered() {
        use windows_sys::Win32::Networking::WinSock::{
            NetworkConnectivityCostHintUnknown, NetworkConnectivityCostHintUnrestricted,
        };
        assert!(costs(NetworkConnectivityCostHintFixed));
        assert!(costs(NetworkConnectivityCostHintVariable));
        assert!(!costs(NetworkConnectivityCostHintUnrestricted));
        assert!(!costs(NetworkConnectivityCostHintUnknown));
    }
}
