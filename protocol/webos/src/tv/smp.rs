//! Hardware UHD AVC and HEVC on webOS 4 via the SS4S Starfish video module used by Moonlight TV.
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::ptr::NonNull;
use std::sync::OnceLock;

use crate::logf;

unsafe extern "C" {
    fn nightjar_smp_load(path: *const c_char) -> *const c_char;
    fn nightjar_smp_supports(codec: Codec) -> bool;
    fn nightjar_smp_open(codec: Codec, width: c_int, height: c_int, fps: c_int) -> *mut c_void;
    fn nightjar_smp_feed(
        session: *mut c_void,
        data: *const u8,
        len: usize,
        keyframe: bool,
    ) -> c_int;
    fn nightjar_smp_take_latency() -> u32;
    fn nightjar_smp_close(session: *mut c_void);
}

#[unsafe(no_mangle)]
extern "C" fn nightjar_smp_log(tag: *const c_char, message: *const c_char) {
    if !tag.is_null() && !message.is_null() {
        // SAFETY: the adapter provides NUL-terminated strings for the duration of this call.
        let tag = unsafe { CStr::from_ptr(tag) }.to_string_lossy();
        let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
        logf!("Starfish/{tag}: {message}");
    }
}

// Values from SS4S_VideoCodec in ss4s/video.h.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Codec {
    Avc = 1,
    Hevc = 2,
}

pub fn supports(codec: Codec) -> bool {
    loaded() && unsafe { nightjar_smp_supports(codec) }
}

fn loaded() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Some(dir) = exe.parent() else {
            return false;
        };
        let path = dir.join("lib/ss4s-smp-webos4.so");
        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: a NUL-terminated filename. The error is copied before any other loader call.
        let error = unsafe { nightjar_smp_load(path.as_ptr()) };
        if error.is_null() {
            true
        } else {
            logf!(
                "Starfish unavailable: {}",
                unsafe { CStr::from_ptr(error) }.to_string_lossy()
            );
            false
        }
    })
}

pub struct Video(NonNull<c_void>);

// The video instance is owned by one session and used sequentially on its decoder thread.
// SS4S locks its player context when its own media callbacks run.
unsafe impl Send for Video {}

impl Video {
    pub fn open(codec: Codec, width: i32, height: i32, fps: i32) -> Result<Self, String> {
        if !supports(codec) {
            return Err("O Starfish da TV não oferece esse codec. Experimente H.264 em 1080p.".to_owned());
        }
        // SAFETY: a checked module stays loaded for the life of the process.
        NonNull::new(unsafe { nightjar_smp_open(codec, width, height, fps) })
            .map(Self)
            .ok_or_else(|| "A TV recusou o modo de vídeo solicitado ao Starfish. Experimente 1080p.".to_owned())
    }

    pub fn take_latency(&self) -> u32 {
        // SAFETY: the session is active and the C adapter exchanges an atomic sample.
        unsafe { nightjar_smp_take_latency() }
    }

    pub fn feed(&self, data: &[u8], keyframe: bool) -> i32 {
        // SAFETY: the session is alive and the borrowed frame stays valid for the entire call.
        unsafe { nightjar_smp_feed(self.0.as_ptr(), data.as_ptr(), data.len(), keyframe) }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        // SAFETY: the unique session handle is closed once.
        unsafe { nightjar_smp_close(self.0.as_ptr()) }
    }
}
