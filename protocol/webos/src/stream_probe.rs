//! webos-stream: inicia um jogo no host e recebe vídeo e áudio na TV, sem mostrar nada na tela.
//! Mede quadros por segundo, taxa de vídeo, pacotes de áudio perdidos e uso de CPU, para
//! saber se a TV aguenta a rede, a criptografia e a correção de perdas (FEC) do motor antes
//! de ligar o decodificador da LG.
//!
//! Uso: webos-stream ENDERECO_DO_HOST[:PORTA_HTTP] [opções]
//!   --app ID          jogo a iniciar (padrão: o primeiro da lista)
//!   --codec h264|hevc (padrão: hevc)
//!   --res LxA         (padrão: 1920x1080)
//!   --fps N           (padrão: 60)
//!   --kbps N          (padrão: 20000)
//!   --seconds N       duração do teste (padrão: 20)
//!   --encrypt-video   pede vídeo criptografado, para medir o custo do AES por software
//!   --quit            fecha o app no host ao terminar
//!   --dir PASTA       pasta de dados do webos-probe (padrão: nightjar-probe-data)
//!
//! Antes, rode o webos-probe uma vez, para parear e guardar o certificado do host.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use nightjar_core::hosts::IdentityStore;
use nightjar_core::http::{
    ClientIdentity, DEFAULT_HTTP_PORT, HostCapabilities, HostClient, LaunchRequest, random_ri_key,
};
use nightjar_core::sdp::{
    AudioConfiguration, COLOR_RANGE_LIMITED, COLORSPACE_REC_709, ENCFLG_ALL, ENCFLG_AUDIO,
    StreamConfig, StreamLocation, VIDEO_FORMAT_H264, VIDEO_FORMAT_H265,
};
use nightjar_core::session::{
    AudioRenderer, AudioSetup, DecodeStatus, HostInfo, Interrupt, Listener, Location, Session,
    SessionConfig, Stage, VideoDecoder, VideoSetup,
};
use nightjar_core::video::{Frame, FrameType};

#[derive(Default)]
struct Counters {
    frames: AtomicU64,
    key_frames: AtomicU64,
    video_bytes: AtomicU64,
    audio_packets: AtomicU64,
    audio_lost: AtomicU64,
}

/// Recebe cada quadro, conta e descarta; ainda não decodifica.
struct CountingVideo(Arc<Counters>);

impl VideoDecoder for CountingVideo {
    fn setup(&mut self, setup: &VideoSetup) -> Result<(), i32> {
        println!(
            "vídeo negociado: formato 0x{:04x}, {}x{} a {} fps",
            setup.format, setup.width, setup.height, setup.fps
        );
        Ok(())
    }

    fn submit(&mut self, frame: &Frame) -> DecodeStatus {
        self.0.frames.fetch_add(1, Relaxed);
        if matches!(frame.frame_type, FrameType::Idr) {
            self.0.key_frames.fetch_add(1, Relaxed);
        }
        self.0
            .video_bytes
            .fetch_add(frame.data().len() as u64, Relaxed);
        DecodeStatus::Ok
    }
}

/// Conta os pacotes de áudio e os perdidos; não toca nada.
struct CountingAudio(Arc<Counters>);

impl AudioRenderer for CountingAudio {
    fn init(&mut self, setup: &AudioSetup) -> Result<(), i32> {
        println!(
            "áudio negociado: {} canais, pacotes de {} ms",
            setup.configuration.channel_count, setup.packet_duration_ms
        );
        Ok(())
    }

    fn play(&mut self, packet: Option<&[u8]>) {
        match packet {
            Some(_) => self.0.audio_packets.fetch_add(1, Relaxed),
            None => self.0.audio_lost.fetch_add(1, Relaxed),
        };
    }
}

struct Log;

impl Listener for Log {
    fn stage_starting(&self, stage: Stage) {
        println!("etapa: {}", stage.name());
    }
    fn stage_failed(&self, stage: Stage, error: i32) {
        println!("FALHOU na etapa {} (código {error})", stage.name());
    }
    fn connection_terminated(&self, error: i32) {
        println!("conexão encerrada (código {error})");
    }
    fn log(&self, message: &str) {
        println!("[motor] {message}");
    }
}

struct Options {
    target: String,
    app: Option<i32>,
    format: u32,
    width: i32,
    height: i32,
    fps: i32,
    kbps: i32,
    seconds: u64,
    encrypt_video: bool,
    quit: bool,
    dir: PathBuf,
}

fn parse_options() -> Result<Options, String> {
    let mut args = std::env::args().skip(1);
    let target = args
        .next()
        .ok_or("uso: webos-stream ENDERECO_DO_HOST[:PORTA_HTTP] [opções]")?;
    let mut o = Options {
        target,
        app: None,
        format: VIDEO_FORMAT_H265,
        width: 1920,
        height: 1080,
        fps: 60,
        kbps: 20000,
        seconds: 20,
        encrypt_video: false,
        quit: false,
        dir: PathBuf::from("nightjar-probe-data"),
    };
    while let Some(flag) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} precisa de um valor"));
        match flag.as_str() {
            "--app" => o.app = Some(value("--app")?.parse().map_err(|_| "--app inválido")?),
            "--codec" => {
                o.format = match value("--codec")?.as_str() {
                    "h264" => VIDEO_FORMAT_H264,
                    "hevc" => VIDEO_FORMAT_H265,
                    other => return Err(format!("codec desconhecido: {other}")),
                }
            }
            "--res" => {
                let text = value("--res")?;
                let (w, h) = text
                    .split_once('x')
                    .ok_or("--res deve ser LxA, como 1920x1080")?;
                o.width = w.parse().map_err(|_| "--res inválido")?;
                o.height = h.parse().map_err(|_| "--res inválido")?;
            }
            "--fps" => o.fps = value("--fps")?.parse().map_err(|_| "--fps inválido")?,
            "--kbps" => o.kbps = value("--kbps")?.parse().map_err(|_| "--kbps inválido")?,
            "--seconds" => {
                o.seconds = value("--seconds")?
                    .parse()
                    .map_err(|_| "--seconds inválido")?
            }
            "--encrypt-video" => o.encrypt_video = true,
            "--quit" => o.quit = true,
            "--dir" => o.dir = PathBuf::from(value("--dir")?),
            other => return Err(format!("opção desconhecida: {other}")),
        }
    }
    Ok(o)
}

/// Tempo de CPU deste processo (usuário + sistema), em ticks de 1/100 s.
fn cpu_ticks() -> u64 {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return 0;
    };
    // Depois do nome do processo (entre parênteses) vêm os campos 3 em diante; utime e stime
    // são os campos 14 e 15.
    let Some((_, rest)) = stat.rsplit_once(") ") else {
        return 0;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let get = |i: usize| {
        fields
            .get(i)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    get(11) + get(12)
}

fn main() {
    std::process::exit(match run() {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("erro: {message}");
            1
        }
    });
}

fn run() -> Result<(), String> {
    let o = parse_options()?;
    let (address, port) = match o.target.split_once(':') {
        Some((host, port)) if !port.contains(':') => (
            host.to_owned(),
            port.parse::<u16>()
                .map_err(|_| format!("porta inválida: {port}"))?,
        ),
        _ => (o.target.clone(), DEFAULT_HTTP_PORT),
    };

    let loaded = IdentityStore::open(&o.dir).load_or_create(None, None, None)?;
    let identity = ClientIdentity::from_pem(
        loaded.unique_id.clone(),
        &loaded.certificate_pem,
        &loaded.private_key_pem,
    )
    .map_err(|e| e.to_string())?;

    let cert_path = o.dir.join("host-cert.pem");
    let cert = std::fs::read_to_string(&cert_path).map_err(|_| {
        "sem certificado do host: rode o webos-probe antes, para parear".to_string()
    })?;
    let client = HostClient::new(&address, port, Arc::new(identity))
        .map_err(|e| e.to_string())?
        .with_device_name("LG webOS")
        .with_server_certificate_pem(&cert)
        .map_err(|e| e.to_string())?;

    // O serverinfo por HTTP simples sempre diz "não pareado"; o estado verdadeiro vem do HTTPS.
    // O primeiro pedido só descobre a porta HTTPS do host.
    client.server_info_http(true).map_err(|e| e.to_string())?;
    let info = match client.server_info_https() {
        Ok(secure) if secure.paired => secure,
        Ok(_) => return Err("o host diz que esta TV não está pareada: rode o webos-probe".into()),
        Err(e) => {
            return Err(format!(
                "não consegui falar em HTTPS com o host ({e}); rode o webos-probe para parear de novo"
            ));
        }
    };
    println!("host: {} ({}:{})", info.hostname, address, port);

    let capabilities =
        HostCapabilities::from_server_info_xml(&info.raw).map_err(|e| e.to_string())?;
    let apps = client.app_list(&capabilities).map_err(|e| e.to_string())?;
    let app = match o.app {
        Some(id) => apps
            .iter()
            .find(|a| a.id == id)
            .ok_or(format!("não há app com id {id}"))?,
        None => apps.first().ok_or("o host não lista nenhum app")?,
    };
    println!("app: [{}] {}", app.id, app.name);

    // Chave e id da entrada remota: o mesmo par vai no launch e na configuração do stream.
    let ri_key = random_ri_key();
    let ri_key_id =
        (i32::from_be_bytes(random_ri_key()[..4].try_into().expect("4 bytes"))) & 0x7fff_ffff;

    let mut stream = StreamConfig {
        width: o.width,
        height: o.height,
        fps: o.fps,
        bitrate_kbps: o.kbps,
        location: StreamLocation::Local,
        audio: AudioConfiguration::STEREO,
        supported_video_formats: o.format,
        color_space: COLORSPACE_REC_709,
        color_range: COLOR_RANGE_LIMITED,
        // Sem AES rápido na TV, o vídeo vai sem criptografia (a LAN é a sua); o áudio sempre vai
        // criptografado.
        encryption_flags: if o.encrypt_video {
            ENCFLG_ALL
        } else {
            ENCFLG_AUDIO
        },
        ..Default::default()
    };
    stream.remote_input_aes_key = ri_key;
    stream.remote_input_aes_iv[..4].copy_from_slice(&ri_key_id.to_be_bytes());

    let request = LaunchRequest {
        app_id: app.id,
        width: o.width as u32,
        height: o.height as u32,
        fps: o.fps as u32,
        audio: AudioConfiguration::STEREO,
        ri_key,
        ri_key_id,
        ..Default::default()
    };
    let launched = client
        .launch(&request, &info)
        .map_err(|e| e.to_string())?
        .ok_or("o host recusou iniciar o app")?;

    let host = HostInfo {
        address: address.clone(),
        app_version: info.app_version.clone().unwrap_or_default(),
        rtsp_session_url: launched.rtsp_session_url,
        server_codec_mode_support: info.trusted_codec_mode_support(),
    };
    let config = SessionConfig {
        stream,
        location: Location::Local,
        ..Default::default()
    };

    let counters = Arc::new(Counters::default());
    let interrupt = Interrupt::default();
    println!(
        "iniciando o stream: {}x{} a {} fps, {} kbps, vídeo {}",
        o.width,
        o.height,
        o.fps,
        o.kbps,
        if o.encrypt_video {
            "criptografado"
        } else {
            "sem criptografia"
        }
    );
    let session = Session::start(
        &host,
        config,
        Box::new(CountingVideo(counters.clone())),
        Box::new(CountingAudio(counters.clone())),
        Arc::new(Log),
        &interrupt,
    )
    .map_err(|e| format!("falha ao iniciar o stream: {e}"))?;
    println!("stream no ar por {} s\n", o.seconds);

    let started = Instant::now();
    let (mut last_frames, mut last_bytes, mut last_cpu) = (0u64, 0u64, cpu_ticks());
    for second in 1..=o.seconds {
        std::thread::sleep(Duration::from_secs(1));
        let frames = counters.frames.load(Relaxed);
        let bytes = counters.video_bytes.load(Relaxed);
        let cpu = cpu_ticks();
        println!(
            "{second:>3}s  {:>3} fps  {:>5.1} Mbps  áudio {} (perdidos {})  CPU {}%",
            frames - last_frames,
            (bytes - last_bytes) as f64 * 8.0 / 1_000_000.0,
            counters.audio_packets.load(Relaxed),
            counters.audio_lost.load(Relaxed),
            cpu - last_cpu,
        );
        (last_frames, last_bytes, last_cpu) = (frames, bytes, cpu);
        if second % 5 == 0 {
            println!("      {:?}", session.stats().video);
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    let stats = session.stats();
    println!("\nresumo em {elapsed:.1} s:");
    println!(
        "  quadros: {} ({:.1} fps), chaves: {}",
        counters.frames.load(Relaxed),
        counters.frames.load(Relaxed) as f64 / elapsed,
        counters.key_frames.load(Relaxed)
    );
    println!(
        "  vídeo médio: {:.1} Mbps",
        counters.video_bytes.load(Relaxed) as f64 * 8.0 / 1_000_000.0 / elapsed
    );
    println!(
        "  áudio: {} pacotes, {} perdidos",
        counters.audio_packets.load(Relaxed),
        counters.audio_lost.load(Relaxed)
    );
    println!(
        "  pedidos de IDR: {}, filas estouradas: {}, RTT: {:?}",
        stats.frames_need_idr, stats.decode_queue_overflows, stats.rtt
    );
    println!("  {:?}", stats.video);

    session.stop();
    if o.quit {
        let _ = client.cancel();
        println!("app fechado no host.");
    } else {
        println!("o app continua aberto no host (use --quit para fechá-lo).");
    }
    Ok(())
}
