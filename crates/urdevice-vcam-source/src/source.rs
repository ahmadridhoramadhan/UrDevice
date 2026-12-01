//! The media source Windows opens for the camera, and its one video stream.
//!
//! The stream offers one picture format: YUY2 at [`FRAME_WIDTH`] x [`FRAME_HEIGHT`] and
//! [`FRAME_RATE`] frames a second. Each `RequestSample` from the Frame Server gets the newest
//! picture from the pipe, or black until the first picture arrives.

use std::sync::{Mutex, MutexGuard};

use windows::Win32::Foundation::{E_FAIL, S_OK};
use windows::Win32::Media::KernelStreaming::PINNAME_VIDEO_CAPTURE;
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFMediaBuffer, IMFMediaEvent,
    IMFMediaEventGenerator, IMFMediaEventGenerator_Impl, IMFMediaEventQueue, IMFMediaSource,
    IMFMediaSourceEx, IMFMediaSourceEx_Impl, IMFMediaSource_Impl, IMFMediaStream,
    IMFMediaStream_Impl, IMFMediaType, IMFPresentationDescriptor, IMFSample,
    IMFStreamDescriptor, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MEMediaSample, MENewStream,
    MESourceStarted, MESourceStopped, MEStreamStarted, MEStreamStopped, MF_E_INVALIDREQUEST,
    MF_E_SHUTDOWN, MFCreateAttributes, MFCreateEventQueue, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreatePresentationDescriptor, MFCreateSample,
    MFCreateStreamDescriptor, MFFrameSourceTypes_Color, MFMEDIASOURCE_IS_LIVE, MFMediaType_Video,
    MFSampleExtension_Token, MFVideoFormat_YUY2, MFVideoInterlace_Progressive,
    MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, MF_DEVICESTREAM_FRAMESERVER_SHARED,
    MF_DEVICESTREAM_STREAM_CATEGORY, MF_DEVICESTREAM_STREAM_ID, MF_MT_ALL_SAMPLES_INDEPENDENT,
    MF_MT_DEFAULT_STRIDE, MF_MT_SAMPLE_SIZE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{ComObject, Error, GUID, HRESULT, IUnknown, Interface, Ref, Result, implement};

use crate::frames;
use crate::{FRAME_BYTES, FRAME_HEIGHT, FRAME_RATE, FRAME_WIDTH};

/// One frame in 100-nanosecond units.
const FRAME_DURATION: i64 = 10_000_000 / FRAME_RATE as i64;

/// The media source: one stream, and the event queue the Frame Server waits on.
#[implement(IMFMediaSourceEx, IMFMediaSource, IMFMediaEventGenerator)]
pub(crate) struct Source {
    events: IMFMediaEventQueue,
    stream: ComObject<Stream>,
    state: Mutex<SourceState>,
}

#[derive(Default)]
struct SourceState {
    /// True once `MENewStream` has been sent.
    announced: bool,
    shut: bool,
}

impl Source {
    /// A new source with its stream. Starts the picture reader the first time.
    pub(crate) fn create() -> Result<IMFMediaSource> {
        let stream = ComObject::new(Stream::new()?);
        // SAFETY: a plain call with no pointers.
        let events = unsafe { MFCreateEventQueue()? };
        let source: IMFMediaSource = Source {
            events,
            stream: stream.clone(),
            state: Mutex::new(SourceState::default()),
        }
        .into();
        stream.attach(source.clone())?;
        frames::start_reader();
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
        pvarstartposition: *const PROPVARIANT,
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
        let empty = PROPVARIANT::default();
        let position = if pvarstartposition.is_null() {
            &empty as *const PROPVARIANT
        } else {
            pvarstartposition
        };
        unsafe {
            if announce {
                let stream = self.stream.to_interface::<IMFMediaStream>().cast::<IUnknown>()?;
                self.events
                    .QueueEventParamUnk(MENewStream.0 as u32, &GUID::zeroed(), S_OK, &stream)?;
            }
            self.events.QueueEventParamVar(
                MESourceStarted.0 as u32,
                &GUID::zeroed(),
                S_OK,
                position,
            )?;
        }
        self.stream.start()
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
        new_attributes()
    }

    fn GetStreamAttributes(&self, _dwstreamidentifier: u32) -> Result<IMFAttributes> {
        stream_attributes()
    }

    fn SetD3DManager(&self, _pmanager: Ref<IUnknown>) -> Result<()> {
        Ok(())
    }
}

/// An empty attribute store.
fn new_attributes() -> Result<IMFAttributes> {
    let mut attributes: Option<IMFAttributes> = None;
    // SAFETY: `attributes` is a valid out slot for the call.
    unsafe { MFCreateAttributes(&mut attributes, 0)? };
    attributes.ok_or_else(|| Error::from(E_FAIL))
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
    fn GetEvent(
        &self,
        dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    ) -> Result<IMFMediaEvent> {
        unsafe { self.events.GetEvent(dwflags.0) }
    }

    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> Result<()> {
        unsafe { self.events.BeginGetEvent(pcallback.ok()?, punkstate.as_ref()) }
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
        unsafe { self.events.QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue) }
    }
}

/// The video stream. It queues one sample for each `RequestSample`.
#[implement(IMFMediaStream, IMFMediaEventGenerator)]
pub(crate) struct Stream {
    events: IMFMediaEventQueue,
    descriptor: IMFStreamDescriptor,
    /// The source that owns the stream. Cleared on shutdown to break the reference cycle.
    source: Mutex<Option<IMFMediaSource>>,
    run: Mutex<Run>,
}

#[derive(Default)]
struct Run {
    started: bool,
    /// Presentation time of the next sample, in 100-nanosecond units.
    next_time: i64,
    /// The last picture sequence number this stream delivered.
    last_seen: u64,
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
            descriptor.GetMediaTypeHandler()?.SetCurrentMediaType(&picture)?;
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
        {
            let mut run = locked(&self.run)?;
            run.started = true;
            run.next_time = 0;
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
        locked(&self.run)?.started = false;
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
        if let Ok(mut run) = locked(&self.run) {
            run.started = false;
        }
        // SAFETY: a plain call on the queue this stream owns.
        let _ = unsafe { self.events.Shutdown() };
        if let Ok(mut source) = locked(&self.source) {
            *source = None;
        }
    }

    /// Queue one sample with the newest picture, stamped with the next frame time.
    fn serve_sample(&self, token: Ref<IUnknown>) -> Result<()> {
        let mut run = locked(&self.run)?;
        if !run.started {
            return Err(MF_E_INVALIDREQUEST.into());
        }
        let time = run.next_time;
        run.next_time += FRAME_DURATION;
        let picture = frames::picture_for_sample(&mut run.last_seen);
        drop(run);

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
    fn GetEvent(
        &self,
        dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    ) -> Result<IMFMediaEvent> {
        unsafe { self.events.GetEvent(dwflags.0) }
    }

    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> Result<()> {
        unsafe { self.events.BeginGetEvent(pcallback.ok()?, punkstate.as_ref()) }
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
        unsafe { self.events.QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue) }
    }
}

/// The one picture format: YUY2, progressive, square pixels.
fn picture_type() -> Result<IMFMediaType> {
    // SAFETY: a new media type, set up with the values below only.
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_YUY2)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(FRAME_WIDTH, FRAME_HEIGHT))?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, pack(FRAME_RATE, 1))?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        media_type.SetUINT32(
            &MF_MT_INTERLACE_MODE,
            MFVideoInterlace_Progressive.0 as u32,
        )?;
        media_type.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        media_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, FRAME_WIDTH * 2)?;
        media_type.SetUINT32(&MF_MT_SAMPLE_SIZE, FRAME_BYTES as u32)?;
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
