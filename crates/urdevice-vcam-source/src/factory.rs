//! The class factory Windows asks for the source's CLSID, and the activation object it makes.
//!
//! The Frame Server asks for `IMFActivate` and then calls `ActivateObject` to get the media
//! source. The attribute store of the activation object is a plain `IMFAttributes`, and every
//! attribute call goes to it.

use std::ffi::c_void;

use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_FAIL, E_POINTER};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFActivate_Impl, IMFAttributes, IMFAttributes_Impl, IMFMediaSource,
    IMFMediaSourceEx, MF_ATTRIBUTE_TYPE, MF_ATTRIBUTES_MATCH_TYPE,
    MF_VIRTUALCAMERA_PROVIDE_ASSOCIATED_CAMERA_SOURCES, MFCreateAttributes,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::core::{
    BOOL, Error, GUID, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result, implement,
};

use crate::source::Source;

/// The class factory the Frame Server creates from the source's CLSID.
#[implement(IClassFactory)]
pub(crate) struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if !punkouter.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        if riid.is_null() || ppvobject.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: both pointers were checked for null, and Windows keeps them valid for the call.
        let wanted = unsafe { *riid };
        let object: IUnknown = if wanted == IMFMediaSource::IID || wanted == IMFMediaSourceEx::IID {
            Source::create(None)?.cast()?
        } else {
            Activate::create()?.into()
        };
        // SAFETY: `ppvobject` is the caller's out slot, checked above.
        unsafe { object.query(&wanted, ppvobject) }.ok()
    }

    fn LockServer(&self, _flock: BOOL) -> Result<()> {
        Ok(())
    }
}

/// The activation object: it holds the attributes the Frame Server reads and makes the source.
#[implement(IMFActivate)]
pub(crate) struct Activate {
    attributes: IMFAttributes,
}

impl Activate {
    fn create() -> Result<Self> {
        let mut attributes: Option<IMFAttributes> = None;
        // SAFETY: `attributes` is a valid out slot for the call.
        unsafe { MFCreateAttributes(&mut attributes, 0)? };
        let attributes = attributes.ok_or_else(|| Error::from(E_FAIL))?;
        // The Frame Server reads this flag from the activation object. The camera has no
        // associated sources (it is one stream), so the flag is off.
        // SAFETY: the key is a constant GUID; the value is a plain 32-bit number.
        unsafe { attributes.SetUINT32(&MF_VIRTUALCAMERA_PROVIDE_ASSOCIATED_CAMERA_SOURCES, 0)? };
        Ok(Self { attributes })
    }
}

impl IMFActivate_Impl for Activate_Impl {
    fn ActivateObject(&self, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        let source = Source::create(Some(&self.attributes))?;
        // SAFETY: `riid` and `ppv` are the caller's pointers, passed on unchanged.
        unsafe { source.query(riid, ppv) }.ok()
    }

    fn ShutdownObject(&self) -> Result<()> {
        Ok(())
    }

    fn DetachObject(&self) -> Result<()> {
        Ok(())
    }
}

/// A mutable view of a buffer Windows passed in. A null pointer is valid only for an empty one.
///
/// # Safety
///
/// `ptr` must be null, or point to `len` elements that stay valid and unaliased for `'a`.
unsafe fn buffer_mut<'a, T>(ptr: *mut T, len: usize) -> Result<&'a mut [T]> {
    if ptr.is_null() {
        return if len == 0 {
            Ok(&mut [])
        } else {
            Err(E_POINTER.into())
        };
    }
    // SAFETY: the caller guarantees `len` elements at `ptr`.
    Ok(unsafe { std::slice::from_raw_parts_mut(ptr, len) })
}

/// A read-only view of a buffer Windows passed in. A null pointer is valid only for an empty one.
///
/// # Safety
///
/// `ptr` must be null, or point to `len` elements that stay valid for `'a`.
unsafe fn buffer<'a, T>(ptr: *const T, len: usize) -> Result<&'a [T]> {
    if ptr.is_null() {
        return if len == 0 {
            Ok(&[])
        } else {
            Err(E_POINTER.into())
        };
    }
    // SAFETY: the caller guarantees `len` elements at `ptr`.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// An optional output pointer: null means the caller does not want the value.
fn optional<T>(ptr: *mut T) -> Option<*mut T> {
    (!ptr.is_null()).then_some(ptr)
}

impl IMFAttributes_Impl for Activate_Impl {
    fn GetItem(&self, guidkey: *const GUID, pvalue: *mut PROPVARIANT) -> Result<()> {
        unsafe { self.attributes.GetItem(guidkey, Some(pvalue)) }
    }

    fn GetItemType(&self, guidkey: *const GUID) -> Result<MF_ATTRIBUTE_TYPE> {
        unsafe { self.attributes.GetItemType(guidkey) }
    }

    fn CompareItem(&self, guidkey: *const GUID, value: *const PROPVARIANT) -> Result<BOOL> {
        unsafe { self.attributes.CompareItem(guidkey, value) }
    }

    fn Compare(
        &self,
        ptheirs: Ref<IMFAttributes>,
        matchtype: MF_ATTRIBUTES_MATCH_TYPE,
    ) -> Result<BOOL> {
        unsafe { self.attributes.Compare(ptheirs.as_ref(), matchtype) }
    }

    fn GetUINT32(&self, guidkey: *const GUID) -> Result<u32> {
        unsafe { self.attributes.GetUINT32(guidkey) }
    }

    fn GetUINT64(&self, guidkey: *const GUID) -> Result<u64> {
        unsafe { self.attributes.GetUINT64(guidkey) }
    }

    fn GetDouble(&self, guidkey: *const GUID) -> Result<f64> {
        unsafe { self.attributes.GetDouble(guidkey) }
    }

    fn GetGUID(&self, guidkey: *const GUID) -> Result<GUID> {
        unsafe { self.attributes.GetGUID(guidkey) }
    }

    fn GetStringLength(&self, guidkey: *const GUID) -> Result<u32> {
        unsafe { self.attributes.GetStringLength(guidkey) }
    }

    fn GetString(
        &self,
        guidkey: *const GUID,
        pwszvalue: PWSTR,
        cchbufsize: u32,
        pcchlength: *mut u32,
    ) -> Result<()> {
        // SAFETY: Windows gives a buffer of `cchbufsize` characters for the duration of the call.
        unsafe {
            let text = buffer_mut(pwszvalue.0, cchbufsize as usize)?;
            self.attributes
                .GetString(guidkey, text, optional(pcchlength))
        }
    }

    fn GetAllocatedString(
        &self,
        guidkey: *const GUID,
        ppwszvalue: *mut PWSTR,
        pcchlength: *mut u32,
    ) -> Result<()> {
        unsafe {
            self.attributes
                .GetAllocatedString(guidkey, ppwszvalue, pcchlength)
        }
    }

    fn GetBlobSize(&self, guidkey: *const GUID) -> Result<u32> {
        unsafe { self.attributes.GetBlobSize(guidkey) }
    }

    fn GetBlob(
        &self,
        guidkey: *const GUID,
        pbuf: *mut u8,
        cbbufsize: u32,
        pcbblobsize: *mut u32,
    ) -> Result<()> {
        // SAFETY: Windows gives a buffer of `cbbufsize` bytes for the duration of the call.
        unsafe {
            let bytes = buffer_mut(pbuf, cbbufsize as usize)?;
            self.attributes
                .GetBlob(guidkey, bytes, optional(pcbblobsize))
        }
    }

    fn GetAllocatedBlob(
        &self,
        guidkey: *const GUID,
        ppbuf: *mut *mut u8,
        pcbsize: *mut u32,
    ) -> Result<()> {
        unsafe { self.attributes.GetAllocatedBlob(guidkey, ppbuf, pcbsize) }
    }

    fn GetUnknown(
        &self,
        guidkey: *const GUID,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> Result<()> {
        // SAFETY: the stored object is queried for the requested interface; the pointers are
        // the caller's, passed on unchanged.
        unsafe {
            let stored: IUnknown = self.attributes.GetUnknown(guidkey)?;
            stored.query(riid, ppv).ok()
        }
    }

    fn SetItem(&self, guidkey: *const GUID, value: *const PROPVARIANT) -> Result<()> {
        unsafe { self.attributes.SetItem(guidkey, value) }
    }

    fn DeleteItem(&self, guidkey: *const GUID) -> Result<()> {
        unsafe { self.attributes.DeleteItem(guidkey) }
    }

    fn DeleteAllItems(&self) -> Result<()> {
        unsafe { self.attributes.DeleteAllItems() }
    }

    fn SetUINT32(&self, guidkey: *const GUID, unvalue: u32) -> Result<()> {
        unsafe { self.attributes.SetUINT32(guidkey, unvalue) }
    }

    fn SetUINT64(&self, guidkey: *const GUID, unvalue: u64) -> Result<()> {
        unsafe { self.attributes.SetUINT64(guidkey, unvalue) }
    }

    fn SetDouble(&self, guidkey: *const GUID, fvalue: f64) -> Result<()> {
        unsafe { self.attributes.SetDouble(guidkey, fvalue) }
    }

    fn SetGUID(&self, guidkey: *const GUID, guidvalue: *const GUID) -> Result<()> {
        unsafe { self.attributes.SetGUID(guidkey, guidvalue) }
    }

    fn SetString(&self, guidkey: *const GUID, wszvalue: &PCWSTR) -> Result<()> {
        unsafe { self.attributes.SetString(guidkey, *wszvalue) }
    }

    fn SetBlob(&self, guidkey: *const GUID, pbuf: *const u8, cbbufsize: u32) -> Result<()> {
        // SAFETY: Windows gives a buffer of `cbbufsize` bytes for the duration of the call.
        unsafe {
            let bytes = buffer(pbuf, cbbufsize as usize)?;
            self.attributes.SetBlob(guidkey, bytes)
        }
    }

    fn SetUnknown(&self, guidkey: *const GUID, punknown: Ref<IUnknown>) -> Result<()> {
        match punknown.as_ref() {
            Some(unknown) => unsafe { self.attributes.SetUnknown(guidkey, unknown) },
            // A null object clears the key. The Frame Server sends this, and the store refuses
            // a null value, so the key is removed instead. A missing key is not an error here.
            None => {
                let _ = unsafe { self.attributes.DeleteItem(guidkey) };
                Ok(())
            }
        }
    }

    fn LockStore(&self) -> Result<()> {
        unsafe { self.attributes.LockStore() }
    }

    fn UnlockStore(&self) -> Result<()> {
        unsafe { self.attributes.UnlockStore() }
    }

    fn GetCount(&self) -> Result<u32> {
        unsafe { self.attributes.GetCount() }
    }

    fn GetItemByIndex(
        &self,
        unindex: u32,
        pguidkey: *mut GUID,
        pvalue: *mut PROPVARIANT,
    ) -> Result<()> {
        unsafe {
            self.attributes
                .GetItemByIndex(unindex, pguidkey, Some(pvalue))
        }
    }

    fn CopyAllItems(&self, pdest: Ref<IMFAttributes>) -> Result<()> {
        unsafe { self.attributes.CopyAllItems(pdest.as_ref()) }
    }
}
