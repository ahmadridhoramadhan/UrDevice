//! The entry points Windows and `regsvr32` call on this DLL.

use std::ffi::c_void;

use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_POINTER, HINSTANCE, S_FALSE, S_OK};
use windows::Win32::System::Com::IClassFactory;
use windows::core::{BOOL, GUID, HRESULT, Interface};


use crate::SOURCE_CLSID;
use crate::factory::Factory;
use crate::register;

const DLL_PROCESS_ATTACH: u32 = 1;

/// Keeps the module handle, which registration needs for the DLL's path.
///
/// Windows calls this once per load with its own arguments. The handle is only stored.
#[unsafe(no_mangle)]
pub extern "system" fn DllMain(module: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        register::set_module(module.0 as isize);
    }
    BOOL::from(true)
}

/// Returns the class factory for the source's CLSID.
///
/// # Safety
///
/// Windows passes pointers to a GUID and out slots it owns for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    // SAFETY: the pointers were checked above and point to values the caller owns for the call.
    unsafe {
        if *rclsid != GUID::from_u128(SOURCE_CLSID) {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = Factory.into();
        factory.query(riid, ppv)
    }
}

/// The DLL stays loaded: the picture reader thread runs for the life of the process.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

/// Writes the class to `HKLM` (`regsvr32`, elevated).
#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    match register::install() {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}

/// Removes the class from `HKLM`.
#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    match register::uninstall() {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_class_constant_is_a_valid_guid() {
        assert_eq!(GUID::from_u128(SOURCE_CLSID).data1, 0x8B88_B94D);
    }
}
