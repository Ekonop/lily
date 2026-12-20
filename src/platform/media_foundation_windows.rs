// Shared runtime Media Foundation loader and COM/MF guards so Windows N still starts.

use std::{ffi::CStr, sync::OnceLock};

use windows::{
    Win32::{
        Foundation::E_FAIL,
        Media::MediaFoundation::{IMFMediaType, MF_VERSION, MFSTARTUP_LITE},
        System::Com::{COINIT, CoInitializeEx, CoUninitialize},
    },
    core::{Error, HRESULT, PCWSTR, Result, w},
};

type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;
type Shutdown = unsafe extern "system" fn() -> HRESULT;
type CreateMediaType = unsafe extern "system" fn(*mut Option<IMFMediaType>) -> HRESULT;

// Keeps COM initialised on this thread until dropped.
pub struct ComGuard;

// Initialises COM on the current thread: MTA for Media Foundation, STA on the UI thread.
pub fn init_com(apartment: COINIT) -> Result<ComGuard> {
    // SAFETY: pairs with CoUninitialize when ComGuard drops on this same thread.
    unsafe { CoInitializeEx(None, apartment) }.ok()?;
    Ok(ComGuard)
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: pairs with the successful CoInitializeEx that created ComGuard.
        unsafe { CoUninitialize() };
    }
}

// Shuts Media Foundation down once every reader or writer using it has dropped.
pub struct MfGuard(Shutdown);

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: pairs with the successful MFStartup that created MfGuard.
        let _ = unsafe { (self.0)() };
    }
}

// Core mfplat.dll entry points looked up once per run so Windows N still starts.
pub struct MfCore {
    startup: Startup,
    shutdown: Shutdown,
    create_media_type: CreateMediaType,
}

impl MfCore {
    // Loads core mfplat.dll entry points once, returning the missing symbol name on failure.
    pub fn load() -> std::result::Result<&'static Self, &'static str> {
        static CORE: OnceLock<std::result::Result<MfCore, &'static str>> = OnceLock::new();
        let plat = w!("mfplat.dll");
        let found = CORE.get_or_init(|| {
            // SAFETY: each function pointer type matches its documented Media Foundation signature.
            unsafe {
                Ok(Self {
                    startup: function(plat, c"MFStartup")?,
                    shutdown: function(plat, c"MFShutdown")?,
                    create_media_type: function(plat, c"MFCreateMediaType")?,
                })
            }
        });
        found.as_ref().map_err(|&name| name)
    }

    // Starts Media Foundation in lite mode and returns a guard that shuts it down on drop.
    pub fn start(&self) -> Result<MfGuard> {
        // SAFETY: MFStartup pairs with MFShutdown when the returned MfGuard drops.
        unsafe { (self.startup)(MF_VERSION, MFSTARTUP_LITE) }.ok()?;
        Ok(MfGuard(self.shutdown))
    }

    // Allocates an empty IMFMediaType after Media Foundation has started on this process.
    pub unsafe fn media_type(&self) -> Result<IMFMediaType> {
        let mut media = None;
        // SAFETY: out pointer points to a live local and caller ensures MF is started.
        unsafe { (self.create_media_type)(&mut media) }.ok()?;
        media.ok_or_else(|| Error::new(E_FAIL, "no media type"))
    }
}

// Looks up one exported function in a System32 DLL, returning its symbol name if absent.
pub unsafe fn function<F: Copy>(
    library: PCWSTR,
    name: &'static CStr,
) -> std::result::Result<F, &'static str> {
    // SAFETY: caller guarantees library is null-terminated and F matches the symbol signature.
    unsafe { crate::platform::system_function(library.as_ptr(), name) }
        .ok_or_else(|| name.to_str().unwrap_or("symbol"))
}
