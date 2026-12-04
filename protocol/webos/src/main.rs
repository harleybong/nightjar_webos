//! webos-probe: pareia a TV com um host Moonlight (Rubylight, Sunshine, Apollo) e lista os jogos.
//!
//! Uso: webos-probe ENDERECO_DO_HOST[:PORTA_HTTP] [PASTA_DE_DADOS]
//!
//! A porta HTTP padrão é a do Moonlight (47989); o host Rubylight usa a 47985, por exemplo
//! `webos-probe 192.168.31.7:47985`.
//!
//! Na primeira execução gera a identidade do cliente e um PIN de 4 dígitos, que você digita no
//! host; depois guarda o certificado do host na pasta de dados e, nas próximas vezes, só lista
//! os jogos.

use std::path::PathBuf;
use std::sync::Arc;

use nightjar_core::hosts::IdentityStore;
use nightjar_core::hosts::pairing::random_pin;
use nightjar_core::http::{
    ClientIdentity, DEFAULT_HTTP_PORT, HostCapabilities, HostClient, PairResult,
};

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
    let mut args = std::env::args().skip(1);
    let target = args
        .next()
        .ok_or("uso: webos-probe ENDERECO_DO_HOST[:PORTA_HTTP] [PASTA_DE_DADOS]")?;
    // "ip:porta" quando há um único ':' (um endereço IPv6 tem vários e fica como está).
    let (address, port) = match target.split_once(':') {
        Some((host, port)) if !port.contains(':') => (
            host.to_owned(),
            port.parse::<u16>()
                .map_err(|_| format!("porta inválida: {port}"))?,
        ),
        _ => (target.clone(), DEFAULT_HTTP_PORT),
    };
    let dir = PathBuf::from(args.next().unwrap_or_else(|| "nightjar-probe-data".into()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("pasta {}: {e}", dir.display()))?;

    // A identidade do cliente (certificado + chave) fica em identity.json na pasta de dados.
    let loaded = IdentityStore::open(&dir).load_or_create(None, None, None)?;
    let identity = ClientIdentity::from_pem(
        loaded.unique_id.clone(),
        &loaded.certificate_pem,
        &loaded.private_key_pem,
    )
    .map_err(|e| e.to_string())?;
    println!("cliente: {}", loaded.unique_id);

    println!("conectando a {address}:{port}");
    let mut client = HostClient::new(&address, port, Arc::new(identity))
        .map_err(|e| e.to_string())?
        .with_device_name("LG webOS");

    // O certificado do host, guardado no pareamento anterior.
    let cert_path = dir.join("host-cert.pem");
    if let Ok(pem) = std::fs::read_to_string(&cert_path) {
        client = client
            .with_server_certificate_pem(&pem)
            .map_err(|e| e.to_string())?;
    }

    // O serverinfo por HTTP simples sempre diz "não pareado"; só o HTTPS com o certificado
    // guardado mostra o estado verdadeiro.
    let mut info = client.server_info_http(true).map_err(|e| e.to_string())?;
    let mut paired = false;
    let had_cert = client.server_certificate_pem().is_some();
    if had_cert {
        match client.server_info_https() {
            Ok(secure) => {
                paired = secure.paired;
                info = secure;
            }
            Err(e) => println!("aviso: HTTPS com o certificado salvo falhou ({e})"),
        }
    }
    println!("host: {} (id {})", info.hostname, info.unique_id);
    println!(
        "versão: {}  GPU: {}",
        info.app_version.as_deref().unwrap_or("?"),
        info.gpu_type.as_deref().unwrap_or("?")
    );
    println!(
        "porta HTTPS: {}  estado: {}  pareado: {}",
        info.https_port, info.state, paired
    );
    println!(
        "codecs (máscara): {}  bitrate pelo host: {} ({} kbps)",
        info.server_codec_mode_support, info.encoder_bitrate_supported, info.encoder_bitrate_kbps
    );

    if !paired {
        if had_cert {
            println!("o certificado salvo não funcionou com este host; refazendo o pareamento.");
            println!("(se falhar, remova o cliente 'LG webOS' na tela de pareamento do host)");
        }
        let pin = random_pin();
        println!("\nDigite este PIN no host: {pin}");
        println!("(aguardando você digitar...)\n");
        match client.pair(&info, &pin).map_err(|e| e.to_string())? {
            PairResult::Paired {
                server_certificate_pem,
            } => {
                std::fs::write(&cert_path, &server_certificate_pem)
                    .map_err(|e| format!("salvar certificado: {e}"))?;
                client = client
                    .with_server_certificate_pem(&server_certificate_pem)
                    .map_err(|e| e.to_string())?;
                println!("pareado com sucesso.");
            }
            PairResult::PinWrong => return Err("o host recusou o PIN".into()),
            PairResult::AlreadyInProgress => {
                return Err("já existe um pareamento em andamento no host".into());
            }
            PairResult::Failed(_) => return Err("o host recusou o pareamento".into()),
        }
    }

    let capabilities =
        HostCapabilities::from_server_info_xml(&info.raw).map_err(|e| e.to_string())?;
    let apps = client.app_list(&capabilities).map_err(|e| e.to_string())?;
    println!("\n{} jogos/apps:", apps.len());
    for app in &apps {
        let hdr = if app.hdr_supported { " (HDR)" } else { "" };
        println!("  [{}] {}{}", app.id, app.name, hdr);
    }
    Ok(())
}
