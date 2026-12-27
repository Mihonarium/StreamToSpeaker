//! WASAPI-loopback fallback source — Windows only.
#![cfg(windows)]

//! WASAPI-loopback fallback source, using `cpal`.
//!
//! When the driver's capture interface is unavailable, we capture the app's
//! render endpoint if present. Otherwise we follow Windows' default output.
//!
//! cpal 0.15+ on Windows treats the default *output* device as openable for
//! input via WASAPI loopback. We pull samples (of whichever type the
//! device's shared-mode mix format has: float, or an integer of 8 to 64
//! bits), convert to interleaved i16 stereo at 44.1 kHz, and ship them
//! downstream. What is decided on the way (the sample types, how an
//! output's channels become stereo, the capture thread's priority) is in
//! `wasapi_mix`, which tests run anywhere.

use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use crossbeam_channel::{bounded, Receiver, Sender};
use log::{debug, info, warn};

use crate::audio_source::{AudioPacket, AudioSource, LocalPlayback};
use crate::wasapi_mix::{clamp_to_i16, to_i16, Captured, Downmix, ThreadPriority};
use crate::{WIRE_CHANNELS, WIRE_SAMPLE_RATE};

/// Frames per emitted packet downstream (10 ms @ 44.1 kHz).
const FRAMES_PER_PACKET: usize = 441;

/// Captured chunk straight from cpal: already i16, with the output's
/// channels @ native rate.
struct CapturedChunk {
    first_qpc: u64,
    samples: Vec<i16>,
    src_rate: u32,
    src_channels: u16,
}

/// Loopback source built on top of cpal.
pub struct WasapiLoopbackSource {
    // The cpal::Stream is !Send, so we keep it on a dedicated thread; this
    // handle lets us tell that thread to drop the stream and exit.
    _worker: WorkerJoin,
    endpoint: Option<crate::audio_source::LoopbackEndpoint>,
    local_playback: LocalPlayback,
    rx: Receiver<CapturedChunk>,

    // Resampler state (linear interpolation in time domain).
    /// Last sample per channel from the previous chunk (for cross-chunk
    /// interpolation continuity).
    last_l: f32,
    last_r: f32,
    /// Fractional accumulator for the output clock relative to the input
    /// clock (range [0, 1)).
    frac: f32,

    /// Pending interleaved i16 stereo @ 44.1 kHz, waiting to be packetised.
    pending: Vec<i16>,
    /// Start frame and capture time of each resampled chunk still in pending.
    chunk_times: std::collections::VecDeque<(u64, u64)>,
    /// Reusable output buffer.
    scratch: Vec<i16>,
    /// Cumulative output frame counter.
    stream_position: u64,
    /// Native source format for log lines.
    src_rate: u32,
    src_channels: u16,
    /// How the output's channels become stereo.
    downmix: Downmix,
}

impl WasapiLoopbackSource {
    /// A name selects a device by substring. With no name, prefer the app's
    /// output and follow Windows' default while the app's output is absent.
    pub fn new(device_name: Option<&str>) -> Result<Self> {
        match device_name {
            Some(name) => Self::open(Some(name), None),
            None => Self::for_app_output(),
        }
    }

    /// Capture the app's output while it exists, otherwise follow Windows' default.
    pub fn for_app_output() -> Result<Self> {
        let outputs = crate::platform::Platform::this_pc().outputs;
        let endpoint = crate::audio_source::LoopbackEndpoint::new(outputs);
        let name = endpoint.name()?;
        Self::open(name.as_deref(), Some(endpoint))
    }

    fn open(device_name: Option<&str>, endpoint: Option<crate::audio_source::LoopbackEndpoint>) -> Result<Self> {
        let exact = endpoint.is_some();
        let (tx_chunk, rx_chunk) = bounded::<CapturedChunk>(64);
        let (tx_ready, rx_ready) = bounded(1);
        let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let device_name_owned = device_name.map(|s| s.to_string());
        let shutdown_for_thread = shutdown.clone();

        // cpal::Stream is !Send. Build, hold, and drop it all on one
        // dedicated thread. The chunk sender goes to the stream's callback
        // only: when cpal's capture ends (it stops on a device error, such
        // as the device going away), the channel closes and `recv_packet`
        // fails, so the audio loop opens the source again.
        let join = std::thread::Builder::new()
            .name("stream-to-speaker-wasapi-loopback".to_string())
            .spawn(move || {
                let res = build_loopback_stream(device_name_owned.as_deref(), exact, tx_chunk);
                match res {
                    Ok((stream, src_rate, src_channels, mask, name)) => {
                        if tx_ready.send(Ok((src_rate, src_channels, mask, name))).is_err() {
                            return;
                        }
                        // Hold the stream alive until shutdown.
                        while !shutdown_for_thread.load(std::sync::atomic::Ordering::SeqCst) {
                            std::thread::sleep(std::time::Duration::from_millis(200));
                        }
                        drop(stream);
                    }
                    Err(e) => {
                        let _ = tx_ready.send(Err(e));
                    }
                }
            })
            .context("spawning wasapi loopback worker")?;

        let (src_rate, src_channels, mask, opened_name) = rx_ready
            .recv()
            .map_err(|_| anyhow!("wasapi worker died before ready"))??;
        let downmix = Downmix::for_layout(src_channels, mask);
        if src_channels > 2 {
            info!("wasapi-loopback: {src_channels} channels (channel mask {mask:x?}) are mixed down to stereo: {downmix:?}");
        }

        let local_playback = match &endpoint {
            Some(endpoint) => endpoint.local_playback(),
            None => {
                let outputs = crate::platform::Platform::this_pc().outputs;
                LocalPlayback::for_named_output(&*outputs, &opened_name)
            }
        };
        Ok(Self {
            endpoint,
            local_playback,
            _worker: WorkerJoin {
                shutdown,
                handle: Some(join),
            },
            rx: rx_chunk,
            last_l: 0.0,
            last_r: 0.0,
            frac: 0.0,
            chunk_times: Default::default(),
            pending: Vec::with_capacity(FRAMES_PER_PACKET * 4),
            scratch: vec![0i16; FRAMES_PER_PACKET * WIRE_CHANNELS as usize],
            stream_position: 0,
            src_rate,
            src_channels,
            downmix,
        })
    }

    /// Pull at least one chunk from cpal, convert to 44.1 kHz stereo i16,
    /// and push the result into `self.pending`.
    fn refill(&mut self) -> Result<bool> {
        // While this endpoint is quiet the reader still needs to follow a change of source.
        let chunk = match self.rx.recv_timeout(std::time::Duration::from_millis(250)) {
            Ok(chunk) => chunk,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => return Ok(false),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return Err(anyhow!("wasapi capture stream closed")),
        };
        self.absorb_chunk(chunk);

        // Drain anything else that's already queued, opportunistically.
        while let Ok(chunk) = self.rx.try_recv() {
            self.absorb_chunk(chunk);
        }
        Ok(true)
    }

    fn absorb_chunk(&mut self, chunk: CapturedChunk) {
        if chunk.src_channels == 0 {
            return;
        }
        let src_rate = chunk.src_rate.max(1);

        // Step 1: the output's channels become stereo by where each speaker
        // stands (one channel goes to both sides, two stay as they are).
        let stereo = if chunk.src_channels == self.src_channels {
            self.downmix.stereo(&chunk.samples)
        } else {
            Downmix::for_layout(chunk.src_channels, None).stereo(&chunk.samples)
        };

        if stereo.is_empty() {
            return;
        }

        let start_frame = self.stream_position + (self.pending.len() / WIRE_CHANNELS as usize) as u64;
        self.chunk_times.push_back((start_frame, chunk.first_qpc));

        // Step 2: linear-interpolation resample from src_rate -> 44_100.
        let ratio = (src_rate as f32) / (WIRE_SAMPLE_RATE as f32);
        // Output sample index t corresponds to input sample index t * ratio.
        // We iterate until we'd need to look past the end of `stereo`.
        let mut frac = self.frac;
        let mut prev_l = self.last_l;
        let mut prev_r = self.last_r;

        // For continuity across chunks, virtual sample index -1 in the
        // current chunk is `prev_l/prev_r`.  We treat input as
        // [(prev_l,prev_r), stereo[0], stereo[1], ... stereo[n-1]] indexed
        // 0..=n, with idx=0 -> prev sample.
        let n_in = stereo.len();

        loop {
            // Position into the *combined* sequence (prev + stereo).
            // out_pos in input-units = frac, starts at frac (cumulative).
            let in_idx_f = frac;
            let in_idx = in_idx_f.floor() as i32;
            let alpha = in_idx_f - in_idx as f32;

            // We need input samples at in_idx and in_idx+1.
            // in_idx == 0 -> prev sample. in_idx >= 1 -> stereo[in_idx - 1].
            // We can produce an output sample as long as in_idx+1 <= n_in.
            if in_idx + 1 > n_in as i32 {
                // Need more input.
                break;
            }

            let (a_l, a_r) = sample_at(in_idx, prev_l, prev_r, &stereo);
            let (b_l, b_r) = sample_at(in_idx + 1, prev_l, prev_r, &stereo);

            let l = a_l + (b_l - a_l) * alpha;
            let r = a_r + (b_r - a_r) * alpha;

            self.pending.push(clamp_to_i16(l));
            self.pending.push(clamp_to_i16(r));

            frac += ratio;
        }

        // Carry frac into [0,1) and remember the latest input sample as
        // "prev" for the next chunk.
        // Move frac down by the integer part we have consumed; everything
        // up to `n_in` has been processed.
        // Concretely: the next chunk's input index 0 is `stereo[n_in-1]`'s
        // successor.  So we shift frac by n_in.
        frac -= n_in as f32;
        // Numerical guard.
        if !frac.is_finite() {
            frac = 0.0;
        }
        // Keep frac in something sensible.
        while frac < 0.0 {
            frac += 1.0;
        }

        self.frac = frac;
        if let Some(&(l, r)) = stereo.last() {
            prev_l = l;
            prev_r = r;
        }
        self.last_l = prev_l;
        self.last_r = prev_r;
        let _ = (self.src_rate, self.src_channels); // suppress unused on some cfgs
    }
}

#[inline]
fn sample_at(in_idx: i32, prev_l: f32, prev_r: f32, stereo: &[(f32, f32)]) -> (f32, f32) {
    if in_idx <= 0 {
        (prev_l, prev_r)
    } else {
        let i = (in_idx - 1) as usize;
        if i < stereo.len() {
            stereo[i]
        } else {
            // Caller guarantees this doesn't happen, but be safe.
            *stereo.last().unwrap_or(&(0.0, 0.0))
        }
    }
}

impl AudioSource for WasapiLoopbackSource {
    fn needs_reopen(&self) -> bool {
        self.endpoint.as_ref().is_some_and(|d| d.changed())
    }

    fn local_playback(&self) -> LocalPlayback {
        self.local_playback.clone()
    }

    fn name(&self) -> &str {
        "wasapi-loopback"
    }

    fn recv_packet(&mut self) -> Result<AudioPacket> {
        let target = FRAMES_PER_PACKET * WIRE_CHANNELS as usize;
        while self.pending.len() < target {
            if !self.refill()? { return Ok(AudioPacket::silence(FRAMES_PER_PACKET)); }
        }

        // Drain `target` samples into scratch.
        // (Copy out the front, then keep the tail.)
        self.scratch.clear();
        self.scratch.extend(self.pending.drain(..target));

        while self.chunk_times.get(1).is_some_and(|(frame, _)| *frame <= self.stream_position) {
            self.chunk_times.pop_front();
        }
        let timestamp_qpc = self.chunk_times.front().map_or(0, |&(frame, at)| {
            at + (self.stream_position - frame) * crate::qpc::query_performance_frequency() / u64::from(WIRE_SAMPLE_RATE)
        });
        self.stream_position += FRAMES_PER_PACKET as u64;
        debug!(
            "wasapi-loopback emit: {} frames, pending={} samples",
            FRAMES_PER_PACKET,
            self.pending.len()
        );

        Ok(AudioPacket {
            samples: self.scratch.clone(),
            sample_rate: WIRE_SAMPLE_RATE,
            channels: WIRE_CHANNELS,
            timestamp_qpc,
            stream_position: self.stream_position,
            flags: 0,
        })
    }
}
/// Worker join handle wrapper that signals shutdown on drop.
struct WorkerJoin {
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WorkerJoin {
    fn drop(&mut self) {
        self.shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// What the capture thread does with each block Windows hands it.
struct Blocks {
    tx: Sender<CapturedChunk>,
    src_rate: u32,
    src_channels: u16,
    priority: ThreadPriority,
}

impl Blocks {
    /// cpal calls this on its capture thread.
    fn take<T: Captured>(&mut self, data: &[T], info: &cpal::InputCallbackInfo) {
        // The first block raises the priority of the thread it comes on.
        match self.priority.first(raise_this_thread) {
            Some(Ok(())) => debug!("wasapi-loopback: the capture thread runs at time-critical priority"),
            Some(Err(e)) => warn!("wasapi-loopback: the capture thread stays at its ordinary priority: {e}"),
            None => {}
        }
        // WASAPI timestamps the first captured sample. Carry it through the callback
        // queue, resampler and packetizer instead of dating the packet when dequeued.
        let time = info.timestamp();
        let age = time.callback.duration_since(&time.capture).unwrap_or_default();
        let first_qpc = crate::qpc::query_performance_counter()
            .saturating_sub((age.as_secs_f64() * crate::qpc::query_performance_frequency() as f64) as u64);
        let _ = self.tx.try_send(CapturedChunk {
            first_qpc,
            samples: to_i16(data),
            src_rate: self.src_rate,
            src_channels: self.src_channels,
        });
    }
}

/// Raise the priority of the thread that calls this, through a handle to
/// that thread; why Windows refused, if it did.
fn raise_this_thread() -> std::result::Result<(), String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
    // SAFETY: the handle GetCurrentThread gives always means the thread
    // that uses it, and needs no closing.
    unsafe {
        if SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) != 0 {
            Ok(())
        } else {
            Err(format!("SetThreadPriority failed (error {})", GetLastError()))
        }
    }
}

/// Capture blocks of samples of type `T`.
fn capture<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut blocks: Blocks,
) -> std::result::Result<cpal::Stream, cpal::BuildStreamError>
where
    T: cpal::SizedSample + Captured + Send + 'static,
{
    device.build_input_stream(
        config,
        move |data: &[T], info: &cpal::InputCallbackInfo| blocks.take(data, info),
        |e| warn!("wasapi-loopback stream error: {}", e),
        None,
    )
}

/// Build a cpal loopback stream on the *current* thread. Returns the
/// stream (which the caller must keep alive on the same thread) plus the
/// stream's source sample rate / channels, and which speaker each channel
/// is where Windows says.
fn build_loopback_stream(
    device_name: Option<&str>,
    exact: bool,
    tx: Sender<CapturedChunk>,
) -> Result<(cpal::Stream, u32, u16, Option<u32>, String)> {
    let host = cpal::default_host();

    let device = if let Some(name) = device_name {
        let lower = name.to_ascii_lowercase();
        let mut matches = host.output_devices().context("enumerating output devices")?.filter(|d| {
            d.name().is_ok_and(|n| if exact { n == name } else { n.to_ascii_lowercase().contains(&lower) })
        });
        let device = matches.next().ok_or_else(|| anyhow!("no output device matches {:?}", name))?;
        if exact && matches.next().is_some() {
            anyhow::bail!("more than one output has the name {:?}", name);
        }
        device
    } else {
        host.default_output_device()
            .ok_or_else(|| anyhow!("no default output device"))?
    };

    let dev_name = device.name().unwrap_or_else(|_| "<unknown>".to_string());
    let config = device
        .default_output_config()
        .with_context(|| format!("default_output_config on {}", dev_name))?;

    let sample_format = config.sample_format();
    let stream_config: StreamConfig = config.into();
    let src_rate = stream_config.sample_rate.0;
    let src_channels = stream_config.channels;

    info!(
        "wasapi-loopback: device={} format={:?} rate={} channels={}",
        dev_name, sample_format, src_rate, src_channels
    );

    // Which speaker each channel is, for more than two: from the format
    // Windows mixes this output's sound in, when one output has this name.
    let mask = if src_channels > 2 {
        let outputs = crate::platform::Platform::this_pc().outputs;
        crate::audio_source::output_named(&*outputs, &dev_name).and_then(|id| crate::platform::win::mix_channel_mask(&id))
    } else {
        None
    };

    // Every sample type cpal names is captured and converted.
    let blocks = Blocks { tx, src_rate, src_channels, priority: ThreadPriority::default() };
    let stream = match sample_format {
        SampleFormat::I8 => capture::<i8>(&device, &stream_config, blocks),
        SampleFormat::I16 => capture::<i16>(&device, &stream_config, blocks),
        SampleFormat::I32 => capture::<i32>(&device, &stream_config, blocks),
        SampleFormat::I64 => capture::<i64>(&device, &stream_config, blocks),
        SampleFormat::U8 => capture::<u8>(&device, &stream_config, blocks),
        SampleFormat::U16 => capture::<u16>(&device, &stream_config, blocks),
        SampleFormat::U32 => capture::<u32>(&device, &stream_config, blocks),
        SampleFormat::U64 => capture::<u64>(&device, &stream_config, blocks),
        SampleFormat::F32 => capture::<f32>(&device, &stream_config, blocks),
        SampleFormat::F64 => capture::<f64>(&device, &stream_config, blocks),
        other => bail!("unsupported cpal sample format: {:?}", other),
    }
    .with_context(|| format!("building loopback stream on {}", dev_name))?;

    stream.play().context("starting wasapi loopback stream")?;
    Ok((stream, src_rate, src_channels, mask, dev_name))
}
