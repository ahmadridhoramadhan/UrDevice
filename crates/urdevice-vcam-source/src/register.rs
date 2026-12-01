//! Registration: the class under `HKLM\SOFTWARE\Classes\CLSID`, with this DLL as its in-process
//! server, so the Frame Server can load it. `regsvr32` calls [`install`] from an elevated prompt.

use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
};
use windows::core::{Error, HSTRING, PCWSTR, Result};

use crate::{CLASS_TITLE, clsid_text};

static MODULE: AtomicIsize = AtomicIsize::new(0);

/// Keep the DLL's module handle, set once when Windows loads the DLL.
pub(crate) fn set_module(module: isize) {
    MODULE.store(module, Ordering::Relaxed);
}

/// The full path of this DLL, which the registry must name.
fn module_path() -> Result<String> {
    let mut buffer = vec![0u16; 1024];
    let module = HMODULE(MODULE.load(Ordering::Relaxed) as *mut _);
    // SAFETY: the buffer is passed with its exact length.
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buffer) };
    if len == 0 {
        return Err(Error::from_thread());
    }
    Ok(String::from_utf16_lossy(&buffer[..len as usize]))
}

/// Write the class and its server path. Needs administrator rights.
pub(crate) fn install() -> Result<()> {
    let path = module_path()?;
    let class = create_key(HKEY_LOCAL_MACHINE, &class_key())?;
    set_string(&class, None, CLASS_TITLE)?;
    let server = create_key(class.0, "InprocServer32")?;
    set_string(&server, None, &path)?;
    set_string(&server, Some("ThreadingModel"), "Both")?;
    Ok(())
}

/// Remove the class from the registry.
pub(crate) fn uninstall() -> Result<()> {
    let key = HSTRING::from(class_key());
    // SAFETY: the key name lives for the call.
    unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, &key) }.ok()
}

fn class_key() -> String {
    format!(r"SOFTWARE\Classes\CLSID\{}", clsid_text())
}

/// A registry key that closes when it goes out of scope.
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle came from `RegCreateKeyExW` and is closed only here.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn create_key(parent: HKEY, subkey: &str) -> Result<Key> {
    let name = HSTRING::from(subkey);
    let mut handle = HKEY::default();
    // SAFETY: `handle` is a valid out slot; the name lives for the call.
    unsafe {
        RegCreateKeyExW(
            parent,
            &name,
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut handle,
            None,
        )
    }
    .ok()?;
    Ok(Key(handle))
}

/// Set a string value. `None` sets the key's default value.
fn set_string(key: &Key, name: Option<&str>, value: &str) -> Result<()> {
    let name = HSTRING::from(name.unwrap_or(""));
    let data: Vec<u8> = value
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    // SAFETY: the name and the data (a null-terminated UTF-16 string) live for the call.
    unsafe { RegSetValueExW(key.0, PCWSTR(name.as_ptr()), None, REG_SZ, Some(&data)) }.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_class_key_sits_under_the_clsid_branch() {
        assert_eq!(
            class_key(),
            r"SOFTWARE\Classes\CLSID\{8B88B94D-AD40-403B-A930-D7BE54658205}"
        );
    }
}
