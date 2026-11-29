use super::windows_err_to_cpal_err;
use crate::traits::StreamTrait;
use crate::{
    BackendSpecificError, BuildStreamError, Data, InputCallbackInfo, OutputCallbackInfo,
    PauseStreamError, PlayStreamError, SampleFormat, StreamError,
};
use std::ptr;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Media::Audio;
use windows::Win32::System::SystemServices;
use windows::Win32::System::Threading;

/// Owner of one auto-reset event created for a WASAPI stream.
pub(super) struct Event(HANDLE);

impl Event {
    pub(super) fn new() -> windows::core::Result<Self> {
        unsafe { Threading::CreateEventA(None, false, false, windows::core::PCSTR(ptr::null())) }.map(Self)
    }

    pub(super) fn register(self, set: impl FnOnce(HANDLE) -> windows::core::Result<()>) -> windows::core::Result<Self> {
        set(self.0)?;
        Ok(self)
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe { let _ = Foundation::CloseHandle(self.0); }
    }
}

pub struct Stream {
    /// The high-priority audio processing thread calling callbacks.
    /// Option used for moving out in destructor.
    ///
    /// TODO: Actually set the thread priority.
    thread: Option<JoinHandle<()>>,

    // Commands processed by the `run()` method that is currently running.
    // `pending_scheduled_event` must be signalled whenever a command is added here, so that it
    // will get picked up.
    commands: Sender<Command>,

    // This event is signalled after a new entry is added to `commands`, so that the `run()`
    // method can be notified.
    pending_scheduled_event: Arc<Event>,
}

struct RunContext {
    // Streams that have been created in this event loop.
    stream: StreamInner,

    // The worker holds both events for as long as it can wait on them.
    pending: Arc<Event>,

    commands: Receiver<Command>,
}

// Once we start running the eventloop, the RunContext will not be moved.
unsafe impl Send for RunContext {}

pub enum Command {
    PlayStream,
    PauseStream,
    Terminate,
}

pub enum AudioClientFlow {
    Render {
        render_client: Audio::IAudioRenderClient,
    },
    Capture {
        capture_client: Audio::IAudioCaptureClient,
    },
}

pub struct StreamInner {
    pub audio_client: Audio::IAudioClient,
    pub audio_clock: Audio::IAudioClock,
    pub client_flow: AudioClientFlow,
    // Event that is signalled by WASAPI whenever audio data must be written.
    pub(super) event: Event,
    // True if the stream is currently playing. False if paused.
    pub playing: bool,
    // Number of frames of audio data in the underlying buffer allocated by WASAPI.
    pub max_frames_in_buffer: u32,
    // Number of bytes that each frame occupies.
    pub bytes_per_frame: u16,
    // The configuration with which the stream was created.
    pub config: crate::StreamConfig,
    // The sample format with which the stream was created.
    pub sample_format: SampleFormat,
}

impl Stream {
    pub(crate) fn new_input<D, E>(
        stream_inner: StreamInner,
        mut data_callback: D,
        mut error_callback: E,
    ) -> Result<Stream, BuildStreamError>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(StreamError) + Send + 'static,
    {
        Self::start(Event::new(), "input", |pending, commands| {
            let run_context = RunContext {
                pending,
                stream: stream_inner,
                commands,
            };
            thread::Builder::new()
                .name("cpal_wasapi_in".to_owned())
                .spawn(move || run_input(run_context, &mut data_callback, &mut error_callback))
        })
    }

    fn start(
        event: windows::core::Result<Event>,
        direction: &str,
        spawn: impl FnOnce(Arc<Event>, Receiver<Command>) -> std::io::Result<JoinHandle<()>>,
    ) -> Result<Stream, BuildStreamError> {
        let pending_scheduled_event = Arc::new(event.map_err(windows_err_to_cpal_err::<BuildStreamError>)?);
        let (commands, rx) = channel();
        let thread = spawn(pending_scheduled_event.clone(), rx).map_err(|err| BackendSpecificError {
            description: format!("could not start WASAPI {} thread: {}", direction, err),
        })?;
        Ok(Stream {
            thread: Some(thread),
            commands,
            pending_scheduled_event,
        })
    }

    pub(crate) fn new_output<D, E>(
        stream_inner: StreamInner,
        mut data_callback: D,
        mut error_callback: E,
    ) -> Result<Stream, BuildStreamError>
    where
        D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
        E: FnMut(StreamError) + Send + 'static,
    {
        Self::start(Event::new(), "output", |pending, commands| {
            let run_context = RunContext {
                pending,
                stream: stream_inner,
                commands,
            };
            thread::Builder::new()
                .name("cpal_wasapi_out".to_owned())
                .spawn(move || run_output(run_context, &mut data_callback, &mut error_callback))
        })
    }

    #[inline]
    fn push_command(&self, command: Command) -> Result<(), ()> {
        self.commands.send(command).map_err(|_| ())?;
        unsafe { Threading::SetEvent(self.pending_scheduled_event.0).map_err(|_| ()) }
    }
}

impl Drop for Stream {
    #[inline]
    fn drop(&mut self) {
        let _ = self.push_command(Command::Terminate);
        if let Some(thread) = self.thread.take() {
            // A callback can drop its own stream. In that case the worker
            // completes this callback and handles Terminate on its next poll.
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

impl StreamTrait for Stream {
    fn play(&self) -> Result<(), PlayStreamError> {
        self.push_command(Command::PlayStream)
            .map_err(|_| crate::error::PlayStreamError::DeviceNotAvailable)?;
        Ok(())
    }
    fn pause(&self) -> Result<(), PauseStreamError> {
        self.push_command(Command::PauseStream)
            .map_err(|_| crate::error::PauseStreamError::DeviceNotAvailable)?;
        Ok(())
    }
}

// Process any pending commands that are queued within the `RunContext`.
// Returns `true` if the loop should continue running, `false` if it should terminate.
fn process_commands(run_context: &mut RunContext) -> Result<bool, StreamError> {
    // Process the pending commands.
    for command in run_context.commands.try_iter() {
        match command {
            Command::PlayStream => unsafe {
                if !run_context.stream.playing {
                    run_context
                        .stream
                        .audio_client
                        .Start()
                        .map_err(windows_err_to_cpal_err::<StreamError>)?;
                    run_context.stream.playing = true;
                }
            },
            Command::PauseStream => unsafe {
                if run_context.stream.playing {
                    run_context
                        .stream
                        .audio_client
                        .Stop()
                        .map_err(windows_err_to_cpal_err::<StreamError>)?;
                    run_context.stream.playing = false;
                }
            },
            Command::Terminate => {
                return Ok(false);
            }
        }
    }

    Ok(true)
}
// Wait for any of the given handles to be signalled.
//
// Returns the index of the `handle` that was signalled, or an `Err` if
// `WaitForMultipleObjectsEx` fails.
//
// This is called when the `run` thread is ready to wait for the next event. The
// next event might be some command submitted by the user (the first handle) or
// might indicate that one of the streams is ready to deliver or receive audio.
fn wait_for_handle_signal(handles: &[Foundation::HANDLE]) -> Result<Option<usize>, BackendSpecificError> {
    debug_assert!(handles.len() <= SystemServices::MAXIMUM_WAIT_OBJECTS as usize);
    let result = unsafe {
        Threading::WaitForMultipleObjectsEx(
            handles,
            false,               // Don't wait for all, just wait for the first
            250,                 // Recheck commands even when SetEvent failed.
            false,               // irrelevant parameter here
        )
    };
    if result == Foundation::WAIT_TIMEOUT {
        return Ok(None);
    }
    if result == Foundation::WAIT_FAILED {
        let err = unsafe { Foundation::GetLastError() };
        let description = format!("`WaitForMultipleObjectsEx failed: {:?}", err);
        let err = BackendSpecificError { description };
        return Err(err);
    }
    // Notifying the corresponding task handler.
    let handle_idx = (result.0 - WAIT_OBJECT_0.0) as usize;
    Ok(Some(handle_idx))
}

// Get the number of available frames that are available for writing/reading.
fn get_available_frames(stream: &StreamInner) -> Result<u32, StreamError> {
    unsafe {
        let padding = stream
            .audio_client
            .GetCurrentPadding()
            .map_err(windows_err_to_cpal_err::<StreamError>)?;
        Ok(stream.max_frames_in_buffer - padding)
    }
}

fn run_input(
    mut run_ctxt: RunContext,
    data_callback: &mut dyn FnMut(&Data, &InputCallbackInfo),
    error_callback: &mut dyn FnMut(StreamError),
) {
    boost_current_thread_priority();
    let mut silence = Vec::new();

    loop {
        match process_commands_and_await_signal(&mut run_ctxt, error_callback) {
            Some(ControlFlow::Break) => break,
            Some(ControlFlow::Continue) => continue,
            None => (),
        }
        let capture_client = match run_ctxt.stream.client_flow {
            AudioClientFlow::Capture { ref capture_client } => capture_client.clone(),
            _ => unreachable!(),
        };
        match process_input(
            &run_ctxt.stream,
            capture_client,
            &mut silence,
            data_callback,
            error_callback,
        ) {
            ControlFlow::Break => break,
            ControlFlow::Continue => continue,
        }
    }
}

fn run_output(
    mut run_ctxt: RunContext,
    data_callback: &mut dyn FnMut(&mut Data, &OutputCallbackInfo),
    error_callback: &mut dyn FnMut(StreamError),
) {
    boost_current_thread_priority();

    loop {
        match process_commands_and_await_signal(&mut run_ctxt, error_callback) {
            Some(ControlFlow::Break) => break,
            Some(ControlFlow::Continue) => continue,
            None => (),
        }
        let render_client = match run_ctxt.stream.client_flow {
            AudioClientFlow::Render { ref render_client } => render_client.clone(),
            _ => unreachable!(),
        };
        match process_output(
            &run_ctxt.stream,
            render_client,
            data_callback,
            error_callback,
        ) {
            ControlFlow::Break => break,
            ControlFlow::Continue => continue,
        }
    }
}

fn boost_current_thread_priority() {
    unsafe {
        let thread_id = Threading::GetCurrentThreadId();

        let _ = Threading::SetThreadPriority(
            HANDLE(thread_id as isize),
            Threading::THREAD_PRIORITY_TIME_CRITICAL,
        );
    }
}

enum ControlFlow {
    Break,
    Continue,
}

fn process_commands_and_await_signal(
    run_context: &mut RunContext,
    error_callback: &mut dyn FnMut(StreamError),
) -> Option<ControlFlow> {
    // Process queued commands.
    match process_commands(run_context) {
        Ok(true) => (),
        Ok(false) => return Some(ControlFlow::Break),
        Err(err) => {
            error_callback(err);
            return Some(ControlFlow::Break);
        }
    };

    // Wait for any of the handles to be signalled.
    let handle_idx = match wait_for_handle_signal(&[run_context.pending.0, run_context.stream.event.0]) {
        Ok(Some(idx)) => idx,
        Ok(None) => return Some(ControlFlow::Continue),
        Err(err) => {
            error_callback(err.into());
            return Some(ControlFlow::Break);
        }
    };

    // If `handle_idx` is 0, then it's `pending_scheduled_event` that was signalled in
    // order for us to pick up the pending commands. Otherwise, a stream needs data.
    if handle_idx == 0 {
        return Some(ControlFlow::Continue);
    }

    None
}

// The loop for processing pending input data.
fn process_input(
    stream: &StreamInner,
    capture_client: Audio::IAudioCaptureClient,
    silence: &mut Vec<u64>,
    data_callback: &mut dyn FnMut(&Data, &InputCallbackInfo),
    error_callback: &mut dyn FnMut(StreamError),
) -> ControlFlow {
    unsafe {
        // Get the available data in the shared buffer.
        let mut buffer: *mut u8 = ptr::null_mut();
        loop {
            let mut flags = 0;
            let mut frames_available = match capture_client.GetNextPacketSize() {
                Ok(0) => return ControlFlow::Continue,
                Ok(f) => f,
                Err(err) => {
                    error_callback(windows_err_to_cpal_err(err));
                    return ControlFlow::Break;
                }
            };
            let mut qpc_position: u64 = 0;
            let result = capture_client.GetBuffer(
                &mut buffer,
                &mut frames_available,
                &mut flags,
                None,
                Some(&mut qpc_position),
            );

            match result {
                Err(e) => {
                    error_callback(windows_err_to_cpal_err(e));
                    return ControlFlow::Break;
                }
                Ok(_) => (),
            }

            // AUDCLNT_S_BUFFER_EMPTY is a success code with no acquired packet.
            if frames_available == 0 {
                return ControlFlow::Continue;
            }
            let data = match capture_packet(buffer, flags, frames_available, stream, silence) {
                Ok(data) => data,
                Err(err) => {
                    let _ = capture_client.ReleaseBuffer(frames_available);
                    error_callback(err);
                    return ControlFlow::Break;
                }
            };

            // The `qpc_position` is in 100 nanosecond units. Convert it to nanoseconds.
            let timestamp = match input_timestamp(stream, qpc_position) {
                Ok(ts) => ts,
                Err(err) => {
                    let _ = capture_client.ReleaseBuffer(frames_available);
                    error_callback(err);
                    return ControlFlow::Break;
                }
            };
            let info = InputCallbackInfo { timestamp };
            data_callback(&data, &info);

            // Release the buffer.
            let result = capture_client
                .ReleaseBuffer(frames_available)
                .map_err(windows_err_to_cpal_err);
            if let Err(err) = result {
                error_callback(err);
                return ControlFlow::Break;
            }
        }
    }
}

// Caller holds the captured packet and keeps the silence buffer alive through the callback.
unsafe fn capture_packet(
    buffer: *mut u8, flags: u32, frames: u32, stream: &StreamInner, silence: &mut Vec<u64>,
) -> Result<Data, StreamError> {
    let invalid = || BackendSpecificError { description: "Invalid WASAPI capture packet".into() };
    if frames > stream.max_frames_in_buffer { return Err(invalid().into()); }
    let bytes = (frames as usize).checked_mul(stream.bytes_per_frame.into()).ok_or_else(invalid)?;
    let buffer = if flags & Audio::AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
        // WASAPI can leave the packet's samples undefined when it signals silence.
        silent_samples(silence, bytes, stream.sample_format)?.cast()
    } else if buffer.is_null() {
        return Err(invalid().into());
    } else {
        buffer
    };
    Ok(Data::from_parts(buffer.cast(), bytes / stream.sample_format.sample_size(), stream.sample_format))
}

fn silent_samples(storage: &mut Vec<u64>, bytes: usize, format: SampleFormat) -> Result<*mut u64, StreamError> {
    let words = bytes / 8 + usize::from(bytes % 8 != 0);
    if storage.len() < words {
        storage.try_reserve(words - storage.len()).map_err(|e| BackendSpecificError { description: e.to_string() })?;
        let quiet = if format == SampleFormat::U8 { u64::from_ne_bytes([128; 8]) } else { 0 };
        storage.resize(words, quiet);
    }
    Ok(storage.as_mut_ptr())
}

// The loop for writing output data.
fn process_output(
    stream: &StreamInner,
    render_client: Audio::IAudioRenderClient,
    data_callback: &mut dyn FnMut(&mut Data, &OutputCallbackInfo),
    error_callback: &mut dyn FnMut(StreamError),
) -> ControlFlow {
    // The number of frames available for writing.
    let frames_available = match get_available_frames(stream) {
        Ok(0) => return ControlFlow::Continue, // TODO: Can this happen?
        Ok(n) => n,
        Err(err) => {
            error_callback(err);
            return ControlFlow::Break;
        }
    };

    unsafe {
        let buffer = match render_client.GetBuffer(frames_available) {
            Ok(b) => b,
            Err(e) => {
                error_callback(windows_err_to_cpal_err(e));
                return ControlFlow::Break;
            }
        };

        debug_assert!(!buffer.is_null());

        let data = buffer as *mut ();
        let len = frames_available as usize * stream.bytes_per_frame as usize
            / stream.sample_format.sample_size();
        let mut data = Data::from_parts(data, len, stream.sample_format);
        let sample_rate = stream.config.sample_rate;
        let timestamp = match output_timestamp(stream, frames_available, sample_rate) {
            Ok(ts) => ts,
            Err(err) => {
                error_callback(err);
                return ControlFlow::Break;
            }
        };
        let info = OutputCallbackInfo { timestamp };
        data_callback(&mut data, &info);

        if let Err(err) = render_client.ReleaseBuffer(frames_available, 0) {
            error_callback(windows_err_to_cpal_err(err));
            return ControlFlow::Break;
        }
    }

    ControlFlow::Continue
}

/// Convert the given duration in frames at the given sample rate to a `std::time::Duration`.
fn frames_to_duration(frames: u32, rate: crate::SampleRate) -> std::time::Duration {
    let secsf = frames as f64 / rate.0 as f64;
    let secs = secsf as u64;
    let nanos = ((secsf - secs as f64) * 1_000_000_000.0) as u32;
    std::time::Duration::new(secs, nanos)
}

/// Use the stream's `IAudioClock` to produce the current stream instant.
///
/// Uses the QPC position produced via the `GetPosition` method.
fn stream_instant(stream: &StreamInner) -> Result<crate::StreamInstant, StreamError> {
    let mut position: u64 = 0;
    let mut qpc_position: u64 = 0;
    unsafe {
        stream
            .audio_clock
            .GetPosition(&mut position, Some(&mut qpc_position))
            .map_err(windows_err_to_cpal_err::<StreamError>)?;
    };
    // The `qpc_position` is in 100 nanosecond units. Convert it to nanoseconds.
    let qpc_nanos = qpc_position as i128 * 100;
    let instant = crate::StreamInstant::from_nanos_i128(qpc_nanos)
        .expect("performance counter out of range of `StreamInstant` representation");
    Ok(instant)
}

/// Produce the input stream timestamp.
///
/// `buffer_qpc_position` is the `qpc_position` returned via the `GetBuffer` call on the capture
/// client. It represents the instant at which the first sample of the retrieved buffer was
/// captured.
fn input_timestamp(
    stream: &StreamInner,
    buffer_qpc_position: u64,
) -> Result<crate::InputStreamTimestamp, StreamError> {
    // The `qpc_position` is in 100 nanosecond units. Convert it to nanoseconds.
    let qpc_nanos = buffer_qpc_position as i128 * 100;
    let capture = crate::StreamInstant::from_nanos_i128(qpc_nanos)
        .expect("performance counter out of range of `StreamInstant` representation");
    let callback = stream_instant(stream)?;
    Ok(crate::InputStreamTimestamp { capture, callback })
}

/// Produce the output stream timestamp.
///
/// `frames_available` is the number of frames available for writing as reported by subtracting the
/// result of `GetCurrentPadding` from the maximum buffer size.
///
/// `sample_rate` is the rate at which audio frames are processed by the device.
///
/// TODO: The returned `playback` is an estimate that assumes audio is delivered immediately after
/// `frames_available` are consumed. The reality is that there is likely a tiny amount of latency
/// after this, but not sure how to determine this.
fn output_timestamp(
    stream: &StreamInner,
    frames_available: u32,
    sample_rate: crate::SampleRate,
) -> Result<crate::OutputStreamTimestamp, StreamError> {
    let callback = stream_instant(stream)?;
    let buffer_duration = frames_to_duration(frames_available, sample_rate);
    let playback = callback
        .add(buffer_duration)
        .expect("`playback` occurs beyond representation supported by `StreamInstant`");
    Ok(crate::OutputStreamTimestamp { callback, playback })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event() -> HANDLE {
        unsafe {
            Threading::CreateEventA(None, false, false, windows::core::PCSTR(ptr::null())).unwrap()
        }
    }

    fn closed(handle: HANDLE) -> bool {
        let mut flags = 0;
        unsafe { Foundation::GetHandleInformation(handle, &mut flags).is_err() }
    }

    #[test]
    fn silent_input_has_aligned_samples_even_without_a_driver_buffer() {
        for (format, word) in [(SampleFormat::F32, 0), (SampleFormat::U8, u64::from_ne_bytes([128; 8]))] {
            let mut storage = Vec::new();
            silent_samples(&mut storage, 17, format).unwrap();
            assert_eq!(storage, [word; 3]);
        }
    }

    #[test]
    fn input_event_and_thread_allocation_failures_return_build_errors() {
        let refused = Err(windows::core::Error::from(Foundation::E_OUTOFMEMORY));
        assert!(Stream::start(refused, "input", |_, _| panic!("no event to wait on")).is_err());
        let pending = event();
        assert!(
            Stream::start(Ok(Event(pending)), "input", |_, _| Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "thread refused"
            )))
            .is_err()
        );
        assert!(closed(pending));
    }

    #[test]
    fn refused_event_registration_closes_the_new_event() {
        let event = Event::new().unwrap();
        let raw = event.0;
        assert!(event.register(|_| Err(Foundation::E_FAIL.into())).is_err());
        assert!(closed(raw));
    }

    #[test]
    fn a_refused_wake_still_joins_the_worker_before_closing_its_wait_handle() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let finished = Arc::new(AtomicBool::new(false));
        // This handle permits waiting but Windows refuses SetEvent on it.
        let pending = unsafe {
            Threading::CreateEventExW(None, None, Threading::CREATE_EVENT(0), Threading::SYNCHRONIZATION_SYNCHRONIZE.0)
        }.unwrap();
        let worker_finished = finished.clone();
        let stream = Stream::start(Ok(Event(pending)), "input", move |handle, commands| {
            thread::Builder::new().spawn(move || {
                assert_eq!(wait_for_handle_signal(&[handle.0]).unwrap(), None);
                assert!(matches!(commands.recv().unwrap(), Command::Terminate));
                assert!(!closed(handle.0));
                worker_finished.store(true, Ordering::SeqCst);
            })
        }).unwrap();
        drop(stream);
        assert!(finished.load(Ordering::SeqCst));
        assert!(closed(pending));
    }

    #[test]
    fn dropping_a_stream_after_the_capture_worker_ended_closes_its_event() {
        let pending = event();
        let (commands, receiver) = channel();
        drop(receiver);
        drop(Stream {
            thread: None,
            commands,
            pending_scheduled_event: Arc::new(Event(pending)),
        });
        assert!(closed(pending));
    }
}
