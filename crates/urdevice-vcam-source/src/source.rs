//! The media source Windows opens for the camera, and its one video stream.
//!
//! The stream offers one picture format: RGB32 at [`FRAME_WIDTH`] x [`FRAME_HEIGHT`] and
//! [`FRAME_RATE`] frames a second. Each `RequestSample` from the Frame Server gets the newest
//! picture from the pipe, or black until the first picture arrives.

use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, E_POINTER, ERROR_SET_NOT_FOUND, S_OK};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, IKsControl_Impl, KSCAMERAPROFILE_HighFrameRate, KSCAMERAPROFILE_Legacy,
    KSIDENTIFIER, PINNAME_VIDEO_CAPTURE,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFGetService, IMFGetService_Impl,
    IMFMediaBuffer, IMFMediaEvent, IMFMediaEventGenerator, IMFMediaEventGenerator_Impl,
    IMFMediaEventQueue, IMFMediaSource, IMFMediaSource_Impl, IMFMediaSource2, IMFMediaSource2_Impl,
    IMFMediaSourceEx, IMFMediaSourceEx_Impl, IMFMediaStream, IMFMediaStream_Impl, IMFMediaStream2,
    IMFMediaStream2_Impl, IMFMediaType, IMFPresentationDescriptor, IMFSample,
    IMFSampleAllocatorControl, IMFSampleAllocatorControl_Impl, IMFStreamDescriptor,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MEMediaSample, MENewStream, MESourceStarted,
    MESourceStopped, MEStreamStarted, MEStreamStopped, MF_DEVICEMFT_SENSORPROFILE_COLLECTION,
    MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MF_DEVICESTREAM_FRAMESERVER_SHARED,
    MF_DEVICESTREAM_STREAM_CATEGORY, MF_DEVICESTREAM_STREAM_ID, MF_E_INVALIDREQUEST, MF_E_SHUTDOWN,
    MF_E_UNSUPPORTED_SERVICE, MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SAMPLE_SIZE, MF_MT_SUBTYPE, MF_STREAM_STATE,
    MF_STREAM_STATE_RUNNING, MF_STREAM_STATE_STOPPED, MFCreateAttributes, MFCreateEventQueue,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreatePresentationDescriptor, MFCreateSample,
    MFCreateSensorProfile, MFCreateSensorProfileCollection, MFCreateStreamDescriptor,
    MFFrameSourceTypes_Color, MFGetSystemTime, MFMEDIASOURCE_IS_LIVE, MFMediaType_Video,
    MFSampleAllocatorUsage, MFSampleAllocatorUsage_UsesCustomAllocator, MFSampleExtension_Token,
    MFVideoFormat_RGB32, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::VT_I8;
use windows::core::{
    ComObject, Error, GUID, HRESULT, IUnknown, Interface, PCWSTR, Ref, Result, implement, w,
};

use crate::convert::{self, RGB32_BYTES};
use crate::frames;
use crate::{FRAME_HEIGHT, FRAME_RATE, FRAME_WIDTH};

/// One frame in 100-nanosecond units.
const FRAME_DURATION: i64 = 10_000_000 / FRAME_RATE as i64;

/// The time between two frames.
const FRAME_PERIOD: Duration = Duration::from_nanos(1_000_000_000 / FRAME_RATE as u64);

/// The media source: one stream, and the event queue the Frame Server waits on.
#[implement(
    IMFMediaSource2,
    IMFMediaSourceEx,
    IMFMediaSource,
    IMFMediaEventGenerator,
    IMFGetService,
    IMFSampleAllocatorControl,
    IKsControl
)]
pub(crate) struct Source {
    events: IMFMediaEventQueue,
    stream: ComObject<Stream>,
    state: Mutex<SourceState>,
    /// The source attributes. They carry the sensor profiles the camera offers.
    attributes: IMFAttributes,
}

#[derive(Default)]
struct SourceState {
    /// True once `MENewStream` has been sent.
    announced: bool,
    shut: bool,
}

impl Source {
    /// A new source with its stream. Starts the picture reader the first time.
    ///
    /// `activation` is the attribute store the Frame Server filled on the activation object. Its
    /// items name the device, so they are copied into the source's own attributes.
    pub(crate) fn create(activation: Option<&IMFAttributes>) -> Result<IMFMediaSource> {
        let stream = ComObject::new(Stream::new()?);
        // SAFETY: a plain call with no pointers.
        let events = unsafe { MFCreateEventQueue()? };
        let source: IMFMediaSource = Source {
            events,
            stream: stream.clone(),
            state: Mutex::new(SourceState::default()),
            attributes: source_attributes(activation)?,
        }
        .into();
        stream.attach(source.clone())?;
        Ok(source)
    }
}

impl IMFMediaSource_Impl for Source_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        if locked(&self.state)?.shut {
            return Err(MF_E_SHUTDOWN.into());
        }
        let descriptor = self.stream.descriptor();
        // SAFETY: the descriptor is a valid object made by `MFCreateStreamDescriptor`.
        unsafe {
            let presentation = MFCreatePresentationDescriptor(Some(&[Some(descriptor)]))?;
            presentation.SelectStream(0)?;
            Ok(presentation)
        }
    }

    fn Start(
        &self,
        _ppresentationdescriptor: Ref<IMFPresentationDescriptor>,
        _pguidtimeformat: *const GUID,
        _pvarstartposition: *const PROPVARIANT,
    ) -> Result<()> {
        let announce = {
            let mut state = locked(&self.state)?;
            if state.shut {
                return Err(MF_E_SHUTDOWN.into());
            }
            !std::mem::replace(&mut state.announced, true)
        };
        // SAFETY: the start position is the caller's pointer, passed on unchanged. A null start
        // position means "from the beginning", which an empty variant says.
        // The start event carries the system time, as the reference source sends it.
        // SAFETY: a plain call that takes no pointers.
        // The stream starts before the source reports it, as the reference source does.
        self.stream.start()?;
        let started = time_variant(unsafe { MFGetSystemTime() });
        unsafe {
            if announce {
                let stream = self
                    .stream
                    .to_interface::<IMFMediaStream>()
                    .cast::<IUnknown>()?;
                self.events.QueueEventParamUnk(
                    MENewStream.0 as u32,
                    &GUID::zeroed(),
                    S_OK,
                    &stream,
                )?;
            }
            self.events.QueueEventParamVar(
                MESourceStarted.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &started,
            )?;
        }
        Ok(())
    }

    fn Stop(&self) -> Result<()> {
        let empty = PROPVARIANT::default();
        // SAFETY: `empty` lives for the call.
        unsafe {
            self.events.QueueEventParamVar(
                MESourceStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &empty,
            )?;
        }
        self.stream.stop()
    }

    fn Pause(&self) -> Result<()> {
        Ok(())
    }

    fn Shutdown(&self) -> Result<()> {
        locked(&self.state)?.shut = true;
        // SAFETY: a plain call on the queue this source owns.
        unsafe { self.events.Shutdown()? };
        self.stream.shutdown();
        Ok(())
    }
}

/// The extended source: attribute stores for the source and its stream. Video processing on the
/// GPU is not used, so the Direct3D manager is accepted and ignored.
impl IMFMediaSourceEx_Impl for Source_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        Ok(self.attributes.clone())
    }

    fn GetStreamAttributes(&self, _dwstreamidentifier: u32) -> Result<IMFAttributes> {
        stream_attributes()
    }

    fn SetD3DManager(&self, _pmanager: Ref<IUnknown>) -> Result<()> {
        Ok(())
    }
}

/// The Frame Server may tell the source which format a stream uses. There is one format, so
/// the call is accepted and nothing changes.
impl IMFMediaSource2_Impl for Source_Impl {
    fn SetMediaType(&self, _dwstreamid: u32, _pmediatype: Ref<IMFMediaType>) -> Result<()> {
        Ok(())
    }
}

/// The source makes its own samples, so it takes no allocator from the Frame Server.
impl IMFSampleAllocatorControl_Impl for Source_Impl {
    fn SetDefaultAllocator(
        &self,
        _dwoutputstreamid: u32,
        _pallocator: Ref<IUnknown>,
    ) -> Result<()> {
        Ok(())
    }

    fn GetAllocatorUsage(
        &self,
        dwoutputstreamid: u32,
        pdwinputstreamid: *mut u32,
        peusage: *mut MFSampleAllocatorUsage,
    ) -> Result<()> {
        if pdwinputstreamid.is_null() || peusage.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: both pointers were checked for null and are the caller's out slots.
        unsafe {
            *pdwinputstreamid = dwoutputstreamid;
            *peusage = MFSampleAllocatorUsage_UsesCustomAllocator;
        }
        Ok(())
    }
}

/// A variant holding a 64-bit time.
fn time_variant(time: i64) -> PROPVARIANT {
    let mut value = PROPVARIANT::default();
    // SAFETY: the variant is a local value. Its type tag says 64-bit, and the 64-bit member is
    // the one written.
    use std::ops::DerefMut;
    // SAFETY: the variant is a local value. The type tag says 64-bit, and the 64-bit member is
    // the one written. The union members sit behind `ManuallyDrop`, reached through `deref_mut`.
    unsafe {
        let inner = value.Anonymous.Anonymous.deref_mut();
        inner.vt = VT_I8;
        inner.Anonymous.hVal = time;
    }
    value
}

/// An empty attribute store.
fn new_attributes() -> Result<IMFAttributes> {
    let mut attributes: Option<IMFAttributes> = None;
    // SAFETY: `attributes` is a valid out slot for the call.
    unsafe { MFCreateAttributes(&mut attributes, 0)? };
    attributes.ok_or_else(|| Error::from(E_FAIL))
}

/// The source attributes: the camera's sensor profiles. The legacy profile lists the picture
/// sizes at up to 30 frames a second, and the high-frame-rate profile is the one above that.
fn source_attributes(activation: Option<&IMFAttributes>) -> Result<IMFAttributes> {
    let attributes = new_attributes()?;
    // SAFETY: the profile calls take constant GUIDs and strings that live for the call.
    unsafe {
        if let Some(activation) = activation {
            activation.CopyAllItems(&attributes)?;
        }
        let collection = MFCreateSensorProfileCollection()?;
        for (profile_type, filter) in [
            (&KSCAMERAPROFILE_Legacy, w!("((RES==;FRT<=30,1;SUT==))")),
            (
                &KSCAMERAPROFILE_HighFrameRate,
                w!("((RES==;FRT>=60,1;SUT==))"),
            ),
        ] {
            let profile = MFCreateSensorProfile(profile_type, 0, PCWSTR::null())?;
            profile.AddProfileFilter(0, filter)?;
            collection.AddProfile(&profile)?;
        }
        let collection_unknown = collection.cast::<IUnknown>()?;
        attributes.SetUnknown(&MF_DEVICEMFT_SENSORPROFILE_COLLECTION, &collection_unknown)?;
    }
    Ok(attributes)
}

/// The attributes the Frame Server reads for the camera's one video stream: stream 0, a video
/// capture pin, shared with the Frame Server, and colour frames.
fn stream_attributes() -> Result<IMFAttributes> {
    let attributes = new_attributes()?;
    // SAFETY: constant keys with plain values, on a store made just above.
    unsafe {
        attributes.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
        attributes.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
        attributes.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
        attributes.SetUINT32(
            &MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
            MFFrameSourceTypes_Color.0 as u32,
        )?;
    }
    Ok(attributes)
}

impl IMFMediaEventGenerator_Impl for Source_Impl {
    fn GetEvent(&self, dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        unsafe { self.events.GetEvent(dwflags.0) }
    }

    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> Result<()> {
        unsafe {
            self.events
                .BeginGetEvent(pcallback.ok()?, punkstate.as_ref())
        }
    }

    fn EndGetEvent(&self, presult: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        unsafe { self.events.EndGetEvent(presult.ok()?) }
    }

    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> Result<()> {
        unsafe {
            self.events
                .QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue)
        }
    }
}

/// The video stream. It queues one sample for each `RequestSample`.
#[implement(IMFMediaStream2, IMFMediaStream, IMFMediaEventGenerator, IKsControl)]
pub(crate) struct Stream {
    events: IMFMediaEventQueue,
    descriptor: IMFStreamDescriptor,
    /// The source that owns the stream. Cleared on shutdown to break the reference cycle.
    source: Mutex<Option<IMFMediaSource>>,
    run: Mutex<Run>,
}

struct Run {
    started: bool,
    /// When the next sample is due, so the stream delivers [`FRAME_RATE`] frames a second.
    next_due: Option<Instant>,
    /// The state the Frame Server last set or the stream last entered.
    state: MF_STREAM_STATE,
}

impl Default for Run {
    fn default() -> Self {
        Self {
            started: false,
            next_due: None,
            state: MF_STREAM_STATE_STOPPED,
        }
    }
}

impl Stream {
    fn new() -> Result<Self> {
        // SAFETY: plain COM calls. The media type is owned by the descriptor after this.
        unsafe {
            let events = MFCreateEventQueue()?;
            let picture = picture_type()?;
            let descriptor = MFCreateStreamDescriptor(0, &[Some(picture.clone())])?;
            // The picture type is the stream's current type: the Frame Server and the readers
            // need one before they start the stream.
            descriptor
                .GetMediaTypeHandler()?
                .SetCurrentMediaType(&picture)?;
            Ok(Self {
                events,
                descriptor,
                source: Mutex::new(None),
                run: Mutex::new(Run::default()),
            })
        }
    }

    fn descriptor(&self) -> IMFStreamDescriptor {
        self.descriptor.clone()
    }

    fn attach(&self, source: IMFMediaSource) -> Result<()> {
        *locked(&self.source)? = Some(source);
        Ok(())
    }

    fn start(&self) -> Result<()> {
        let first = {
            let mut run = locked(&self.run)?;
            let was_started = std::mem::replace(&mut run.started, true);
            run.state = MF_STREAM_STATE_RUNNING;
            run.next_due = None;
            !was_started
        };
        if first {
            frames::begin();
        }
        let empty = PROPVARIANT::default();
        // SAFETY: `empty` lives for the call.
        unsafe {
            self.events.QueueEventParamVar(
                MEStreamStarted.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &empty,
            )?;
        }
        Ok(())
    }

    fn stop(&self) -> Result<()> {
        let was_started = {
            let mut run = locked(&self.run)?;
            run.state = MF_STREAM_STATE_STOPPED;
            std::mem::replace(&mut run.started, false)
        };
        if was_started {
            frames::end();
        }
        let empty = PROPVARIANT::default();
        // SAFETY: `empty` lives for the call.
        unsafe {
            self.events.QueueEventParamVar(
                MEStreamStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &empty,
            )?;
        }
        Ok(())
    }

    fn shutdown(&self) {
        if let Ok(mut run) = locked(&self.run)
            && std::mem::replace(&mut run.started, false)
        {
            frames::end();
        }
        // SAFETY: a plain call on the queue this stream owns.
        let _ = unsafe { self.events.Shutdown() };
        if let Ok(mut source) = locked(&self.source) {
            *source = None;
        }
    }

    /// Queue one sample with the newest picture, stamped with the next frame time.
    fn serve_sample(&self, token: Ref<IUnknown>) -> Result<()> {
        // Hold the sample back until its frame time, so the camera runs at `FRAME_RATE` and a
        // fast reader does not make the source convert the same picture hundreds of times.
        let wait = {
            let mut run = locked(&self.run)?;
            if !run.started {
                return Err(MF_E_INVALIDREQUEST.into());
            }
            let now = Instant::now();
            let due = run.next_due.unwrap_or(now);
            run.next_due = Some(due.max(now) + FRAME_PERIOD);
            due.saturating_duration_since(now)
        };
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        // A live source stamps its samples with the system clock, as the presentation clock does.
        // SAFETY: a plain call that takes no pointers.
        let time = unsafe { MFGetSystemTime() };
        let picture = frames::latest_picture();

        let picture = convert::yuy2_to_rgb32(&picture);
        let sample = make_sample(&picture, time)?;
        // SAFETY: the sample and the token are valid COM objects for the length of the calls.
        unsafe {
            if let Some(token) = token.as_ref() {
                sample.SetUnknown(&MFSampleExtension_Token, token)?;
            }
            let unknown = sample.cast::<IUnknown>()?;
            self.events.QueueEventParamUnk(
                MEMediaSample.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &unknown,
            )?;
        }
        Ok(())
    }
}

/// The Frame Server sets the stream state. The state is recorded, as the reference source does;
/// the source starts and stops the stream itself.
impl IMFMediaStream2_Impl for Stream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> Result<()> {
        locked(&self.run)?.state = value;
        Ok(())
    }

    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        Ok(locked(&self.run)?.state)
    }
}

impl IMFMediaStream_Impl for Stream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        locked(&self.source)?
            .clone()
            .ok_or_else(|| Error::from(MF_E_SHUTDOWN))
    }

    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        Ok(self.descriptor())
    }

    fn RequestSample(&self, ptoken: Ref<IUnknown>) -> Result<()> {
        self.serve_sample(ptoken)
    }
}

impl IMFMediaEventGenerator_Impl for Stream_Impl {
    fn GetEvent(&self, dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        unsafe { self.events.GetEvent(dwflags.0) }
    }

    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> Result<()> {
        unsafe {
            self.events
                .BeginGetEvent(pcallback.ok()?, punkstate.as_ref())
        }
    }

    fn EndGetEvent(&self, presult: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        unsafe { self.events.EndGetEvent(presult.ok()?) }
    }

    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> Result<()> {
        unsafe {
            self.events
                .QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue)
        }
    }
}

/// The one picture format: YUY2, progressive, square pixels.
fn picture_type() -> Result<IMFMediaType> {
    // SAFETY: a new media type, set up with the values below only.
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(FRAME_WIDTH, FRAME_HEIGHT))?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, pack(FRAME_RATE, 1))?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        media_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, FRAME_WIDTH * 4)?;
        media_type.SetUINT32(&MF_MT_SAMPLE_SIZE, RGB32_BYTES as u32)?;
        Ok(media_type)
    }
}

/// Two 32-bit values in one 64-bit attribute, high part first (as Media Foundation packs sizes).
fn pack(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

/// A sample holding one picture, stamped with its presentation time.
fn make_sample(picture: &[u8], time: i64) -> Result<IMFSample> {
    let len = u32::try_from(picture.len()).map_err(|_| Error::from(E_FAIL))?;
    // SAFETY: the buffer is allocated for `len` bytes, and the copy stays inside it.
    unsafe {
        let sample = MFCreateSample()?;
        let buffer: IMFMediaBuffer = MFCreateMemoryBuffer(len)?;
        let mut data: *mut u8 = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None)?;
        if data.is_null() {
            return Err(Error::from(E_FAIL));
        }
        std::ptr::copy_nonoverlapping(picture.as_ptr(), data, picture.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(len)?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(FRAME_DURATION)?;
        Ok(sample)
    }
}

/// Lock a mutex, turning a poisoned lock into a COM failure.
fn locked<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    mutex.lock().map_err(|_| Error::from(E_FAIL))
}

/// The Frame Server asks the source for services and kernel controls. This source has none, so it
/// answers the way the reference source does.
impl IMFGetService_Impl for Source_Impl {
    fn GetService(
        &self,
        _guidservice: *const GUID,
        _riid: *const GUID,
        _ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        Err(MF_E_UNSUPPORTED_SERVICE.into())
    }
}

impl IKsControl_Impl for Source_Impl {
    fn KsProperty(
        &self,
        _property: *const KSIDENTIFIER,
        _propertylength: u32,
        _propertydata: *mut c_void,
        _datalength: u32,
        _bytesreturned: *mut u32,
    ) -> Result<()> {
        Err(ks_not_found())
    }

    fn KsMethod(
        &self,
        _method: *const KSIDENTIFIER,
        _methodlength: u32,
        _methoddata: *mut c_void,
        _datalength: u32,
        _bytesreturned: *mut u32,
    ) -> Result<()> {
        Err(ks_not_found())
    }

    fn KsEvent(
        &self,
        _event: *const KSIDENTIFIER,
        _eventlength: u32,
        _eventdata: *mut c_void,
        _datalength: u32,
        _bytesreturned: *mut u32,
    ) -> Result<()> {
        Err(ks_not_found())
    }
}

impl IKsControl_Impl for Stream_Impl {
    fn KsProperty(
        &self,
        _property: *const KSIDENTIFIER,
        _propertylength: u32,
        _propertydata: *mut c_void,
        _datalength: u32,
        _bytesreturned: *mut u32,
    ) -> Result<()> {
        Err(ks_not_found())
    }

    fn KsMethod(
        &self,
        _method: *const KSIDENTIFIER,
        _methodlength: u32,
        _methoddata: *mut c_void,
        _datalength: u32,
        _bytesreturned: *mut u32,
    ) -> Result<()> {
        Err(ks_not_found())
    }

    fn KsEvent(
        &self,
        _event: *const KSIDENTIFIER,
        _eventlength: u32,
        _eventdata: *mut c_void,
        _datalength: u32,
        _bytesreturned: *mut u32,
    ) -> Result<()> {
        Err(ks_not_found())
    }
}

/// "The set is not found": what a control answers for a property it does not have.
fn ks_not_found() -> Error {
    Error::from(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0))
}
