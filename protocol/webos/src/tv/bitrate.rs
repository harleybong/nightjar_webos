//! Samples the engine once a second and leaves HTTP requests off the SDL and decoder threads.
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::logf;
use nightjar_core::control::ConnectionStatus;
use nightjar_core::http::HostClient;
use nightjar_core::http::foundation::{AbrRequest, HostAbr};
use nightjar_core::session::SessionStats;
use nightjar_policy::bitrate::{AdaptiveBitrateController, Codec};
use nightjar_policy::stats::Stats;

#[derive(Clone, Copy)]
pub(super) struct Sample {
    stats: Stats,
    received: u64,
    lost: u64,
    decoded: u64,
    rtt_ms: Option<f64>,
}

#[derive(Default)]
pub(super) struct Meter {
    last: SessionStats,
    frames: u64,
    handoff_us: u64,
    baseline_rtt_ms: Option<f32>,
    last_video_ms: Option<u64>,
}

impl Meter {
    pub fn sample(
        &mut self,
        now_ms: u64,
        current: SessionStats,
        frames: u64,
        handoff_us: u64,
        fps: u32,
        starfish_ms: Option<f32>,
    ) -> Sample {
        let received = current
            .video
            .frames_completed
            .saturating_sub(self.last.video.frames_completed);
        let lost = current
            .video
            .frame_drops
            .saturating_sub(self.last.video.frame_drops);
        let decoded = frames.saturating_sub(self.frames);
        let submission = handoff_us.saturating_sub(self.handoff_us);
        if received > 0 {
            self.last_video_ms = Some(now_ms);
        }
        let rtt_ms = current
            .rtt
            .map(|(rtt, _)| millis(rtt))
            .filter(|ms| *ms > 0.0);
        if let Some(ms) = rtt_ms {
            self.baseline_rtt_ms =
                Some(self.baseline_rtt_ms.map_or(ms, |base| ms.min(base + 0.05)));
        }
        let stats = Stats {
            now_ms,
            fps,
            recent_video: self
                .last_video_ms
                .is_some_and(|last| now_ms.saturating_sub(last) < 2_000),
            poor_connection: current.connection_status == Some(ConnectionStatus::Poor),
            loss_percent: (received + lost > 0)
                .then(|| 100.0 * lost as f32 / (received + lost) as f32),
            // NDL is asynchronous. This measures how long handing a frame to the TV blocks.
            decode_ms: starfish_ms.or_else(|| (decoded > 0).then(|| submission as f32 / decoded as f32 / 1_000.0)),
            jitter_ms: current.rtt.map(|(_, jitter)| millis(jitter)),
            queue_ms: rtt_ms
                .zip(self.baseline_rtt_ms)
                .map(|(ms, base)| (ms - base).max(0.0)),
            ..Default::default()
        };
        self.last = current;
        self.frames = frames;
        self.handoff_us = handoff_us;
        Sample {
            stats,
            received,
            lost,
            decoded,
            rtt_ms: rtt_ms.map(f64::from),
        }
    }
}

fn millis(duration: Duration) -> f32 {
    duration.as_secs_f32() * 1000.0
}

#[derive(Clone, Copy)]
pub(super) struct Status {
    pub kbps: u32,
    pub label: &'static str,
}

#[derive(Clone, Copy)]
pub(super) struct Settings {
    pub auto: bool,
    pub ceiling: u32,
    pub runtime: bool,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub codec: Codec,
}

pub(super) struct Bitrate {
    sender: Option<SyncSender<Sample>>,
    status: Arc<Mutex<Status>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Bitrate {
    pub fn start(client: &HostClient, settings: Settings) -> Self {
        let status = Arc::new(Mutex::new(Status {
            kbps: settings.ceiling,
            label: if settings.auto {
                "Detectando bitrate automático"
            } else {
                "Bitrate fixo"
            },
        }));
        if !settings.auto {
            return Self {
                sender: None,
                status,
                worker: None,
            };
        }
        let (sender, samples) = mpsc::sync_channel(1);
        let client = client.detached();
        let shared = status.clone();
        let worker = std::thread::spawn(move || {
            let mut publish = |kbps, label| {
                let mut state = shared.lock().unwrap();
                if kbps != state.kbps || label != state.label {
                    logf!("{label}: {kbps} kbps");
                }
                *state = Status { kbps, label };
            };
            let Ok(first) = samples.recv() else { return };
            let following = std::iter::once(first).chain(samples);
            if settings.runtime {
                runtime(&client, settings, following, &mut publish);
            } else if let Ok(caps) = client.abr_capabilities()
                && caps.supported
            {
                let ceiling = if caps.host_max_bitrate > 0 {
                    settings.ceiling.min(caps.host_max_bitrate)
                } else {
                    settings.ceiling
                };
                match client.configure_abr(&AbrRequest::balanced_up_to(ceiling)) {
                    Ok(configured) if configured.enabled => {
                        let mut policy = HostAbr::new(&configured, ceiling, first.stats.now_ms);
                        publish(policy.current_kbps, "Automático pelo PC");
                        for sample in following {
                            policy.add(sample.received, sample.lost, sample.decoded);
                            if let Some(feedback) = policy.due(sample.stats.now_ms, sample.rtt_ms) {
                                let reply = client.abr_feedback(&feedback);
                                match reply {
                                    Ok(action) => {
                                        policy.answered(action.bitrate_applied.then_some(&action));
                                        publish(policy.current_kbps, "Automático pelo PC");
                                    }
                                    Err(e) => {
                                        policy.answered(None);
                                        logf!("Relatório de bitrate: {e}");
                                        publish(policy.current_kbps, "Automático: aguardando o PC");
                                    }
                                }
                            }
                        }
                        if let Err(e) = client.configure_abr(&AbrRequest::off()) {
                            logf!("Desativar bitrate automático no PC: {e}");
                        }
                    }
                    result => {
                        logf!("PC não ativou bitrate automático: {result:?}");
                        publish(settings.ceiling, "Bitrate fixo: ajuste recusado pelo PC");
                    }
                }
            } else {
                publish(
                    settings.ceiling,
                    "Bitrate fixo: PC sem ajuste em tempo real",
                );
            }
        });
        Self {
            sender: Some(sender),
            status,
            worker: Some(worker),
        }
    }

    pub fn sample(&self, sample: Sample) {
        if let Some(sender) = &self.sender {
            let _ = sender.try_send(sample);
        }
    }

    pub fn status(&self) -> Status {
        *self.status.lock().unwrap()
    }

    pub fn stop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Bitrate {
    fn drop(&mut self) {
        self.stop();
    }
}

fn runtime(
    client: &HostClient,
    settings: Settings,
    samples: impl Iterator<Item = Sample>,
    publish: &mut impl FnMut(u32, &'static str),
) {
    let info = client.server_info_https().ok();
    let current = info.as_ref().map_or(0, |info| info.encoder_bitrate_kbps);
    let current = if current == 0 {
        settings.ceiling
    } else {
        current
    };
    let ceiling = info
        .as_ref()
        .map_or(0, |info| info.initial_encoder_bitrate_kbps);
    let ceiling = if ceiling > 0 {
        ceiling.min(settings.ceiling)
    } else {
        settings.ceiling
    };
    runtime_samples(
        settings,
        ceiling,
        current,
        samples,
        |target| {
            client
                .set_bitrate(target)
                .map_err(|error| error.to_string())
        },
        publish,
    );
}

fn runtime_samples(
    settings: Settings,
    ceiling: u32,
    mut current: u32,
    mut samples: impl Iterator<Item = Sample>,
    mut set_bitrate: impl FnMut(u32) -> Result<u32, String>,
    publish: &mut impl FnMut(u32, &'static str),
) {
    let Some(first) = samples.next() else { return };
    let mut policy = AdaptiveBitrateController::with_stream(
        ceiling,
        current,
        settings.fps,
        first.stats.now_ms,
        settings.width,
        settings.height,
        Some(settings.codec),
    );
    let mut retry_after = 0;
    publish(current, "Bitrate automático");
    for sample in std::iter::once(first).chain(samples) {
        let now = sample.stats.now_ms;
        if now < retry_after {
            continue;
        }
        let target = if current > ceiling {
            Some(ceiling)
        } else {
            policy.sample(&sample.stats)
        };
        if let Some(target) = target {
            match set_bitrate(target) {
                Ok(applied) if applied > 0 => {
                    policy.applied(target, applied, now);
                    current = applied;
                    publish(current, "Bitrate automático");
                }
                error => {
                    logf!("Ajuste de bitrate: {error:?}");
                    policy.suspend();
                    retry_after = now.saturating_add(5_000);
                    publish(current, "Automático: aguardando o PC");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_deltas_and_excludes_local_decoder_drops_from_network_loss() {
        let mut meter = Meter::default();
        let mut stats = SessionStats::default();
        stats.video.frames_completed = 57;
        stats.video.frame_drops = 3;
        stats.video.decoder_drops = 20;
        let first = meter.sample(1000, stats, 37, 37_000, 60, None);
        assert_eq!(first.stats.loss_percent, Some(5.0));
        assert_eq!(first.stats.decode_ms, Some(1.0));
        stats.video.frames_completed += 60;
        let second = meter.sample(2000, stats, 97, 157_000, 60, None);
        assert_eq!(second.stats.loss_percent, Some(0.0));
        assert_eq!(second.stats.decode_ms, Some(2.0));
        let delayed = meter.sample(3000, stats, 97, 157_000, 60, Some(52.0));
        assert_eq!(delayed.stats.decode_ms, Some(52.0));
        let idle = meter.sample(4000, stats, 97, 157_000, 60, None);
        assert!(!idle.stats.recent_video);
        assert_eq!(idle.stats.decode_ms, None);
        assert_eq!(idle.stats.loss_percent, None);
    }

    #[test]
    fn the_stream_requests_a_cut_and_recovers_after_the_link_stabilizes() {
        let settings = Settings {
            auto: true,
            ceiling: 20_000,
            runtime: true,
            fps: 60,
            width: 1920,
            height: 1080,
            codec: Codec::H264,
        };
        let samples = (1..=100).map(|second| Sample {
            stats: Stats {
                now_ms: second * 1_000,
                recent_video: true,
                fps: 60,
                loss_percent: Some(if second <= 7 { 8.0 } else { 0.0 }),
                decode_ms: Some(2.0),
                jitter_ms: Some(1.0),
                queue_ms: Some(1.0),
                ..Default::default()
            },
            received: 60,
            lost: 0,
            decoded: 60,
            rtt_ms: Some(3.0),
        });
        let mut requested = Vec::new();
        let mut announced = Vec::new();
        runtime_samples(
            settings,
            20_000,
            20_000,
            samples,
            |target| {
                requested.push(target);
                Ok(target)
            },
            &mut |kbps, _| announced.push(kbps),
        );
        let bottom = requested.iter().min().copied().unwrap();
        assert!(bottom < 20_000);
        assert!(
            requested
                .last()
                .is_some_and(|last| *last > bottom && *last <= 20_000)
        );
        assert_eq!(announced[1..], requested);
    }
}
