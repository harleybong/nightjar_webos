//! NDL DirectMedia AVC through 1080p, Starfish UHD AVC and HEVC, and stereo Opus/SDL audio.
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr::{NonNull, null};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use libloading::Library;
use nightjar_core::sdp::{VIDEO_FORMAT_H264, VIDEO_FORMAT_H265, VIDEO_FORMAT_H265_MAIN10};
use nightjar_core::session::{
    AudioRenderer, AudioSetup, DecodeStatus, VideoDecoder, VideoSetup, now_us,
};
use nightjar_core::video::{Frame, FrameType};

use crate::logf;
use crate::sdl::load_library as load_sdl;

fn symbol<T: Copy>(lib: &Library, name: &str) -> Result<T, String> {
    unsafe { lib.get::<T>(name.as_bytes()) }
        .map(|symbol| *symbol)
        .map_err(|e| format!("{name}: {e}"))
}

/// What a stretch of frames took on their way to the TV, for the statistics: each stage Nightjar
/// can see, from the host's own report to NDL taking the frame.
#[derive(Default)]
pub struct Timing {
    pub frames: u32,
    /// The host's capture to send of each frame that reports it, in 1/10 ms.
    pub host: Vec<u16>,
    /// The frame's first packet to its last: its transfer over the network.
    pub arrive_us: u64,
    pub arrive_max_us: u64,
    /// The frame complete to its hand-off: Nightjar's queue.
    pub queue_us: u64,
    pub queue_max_us: u64,
    /// The hand-off itself (`NDL_DirectVideoPlay`), which blocks while NDL is full.
    pub submit_us: u64,
    pub submit_max_us: u64,
    pub bytes: u64,
    pub bytes_max: u64,
}

/// A stretch of [`Timing`] in milliseconds and kilobytes.
pub struct Summary {
    /// The host's capture to send: average and 95th percentile, where the host reports it.
    pub host: Option<(f32, f32)>,
    /// A frame's transfer, first packet to last: average and most.
    pub arrive: (f32, f32),
    /// Nightjar's queue and the hand-off to NDL together: average and most.
    pub handoff: (f32, f32),
    /// The frames' size: average and most.
    pub kb: (f32, f32),
}

impl Timing {
    pub fn summary(&self) -> Option<Summary> {
        if self.frames == 0 {
            return None;
        }
        let n = self.frames as f32;
        let ms = |us: u64| us as f32 / 1000.0;
        let host = (!self.host.is_empty()).then(|| {
            let mut sorted = self.host.clone();
            sorted.sort_unstable();
            let avg =
                sorted.iter().map(|&v| f32::from(v)).sum::<f32>() / sorted.len() as f32 / 10.0;
            let p95 = f32::from(sorted[(sorted.len() * 95 / 100).min(sorted.len() - 1)]) / 10.0;
            (avg, p95)
        });
        Some(Summary {
            host,
            arrive: (ms(self.arrive_us) / n, ms(self.arrive_max_us)),
            handoff: (
                ms(self.queue_us + self.submit_us) / n,
                ms(self.queue_max_us.max(self.submit_max_us)),
            ),
            kb: (
                self.bytes as f32 / 1024.0 / n,
                self.bytes_max as f32 / 1024.0,
            ),
        })
    }
}

#[derive(Default)]
pub struct MediaShared {
    timing: Mutex<Timing>,
    error: Mutex<String>,
    pub control_messages: Mutex<Vec<u16>>,
    pub frames: AtomicU64,
    pub video_format: AtomicU32,
    pub video_bytes: AtomicU64,
    pub handoff_us: AtomicU64,
    pub play_errors: AtomicU64,
    pub starfish_latency_us: AtomicU32,
    pub audio_errors: AtomicU64,
}

impl MediaShared {
    pub fn take_timing(&self) -> Timing {
        std::mem::take(&mut *self.timing.lock().unwrap_or_else(|p| p.into_inner()))
    }

    pub fn take_error(&self) -> String {
        std::mem::take(&mut *self.error.lock().unwrap_or_else(|p| p.into_inner()))
    }

    fn fail(&self, message: String) {
        logf!("media: {message}");
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = message;
    }

    pub fn offers(&self, message: u16) -> bool {
        self.control_messages
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&message)
    }
}

pub fn resource_lost() -> bool {
    RESOURCE_RELEASED.load(Relaxed)
}

static RESOURCE_RELEASED: AtomicBool = AtomicBool::new(false);

extern "C" fn resource_released(_: *const c_char) {
    RESOURCE_RELEASED.store(true, Relaxed);
}

#[repr(C)]
struct VideoInfo {
    width: c_int,
    height: c_int,
    source: c_int,
}

type NdlOperation = unsafe extern "C" fn() -> c_int;

struct TvVideo {
    counters: Arc<MediaShared>,
    device: Option<VideoDevice>,
    failed: bool,
    rejected_since: Option<std::time::Instant>,
}

enum VideoDevice {
    Ndl(NdlDevice),
    Starfish(crate::smp::Video),
}

struct NdlDevice {
    close: NdlOperation,
    quit: NdlOperation,
    play: unsafe extern "C" fn(*mut c_void, c_uint) -> c_int,
    error: unsafe extern "C" fn() -> *const c_char,
    _lib: Library,
}

impl NdlDevice {
    fn open(
        app_id: &CStr,
        area: (i32, i32, i32, i32),
        state: i32,
        width: i32,
        height: i32,
    ) -> Result<Self, String> {
        let lib = unsafe { Library::new("libNDL_directmedia.so.1") }
            .map_err(|e| format!("NDL v1: {e}"))?;
        type Init =
            unsafe extern "C" fn(*const c_char, Option<extern "C" fn(*const c_char)>) -> c_int;
        type Open = unsafe extern "C" fn(*mut VideoInfo) -> c_int;
        type SetArea = unsafe extern "C" fn(c_int, c_int, c_int, c_int) -> c_int;
        type State = unsafe extern "C" fn(c_int) -> c_int;
        let init: Init = symbol(&lib, "NDL_DirectMediaInit")?;
        let open: Open = symbol(&lib, "NDL_DirectVideoOpen")?;
        let set_area: SetArea = symbol(&lib, "NDL_DirectVideoSetArea")?;
        let error: unsafe extern "C" fn() -> *const c_char =
            symbol(&lib, "NDL_DirectMediaGetError")?;
        let close = symbol(&lib, "NDL_DirectVideoClose")?;
        let quit: NdlOperation = symbol(&lib, "NDL_DirectMediaQuit")?;
        let play = symbol(&lib, "NDL_DirectVideoPlay")?;
        RESOURCE_RELEASED.store(false, Relaxed);
        if unsafe { init(app_id.as_ptr(), Some(resource_released)) } != 0 {
            return Err(format!("NDL_DirectMediaInit: {}", error_text(error)));
        }
        if let Ok(set_state) = symbol::<State>(&lib, "NDL_DirectMediaSetAppState") {
            unsafe {
                set_state(state);
            }
        }
        let mut info = VideoInfo {
            width,
            height,
            source: 1,
        };
        if unsafe { open(&mut info) } != 0 {
            let message = format!("NDL_DirectVideoOpen: {}", error_text(error));
            unsafe {
                quit();
            }
            return Err(message);
        }
        let (x, y, w, h) = area;
        if unsafe { set_area(x, y, w, h) } != 0 {
            logf!("NDL_DirectVideoSetArea: {}", error_text(error));
        }
        Ok(Self {
            close,
            quit,
            play,
            error,
            _lib: lib,
        })
    }
}

impl Drop for NdlDevice {
    fn drop(&mut self) {
        unsafe {
            (self.close)();
            (self.quit)();
        }
    }
}

fn error_text(get_error: unsafe extern "C" fn() -> *const c_char) -> String {
    let ptr = unsafe { get_error() };
    if ptr.is_null() {
        return "sem detalhes".into();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

pub fn video_decoder(counters: Arc<MediaShared>) -> Box<dyn VideoDecoder> {
    Box::new(TvVideo {
        counters,
        device: None,
        failed: false,
        rejected_since: None,
    })
}

pub fn audio_renderer(counters: Arc<MediaShared>, delay_ms: u32) -> Box<dyn AudioRenderer> {
    Box::new(Stereo::new(counters, delay_ms))
}

/// DirectMedia v1 has a dedicated low-latency AVC path. Larger AVC frames need
/// a UHD Starfish pipeline with explicit stream dimensions, just like HEVC.
pub fn video_path(format: u32, width: i32, height: i32) -> Result<Option<crate::smp::Codec>, &'static str> {
    if width <= 0 || height <= 0 || width > 3840 || height > 2160 {
        return Err("A resolução solicitada ultrapassa os limites do decodificador da TV.");
    }
    match format {
        VIDEO_FORMAT_H264 if width <= 1920 && height <= 1080 => Ok(None),
        VIDEO_FORMAT_H264 => Ok(Some(crate::smp::Codec::Avc)),
        VIDEO_FORMAT_H265 | VIDEO_FORMAT_H265_MAIN10 => Ok(Some(crate::smp::Codec::Hevc)),
        _ => Err("O decodificador da TV não oferece o formato de vídeo recebido."),
    }
}

impl VideoDecoder for TvVideo {
    fn setup(&mut self, info: &VideoSetup) -> Result<(), i32> {
        if info.width <= 0 || info.height <= 0 || info.fps <= 0 {
            return Err(-1);
        }
        RESOURCE_RELEASED.store(false, Relaxed);
        let device = match video_path(info.format, info.width, info.height) {
            Ok(Some(codec)) => crate::smp::Video::open(codec, info.width, info.height, info.fps)
                .map(VideoDevice::Starfish),
            Ok(None) => NdlDevice::open(crate::APP_ID, fit_area(info.width, info.height), 0, info.width, info.height)
                .map(VideoDevice::Ndl),
            Err(message) => Err(message.to_owned()),
        };
        match device {
            Ok(device) => {
                logf!("{}x{} @ {}: {}", info.width, info.height, info.fps,
                    match &device { VideoDevice::Ndl(_) => "NDL AVC", VideoDevice::Starfish(_) => "Starfish (video only)" });
                self.device = Some(device);
                self.counters.video_format.store(info.format, Relaxed);
                Ok(())
            }
            Err(e) => {
                self.counters.fail(e);
                Err(-2)
            }
        }
    }

    fn submit(&mut self, frame: &Frame) -> DecodeStatus {
        let Some(device) = &self.device else {
            return DecodeStatus::NeedIdr;
        };
        if self.failed || RESOURCE_RELEASED.load(Relaxed) {
            return DecodeStatus::Ok;
        }
        let data = frame.data();
        let start = now_us();
        let rc = match device {
            VideoDevice::Ndl(ndl) => unsafe {
                (ndl.play)(data.as_ptr().cast_mut().cast(), data.len() as c_uint)
            },
            VideoDevice::Starfish(video) => {
                let rc = video.feed(data, frame.frame_type == FrameType::Idr);
                if rc == 0 {
                    self.rejected_since = None;
                } else if self.rejected_since.get_or_insert_with(std::time::Instant::now).elapsed()
                    >= std::time::Duration::from_secs(4)
                {
                    self.failed = true;
                    self.counters.fail("O Starfish da TV não conseguiu receber o vídeo. Tente 1080p ou outra taxa de quadros.".into());
                }
                let latency = video.take_latency();
                if latency != 0 {
                    self.counters.starfish_latency_us.store(latency, Relaxed);
                }
                rc
            }
        };
        if rc != 0 {
            let errors = self.counters.play_errors.fetch_add(1, Relaxed);
            if errors < 3 {
                match device {
                    VideoDevice::Ndl(ndl) => {
                        logf!("NDL_DirectVideoPlay ({rc}): {}", error_text(ndl.error))
                    }
                    VideoDevice::Starfish(_) => logf!("Starfish video feed returned {rc}"),
                }
            }
            return DecodeStatus::NeedIdr;
        }
        let elapsed = now_us().saturating_sub(start);
        let bytes = data.len() as u64;
        self.counters.handoff_us.fetch_add(elapsed, Relaxed);
        self.counters.video_bytes.fetch_add(bytes, Relaxed);
        self.counters.frames.fetch_add(1, Relaxed);
        let mut timing = self
            .counters
            .timing
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        timing.frames += 1;
        if frame.host_processing_latency > 0 {
            timing.host.push(frame.host_processing_latency);
        }
        let arrive = frame.enqueue_time_us.saturating_sub(frame.receive_time_us);
        let queue = start.saturating_sub(frame.enqueue_time_us);
        timing.arrive_us += arrive;
        timing.arrive_max_us = timing.arrive_max_us.max(arrive);
        timing.queue_us += queue;
        timing.queue_max_us = timing.queue_max_us.max(queue);
        timing.submit_us += elapsed;
        timing.submit_max_us = timing.submit_max_us.max(elapsed);
        timing.bytes += bytes;
        timing.bytes_max = timing.bytes_max.max(bytes);
        DecodeStatus::Ok
    }

    fn cleanup(&mut self) {
        self.device.take();
    }
}

fn fit_area(width: i32, height: i32) -> (i32, i32, i32, i32) {
    let w = (1080 * i64::from(width) / i64::from(height)).clamp(1, 1920) as i32;
    let h = (1920 * i64::from(height) / i64::from(width)).clamp(1, 1080) as i32;
    ((1920 - w) / 2, (1080 - h) / 2, w, h)
}

struct Opus {
    decoder: NonNull<c_void>,
    decode: unsafe extern "C" fn(*mut c_void, *const u8, i32, *mut i16, c_int, c_int) -> c_int,
    destroy: unsafe extern "C" fn(*mut c_void),
    _lib: Library,
}

impl Opus {
    fn open(rate: u32) -> Result<Self, String> {
        let bundled = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|app| app.join("lib/libopus.so.0")));
        let lib = if let Some(path) = bundled.filter(|p| p.exists()) {
            unsafe { Library::new(path) }
        } else {
            unsafe { Library::new("libopus.so.0") }
        }
        .map_err(|e| format!("libopus: {e}"))?;
        let create: unsafe extern "C" fn(i32, c_int, *mut c_int) -> *mut c_void =
            symbol(&lib, "opus_decoder_create")?;
        let decode = symbol(&lib, "opus_decode")?;
        let destroy = symbol(&lib, "opus_decoder_destroy")?;
        let mut error = 0;
        let decoder = NonNull::new(unsafe { create(rate as i32, 2, &mut error) })
            .ok_or_else(|| format!("opus_decoder_create: {error}"))?;
        Ok(Self {
            decoder,
            decode,
            destroy,
            _lib: lib,
        })
    }
}

// The engine moves this decoder to the audio worker. Only that worker calls into Opus.
unsafe impl Send for Opus {}

impl Drop for Opus {
    fn drop(&mut self) {
        unsafe {
            (self.destroy)(self.decoder.as_ptr());
        }
    }
}

#[repr(C)]
struct AudioSpec {
    freq: c_int,
    format: u16,
    channels: u8,
    silence: u8,
    samples: u16,
    padding: u16,
    size: u32,
    callback: Option<unsafe extern "C" fn(*mut c_void, *mut u8, c_int)>,
    userdata: *mut c_void,
}

struct AudioOut {
    device: u32,
    pause: unsafe extern "C" fn(u32, c_int),
    queue: unsafe extern "C" fn(u32, *const c_void, u32) -> c_int,
    queued: unsafe extern "C" fn(u32) -> u32,
    close: unsafe extern "C" fn(u32),
    quit: unsafe extern "C" fn(u32),
    _lib: Library,
}

const AUDIO: u32 = 0x10;

impl AudioOut {
    fn open(rate: u32) -> Result<Self, String> {
        let lib = load_sdl()?;
        type Open = unsafe extern "C" fn(
            *const c_char,
            c_int,
            *const AudioSpec,
            *mut AudioSpec,
            c_int,
        ) -> u32;
        let init: unsafe extern "C" fn(u32) -> c_int = symbol(&lib, "SDL_InitSubSystem")?;
        let quit: unsafe extern "C" fn(u32) = symbol(&lib, "SDL_QuitSubSystem")?;
        let open: Open = symbol(&lib, "SDL_OpenAudioDevice")?;
        let error = symbol(&lib, "SDL_GetError")?;
        let pause = symbol(&lib, "SDL_PauseAudioDevice")?;
        let queue = symbol(&lib, "SDL_QueueAudio")?;
        let queued = symbol(&lib, "SDL_GetQueuedAudioSize")?;
        let close = symbol(&lib, "SDL_CloseAudioDevice")?;
        if unsafe { init(AUDIO) } != 0 {
            return Err(format!("SDL_InitSubSystem: {}", error_text(error)));
        }
        let desired = AudioSpec {
            freq: rate as i32,
            format: 0x8010,
            channels: 2,
            silence: 0,
            samples: 512,
            padding: 0,
            size: 0,
            callback: None,
            userdata: std::ptr::null_mut(),
        };
        let device = unsafe { open(null(), 0, &desired, std::ptr::null_mut(), 0) };
        if device == 0 {
            let message = format!("SDL_OpenAudioDevice: {}", error_text(error));
            unsafe {
                quit(AUDIO);
            }
            return Err(message);
        }
        Ok(Self {
            device,
            pause,
            queue,
            queued,
            close,
            quit,
            _lib: lib,
        })
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        unsafe {
            (self.close)(self.device);
            (self.quit)(AUDIO);
        }
    }
}

pub(super) struct Stereo {
    counters: Arc<MediaShared>,
    output: Option<(Opus, AudioOut)>,
    pcm: Vec<i16>,
    rate: u32,
    frame_samples: usize,
    started: bool,
    delay_ms: u32,
}

impl Stereo {
    pub fn new(counters: Arc<MediaShared>, delay_ms: u32) -> Self {
        Self {
            counters,
            output: None,
            pcm: Vec::new(),
            rate: 0,
            frame_samples: 0,
            started: false,
            delay_ms: delay_ms.min(nightjar_desktop_config::config::TV_AUDIO_DELAY_MAX_MS),
        }
    }
}

impl AudioRenderer for Stereo {
    fn init(&mut self, setup: &AudioSetup) -> Result<(), i32> {
        if setup.opus.channel_count != 2 || setup.samples_per_frame == 0 {
            return Err(-1);
        }
        self.rate = setup.opus.sample_rate;
        self.frame_samples = setup.samples_per_frame as usize;
        self.pcm.resize(self.frame_samples * 2, 0);
        let output =
            Opus::open(self.rate).and_then(|opus| AudioOut::open(self.rate).map(|out| (opus, out)));
        self.output = Some(output.map_err(|e| {
            self.counters.fail(e);
            -2
        })?);
        Ok(())
    }

    fn play(&mut self, packet: Option<&[u8]>) {
        let Some((opus, out)) = &self.output else {
            return;
        };
        let (ptr, len) = packet.map_or((null(), 0), |data| (data.as_ptr(), data.len() as i32));
        let frames = unsafe {
            (opus.decode)(
                opus.decoder.as_ptr(),
                ptr,
                len,
                self.pcm.as_mut_ptr(),
                self.frame_samples as i32,
                0,
            )
        };
        if frames < 0 {
            self.counters.audio_errors.fetch_add(1, Relaxed);
            return;
        }
        let (prime, limit) = audio_queue_bytes(self.rate, self.delay_ms);
        let queued = unsafe { (out.queued)(out.device) };
        // Let queued PCM play through during a burst. Discard only the surplus packet.
        if queued >= limit {
            return;
        }
        if self.started && queued == 0 {
            unsafe { (out.pause)(out.device, 1) };
            self.started = false;
        }
        if unsafe { (out.queue)(out.device, self.pcm.as_ptr().cast(), frames as u32 * 4) } != 0 {
            self.counters.audio_errors.fetch_add(1, Relaxed);
            return;
        }
        if !self.started && unsafe { (out.queued)(out.device) } >= prime {
            unsafe {
                (out.pause)(out.device, 0);
            }
            self.started = true;
        }
    }

    fn cleanup(&mut self) {
        self.output.take();
    }
}

/// Stereo S16: prime the SDL queue with the requested delay and allow 40 ms of clock drift.
fn audio_queue_bytes(sample_rate: u32, delay_ms: u32) -> (u32, u32) {
    let bytes_per_second = sample_rate * 4;
    (
        bytes_per_second * (40 + delay_ms) / 1000,
        bytes_per_second * (80 + delay_ms) / 1000,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_streams_by_negotiated_codec_and_dimensions() {
        use crate::smp::Codec;
        assert_eq!(video_path(VIDEO_FORMAT_H264, 1920, 1080), Ok(None));
        assert_eq!(video_path(VIDEO_FORMAT_H264, 2560, 1080), Ok(Some(Codec::Avc)));
        assert_eq!(video_path(VIDEO_FORMAT_H264, 3840, 2160), Ok(Some(Codec::Avc)));
        for format in [VIDEO_FORMAT_H265, VIDEO_FORMAT_H265_MAIN10] {
            assert_eq!(video_path(format, 3840, 2160), Ok(Some(Codec::Hevc)));
        }
        assert!(video_path(VIDEO_FORMAT_H264, 7680, 4320).is_err());
        assert!(video_path(0, 3840, 2160).is_err());
    }

    #[test]
    fn hardware_video_is_centered_and_keeps_aspect_ratio() {
        assert_eq!(fit_area(1920, 1080), (0, 0, 1920, 1080));
        assert_eq!(fit_area(640, 480), (240, 0, 1440, 1080));
        assert_eq!(fit_area(1920, 800), (0, 140, 1920, 800));
    }

    #[test]
    fn buffer_budget_includes_the_audio_delay() {
        assert_eq!(audio_queue_bytes(48_000, 0), (7_680, 15_360));
        assert_eq!(audio_queue_bytes(48_000, 250), (55_680, 63_360));
        assert_eq!(audio_queue_bytes(48_000, 500), (103_680, 111_360));
    }

    #[test]
    #[ignore = "requires the system's SDL2 and libopus"]
    fn audio_primes_in_40_ms_and_waits_longer_only_with_an_extra_delay() {
        for (extra_ms, frames_to_start) in [(0, 4), (200, 24)] {
            let mut stereo = Stereo::new(Arc::default(), extra_ms);
            let sample_rate = 48_000;
            stereo.rate = sample_rate;
            stereo.frame_samples = 480;
            stereo.pcm.resize(960, 0);
            stereo.output = Some((
                Opus::open(sample_rate).unwrap(),
                AudioOut::open(sample_rate).unwrap(),
            ));
            for _ in 1..frames_to_start {
                stereo.play(None);
                assert!(!stereo.started);
            }
            stereo.play(None);
            assert!(stereo.started);
        }
    }

    // Runs under SDL_AUDIODRIVER=dummy on Linux, with its Opus runtime installed.
    #[test]
    #[ignore = "requires the system's SDL2 and libopus"]
    fn opens_audio_decodes_and_queues_pcm() {
        let opus = Opus::open(48000).unwrap();
        let out = AudioOut::open(48000).unwrap();
        let mut pcm = [0i16; 960];
        let samples =
            unsafe { (opus.decode)(opus.decoder.as_ptr(), null(), 0, pcm.as_mut_ptr(), 480, 0) };
        assert_eq!(samples, 480);
        assert_eq!(
            unsafe { (out.queue)(out.device, pcm.as_ptr().cast(), 1920) },
            0
        );
        assert_eq!(unsafe { (out.queued)(out.device) }, 1920);
    }
}
