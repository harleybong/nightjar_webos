//! What a stream asks for, from Nightjar's shared settings: the same catalog the desktop app
//! edits (`nightjar_desktop_config`), with each PC's and game's own settings applied first.

use nightjar_core::sdp::{
    SCM_HEVC, SCM_HEVC_MAIN10, VIDEO_FORMAT_H264, VIDEO_FORMAT_H265, VIDEO_FORMAT_H265_MAIN10,
};
use nightjar_desktop_config::config::{
    CodecPreference, HostDisplay, Settings, TV_AUDIO_DELAY_MAX_MS, TV_H264_MAX_SIZE,
    TV_HEVC_MAX_SIZE, tv_default_bitrate_kbps, tv_max_bitrate_kbps, tv_prefers_hevc,
};
use nightjar_desktop_config::stream_types::{Display, stream_mode};
use nightjar_policy::bitrate::Codec;
use nightjar_policy::choices::LowerBitrate;
use nightjar_policy::viewport_scale::{FormFactor, Viewport, scale};
use serde::Deserialize;
use std::path::Path;

/// Owned options from the first webOS release, before the launcher shared desktop settings.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Previous {
    pub hosts: Vec<String>,
    profile: usize,
    fixed_bitrate: bool,
    mute: bool,
}

impl Previous {
    pub fn read(dir: &Path) -> Option<Self> {
        let bytes = std::fs::read(dir.join("webos-settings.json")).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn apply(&self, settings: &mut Settings) {
        (
            settings.width,
            settings.height,
            settings.fps,
            settings.bitrate_kbps,
        ) = match self.profile {
            1 => (1920, 1080, 30, 12_000),
            2 => (1280, 720, 60, 10_000),
            3 => (1280, 720, 30, 6_000),
            _ => (1920, 1080, 60, 20_000),
        };
        settings.lower_bitrate = if self.fixed_bitrate {
            LowerBitrate::Keep
        } else {
            LowerBitrate::WhenFramesLost
        };
        settings.mute_audio = self.mute;
    }
}

/// Preserve the 1080p launch default while offering 4K as an explicit HEVC mode.
pub fn fit_display(display: Display) -> Display {
    Display {
        width: display.width.min(1920),
        height: display.height.min(1080),
        refresh_hz: display.refresh_hz.min(60.0),
        ..display
    }
}

/// Fallback TV panel when SDL-webOS does not report the panel resolution or refresh rate.
pub const TV_DISPLAY: Display = Display {
    width: 3840,
    height: 2160,
    refresh_hz: 60.0,
    refresh_reported: false,
};

#[derive(Clone, Debug)]
pub struct StreamOptions {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub lower_bitrate: LowerBitrate,
    pub codec: CodecPreference,
    pub sdr_10bit: bool,
    pub hevc_available: bool,
    pub uhd_panel: bool,
    pub mute_audio: bool,
    pub audio_delay_ms: u32,
    pub play_audio_on_host: bool,
    pub sops: bool,
    pub virtual_display: bool,
    pub virtual_display_scale: u32,
    pub virtual_display_dpi: u32,
    pub host_display: HostDisplay,
}

impl StreamOptions {
    /// Applies per-host and per-game settings before fitting the negotiated decoder limits.
    pub fn from_settings(settings: &Settings, display: Display, hevc_available: bool) -> Self {
        let (width, height, fps, _) = stream_mode(settings, display);
        Self {
            width,
            height,
            fps: fps.clamp(1, 60),
            bitrate_kbps: settings.bitrate_kbps,
            lower_bitrate: settings.lower_bitrate,
            codec: settings.codec,
            sdr_10bit: settings.sdr_10bit,
            hevc_available,
            uhd_panel: false,
            mute_audio: settings.mute_audio,
            audio_delay_ms: settings.tv_audio_delay_ms.min(TV_AUDIO_DELAY_MAX_MS),
            play_audio_on_host: settings.play_audio_on_host,
            sops: settings.sops,
            virtual_display: settings.virtual_display,
            virtual_display_scale: settings.virtual_display_scale,
            virtual_display_dpi: settings.virtual_display_dpi,
            host_display: settings.host_display,
        }
    }

    pub fn video_mode(&self, host_codecs: u32) -> VideoMode {
        let wants_hevc = tv_prefers_hevc(self.codec, self.width, self.height, self.sdr_10bit);
        let supports_hevc = self.hevc_available && host_codecs & (SCM_HEVC | SCM_HEVC_MAIN10) != 0;
        let format = if wants_hevc && supports_hevc {
            if host_codecs & SCM_HEVC_MAIN10 != 0 && (self.sdr_10bit || host_codecs & SCM_HEVC == 0)
            {
                VIDEO_FORMAT_H265_MAIN10
            } else {
                VIDEO_FORMAT_H265
            }
        } else {
            VIDEO_FORMAT_H264
        };
        let hevc = format != VIDEO_FORMAT_H264;
        let (max_w, max_h) = if hevc || self.uhd_panel {
            TV_HEVC_MAX_SIZE
        } else {
            TV_H264_MAX_SIZE
        };
        let ratio = (f64::from(max_w) / f64::from(self.width))
            .min(f64::from(max_h) / f64::from(self.height))
            .min(1.0);
        let width = ((f64::from(self.width) * ratio) as u32).max(64) & !1;
        let height = ((f64::from(self.height) * ratio) as u32).max(64) & !1;
        let max_kbps = tv_max_bitrate_kbps(width, height, hevc);
        let bitrate_kbps = if self.bitrate_kbps == 0 {
            tv_default_bitrate_kbps(width, height, self.fps, hevc)
        } else {
            self.bitrate_kbps
        }
        .clamp(1_000, max_kbps);
        VideoMode {
            width,
            height,
            format,
            bitrate_kbps,
            max_kbps,
        }
    }
}

pub struct VideoMode {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub bitrate_kbps: u32,
    pub max_kbps: u32,
}

impl VideoMode {
    pub fn codec_name(&self) -> &'static str {
        codec_name(self.format)
    }
}

pub fn codec_name(format: u32) -> &'static str {
    match format {
        VIDEO_FORMAT_H265_MAIN10 => "HEVC 10-bit",
        VIDEO_FORMAT_H265 => "HEVC",
        _ => "H.264",
    }
}

pub fn bitrate_codec(format: u32) -> Codec {
    match format {
        VIDEO_FORMAT_H265 | VIDEO_FORMAT_H265_MAIN10 => Codec::Hevc,
        _ => Codec::H264,
    }
}

/// The interface size a TV's 1920×1080 plane gets on a first start: Nightjar's TV rule
/// (`nightjar_policy::viewport_scale`, as on Android TV), rounded to an Interface size step.
pub fn tv_zoom_percent() -> u32 {
    let viewport = Viewport {
        width_dp: 1920.0,
        height_dp: 1080.0,
        dpi: 0.0,
        form: FormFactor::Tv,
        user_scale_pct: 100,
        tv_compact: false,
    };
    let percent = (scale(&viewport).ui * 100.0).round() as u32;
    nightjar_policy::settings_catalog_gen::UI_ZOOM_STEPS
        .iter()
        .copied()
        .min_by_key(|step| step.abs_diff(percent))
        .unwrap_or(150)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_keeps_hd_h264_and_uses_hevc_for_4k() {
        let hd = StreamOptions::from_settings(&Settings::default(), fit_display(TV_DISPLAY), true);
        let modes = SCM_HEVC | SCM_HEVC_MAIN10;
        assert_eq!(hd.video_mode(modes).format, VIDEO_FORMAT_H264);
        let settings = Settings {
            width: 3840,
            height: 2160,
            fps: 120,
            bitrate_kbps: 120_000,
            ..Settings::default()
        };
        let uhd = StreamOptions::from_settings(&settings, fit_display(TV_DISPLAY), true);
        let hevc = uhd.video_mode(modes);
        assert_eq!((hevc.width, hevc.height, uhd.fps), (3840, 2160, 60));
        assert_eq!(
            (hevc.format, hevc.bitrate_kbps),
            (VIDEO_FORMAT_H265, 60_000)
        );

        let h264 = uhd.video_mode(0);
        assert_eq!((h264.width, h264.height), TV_H264_MAX_SIZE);
        assert_eq!(
            (h264.format, h264.bitrate_kbps),
            (VIDEO_FORMAT_H264, 65_000)
        );
        let h264 = StreamOptions::from_settings(&settings, fit_display(TV_DISPLAY), false)
            .video_mode(modes);
        assert_eq!(
            (h264.width, h264.height, h264.format),
            (1920, 1080, VIDEO_FORMAT_H264)
        );
    }

    #[test]
    fn uhd_panel_can_request_4k_h264_with_its_own_bitrate_limit() {
        let settings = Settings {
            width: 3840,
            height: 2160,
            codec: CodecPreference::H264,
            bitrate_kbps: 70_000,
            ..Settings::default()
        };
        let mut options = StreamOptions::from_settings(&settings, fit_display(TV_DISPLAY), true);
        options.uhd_panel = true;
        let mode = options.video_mode(SCM_HEVC);
        assert_eq!(
            (mode.width, mode.height, mode.format, mode.bitrate_kbps),
            (3840, 2160, VIDEO_FORMAT_H264, 50_000)
        );
    }

    #[test]
    fn hevc_prefers_requested_bit_depth_and_uses_the_hosts_supported_profile() {
        let settings = Settings {
            codec: CodecPreference::Hevc,
            sdr_10bit: true,
            tv_audio_delay_ms: 600,
            ..Settings::default()
        };
        let options = StreamOptions::from_settings(&settings, fit_display(TV_DISPLAY), true);
        assert_eq!(options.audio_delay_ms, 500);
        assert_eq!(
            options.video_mode(SCM_HEVC | SCM_HEVC_MAIN10).format,
            VIDEO_FORMAT_H265_MAIN10
        );
        assert_eq!(options.video_mode(SCM_HEVC).format, VIDEO_FORMAT_H265);
    }
}
