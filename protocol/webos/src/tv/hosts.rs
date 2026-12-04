//! The PCs the TV knows, on the engine's shared [`HostManager`] (the same `hosts.json`, polling
//! and pairing Android uses), with mDNS discovery and the slow requests (pairing, app lists,
//! quitting, waking) on worker threads that report back as [`Event`]s.

use std::collections::{HashMap, hash_map::Entry};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use nightjar_core::hosts::HostEntry;
use nightjar_core::hosts::manager::{HostManager, HostSnapshot};
use nightjar_core::hosts::pairing::{PairSecret, execute_pair_checked};
use nightjar_core::http::HostClient;
use nightjar_desktop_config::config::parse_address;
use nightjar_policy::hosts::pairing::PairFailureKind;
use nightjar_policy::hosts::{DEFAULT_HTTP_PORT, EndpointSlot};
use nightjar_policy::http::{App, ServerInfo};

use crate::app::{Event, send_event};
use crate::logf;

/// Disk budget for cached box-art thumbnails under `<data_dir>/covers/` (40 MiB).
const COVER_DISK_BUDGET: u64 = 40 * 1024 * 1024;

const MDNS_SERVICE: &str = "_nvstream._tcp.local.";

/// A probe in flight and whether an Add PC request is waiting for its result.
type PendingAdds = Arc<Mutex<HashMap<EndpointSlot, bool>>>;

/// Where and how to reach a PC for one request.
struct Reach {
    address: String,
    http_port: u16,
    https_port: u16,
    cert_der: Option<Vec<u8>>,
}

pub struct Hosts {
    manager: HostManager,
    events: Sender<Event>,
    _mdns: Option<mdns_sd::ServiceDaemon>,
    adding: PendingAdds,
    /// The PCs being read again on a worker, and whether another read was asked for meanwhile.
    refreshing: Arc<Mutex<HashMap<String, bool>>>,
    covers: Sender<CoverJob>,
}

/// What a host's native API said (Rubylight and hosts like it): read on a worker, put into the
/// interface's model as the desktop does (`desktop/src/hosts/native.rs`, `events.rs`).
pub struct NativeRead {
    pub capabilities: nightjar_core::http::NativeCapabilities,
    pub library: Option<nightjar_core::http::NativeLibrary>,
    pub session: Result<rubylight_native_api::session::Session, String>,
    pub update: Option<nightjar_core::http::HostUpdate>,
    pub pairing_requests: Vec<nightjar_core::http::PairingRequest>,
}

/// One cover the interface asked for.
struct CoverJob {
    uuid: String,
    app_id: i32,
    version: String,
    client: Result<HostClient, String>,
}

impl Hosts {
    pub fn open(events: Sender<Event>) -> Result<Self, String> {
        let dir = crate::paths::data_dir();
        let manager = HostManager::open(&dir, None).map_err(|e| e.to_string())?;
        manager.pool().set_device_name("LG TV (Nightjar)");
        let tx = events.clone();
        manager.set_listener(Some(Arc::new(move |_snapshot: &HostSnapshot| {
            send_event(&tx, Event::HostsChanged);
        })));
        manager.start_polling();
        let covers = start_cover_worker(events.clone());
        let mut hosts = Self {
            manager,
            events,
            _mdns: None,
            adding: PendingAdds::default(),
            refreshing: Arc::new(Mutex::new(HashMap::new())),
            covers,
        };
        hosts._mdns = hosts.start_discovery();
        Ok(hosts)
    }

    fn reach(&self, uuid: &str) -> Option<Reach> {
        let s = self.manager.get_snapshot(uuid)?;
        let shared = &s.entry.shared;
        let (address, http_port) = match &s.active_endpoint {
            Some(e) => (e.address.clone(), e.port),
            None => (shared.address.clone(), shared.http_port),
        };
        let https_port = s
            .server_info
            .as_ref()
            .map_or(shared.https_port, |i| i.https_port);
        Some(Reach {
            address,
            http_port: if http_port == 0 {
                DEFAULT_HTTP_PORT
            } else {
                http_port
            },
            https_port,
            cert_der: s.entry.server_certificate_der(),
        })
    }

    /// A client for one request to `uuid`, pinned to its certificate once paired.
    pub fn client(&self, uuid: &str) -> Result<HostClient, String> {
        let reach = self.reach(uuid).ok_or("This PC is no longer known.")?;
        let (client, _) = self
            .manager
            .pool()
            .take(
                &reach.address,
                reach.http_port,
                reach.https_port,
                reach.cert_der.as_deref(),
            )
            .map_err(|e| e.to_string())?;
        Ok(client)
    }

    pub fn address(&self, uuid: &str) -> Option<String> {
        self.reach(uuid).map(|r| r.address)
    }

    /// Reads a PC again on a worker: one that is off waits out its connection timeouts there,
    /// not on the interface, which reads every PC when the app comes back to the foreground. A
    /// read asked for while one runs follows it once.
    pub fn refresh(&self, uuid: &str) {
        {
            let mut busy = self.refreshing.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(again) = busy.get_mut(uuid) {
                *again = true;
                return;
            }
            busy.insert(uuid.to_owned(), false);
        }
        let manager = self.manager.clone();
        let refreshing = Arc::clone(&self.refreshing);
        let uuid = uuid.to_owned();
        std::thread::spawn(move || {
            loop {
                manager.poll_host(&uuid, true);
                let mut busy = refreshing.lock().unwrap_or_else(|e| e.into_inner());
                if busy.get(&uuid) == Some(&true) {
                    busy.insert(uuid.clone(), false);
                    continue;
                }
                busy.remove(&uuid);
                break;
            }
        });
    }

    fn start_discovery(&self) -> Option<mdns_sd::ServiceDaemon> {
        let daemon = mdns_sd::ServiceDaemon::new()
            .map_err(|e| logf!("mdns: {e}"))
            .ok()?;
        let receiver = daemon
            .browse(MDNS_SERVICE)
            .map_err(|e| logf!("mdns browse: {e}"))
            .ok()?;
        let manager = self.manager.clone();
        let adding = self.adding.clone();
        let events = self.events.clone();
        std::thread::Builder::new()
            .name("mdns".into())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    let mdns_sd::ServiceEvent::ServiceResolved(service) = event else {
                        continue;
                    };
                    let mut addresses: Vec<_> = service
                        .addresses
                        .iter()
                        .filter_map(|address| {
                            let ip = address.to_ip_addr();
                            if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
                                return None;
                            }
                            Some((ip.is_ipv6(), address.to_string()))
                        })
                        .collect();
                    addresses.sort_unstable();
                    addresses.dedup();
                    let addresses = addresses.into_iter().map(|(_, address)| address).collect();
                    discover_host(&manager, &adding, &events, addresses, service.port);
                }
            })
            .ok()?;
        Some(daemon)
    }

    /// Adds a PC by the address the person typed.
    pub fn add_manual(&self, address: String) {
        let Some(endpoint) = manual_endpoint(&address) else {
            send_event(&self.events, Event::Added { result: Err(
                "Enter the PC's address and streaming port, for example 192.168.1.20:47989.".into()
            ) });
            return;
        };
        add_in_background(
            &self.manager,
            &self.adding,
            &self.events,
            endpoint,
            Vec::new(),
            true,
        );
    }

    /// Re-adds a saved endpoint from the first webOS release. Its old certificate is accepted
    /// only if pinned HTTPS confirms both the pairing and the UUID it now advertises.
    pub fn restore_previous(&self, endpoint: &str) {
        let Some(EndpointSlot { address, port }) = manual_endpoint(endpoint) else {
            return;
        };
        if address.is_empty()
            || !address
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_:".contains(&b))
        {
            return;
        }
        let manager = self.manager.clone();
        let events = self.events.clone();
        std::thread::spawn(move || {
            let address = address.to_ascii_lowercase();
            let mut entry = HostEntry::default();
            entry.shared.address = address.clone();
            entry.shared.http_port = port;
            entry.shared.manual = true;
            let Some(added) = manager.add_computer_blocking(entry) else {
                return;
            };
            let uuid = added.entry.shared.unique_id;
            if !added.paired
                && let Some(info) = added.server_info
            {
                let root = crate::paths::data_dir().join("hosts");
                let file = if address.contains(':') {
                    root.join("ipv6")
                        .join(format!("{}-{port}.pem", address.replace(':', "_")))
                } else {
                    root.join(format!("{address}-{port}.pem"))
                };
                if let Ok(pem) = std::fs::read_to_string(file)
                    && let Ok(der) = nightjar_core::http::pem_decode_certificate(&pem)
                    && let Ok((client, _)) =
                        manager
                            .pool()
                            .take(&address, port, info.https_port, Some(&der))
                    && let Ok(secure) = client.server_info_https()
                    && secure.paired
                    && secure.unique_id == uuid
                    && manager
                        .set_server_certificate_pem(&uuid, Some(&pem))
                        .is_ok()
                {
                    manager.poll_host(&uuid, true);
                }
            }
            send_event(&events, Event::HostsChanged);
        });
    }

    pub fn remove(&self, uuid: &str) {
        if let Err(e) = self.manager.remove_computer(uuid) {
            logf!("remove {uuid}: {e}");
        }
        send_event(&self.events, Event::HostsChanged);
    }

    /// Pairs with `pin`, which the person types into the PC (Sunshine's PIN page).
    pub fn pair(&self, uuid: &str, pin: String) {
        let manager = self.manager.clone();
        let events = self.events.clone();
        let uuid = uuid.to_owned();
        let reach = self.reach(&uuid);
        std::thread::spawn(move || {
            let result = (|| -> Result<(), String> {
                let reach = reach.ok_or("This PC is no longer known.")?;
                let (client, _) = manager
                    .pool()
                    .take(&reach.address, reach.http_port, reach.https_port, None)
                    .map_err(|e| e.to_string())?;
                let der = execute_pair_checked(&client, &PairSecret::Pin(pin), false, false, &[])
                    .map_err(pair_failure_text)?;
                let mut entry = HostEntry::default();
                entry.set_server_certificate_der(Some(&der));
                manager
                    .set_server_certificate_pem(&uuid, entry.shared.server_certificate.as_deref())
                    .map_err(|e| e.to_string())?;
                manager.poll_host(&uuid, true);
                Ok(())
            })();
            if let Err(e) = &result {
                logf!("pairing failed: {e}");
            }
            send_event(&events, Event::Paired { uuid, result });
        });
    }

    pub fn load_apps(&self, uuid: &str) {
        let events = self.events.clone();
        let uuid = uuid.to_owned();
        let client = self.client(&uuid);
        std::thread::spawn(move || {
            let result = (|| -> Result<(Vec<App>, Box<ServerInfo>), String> {
                let client = client?;
                let info = client.server_info_https().map_err(|e| e.to_string())?;
                if !info.paired {
                    return Err("This TV is no longer paired with the PC. Pair it again.".into());
                }
                let mut apps = client
                    .app_list(&info.capabilities)
                    .map_err(|e| e.to_string())?;
                apps.retain(|a| a.id > 0 || !a.uuid.is_empty());
                Ok((apps, Box::new(info)))
            })();
            send_event(&events, Event::Apps { uuid, result });
        });
    }

    /// Asks for one game's cover; it arrives as `Event::Cover`, `Event::CoverMissing`, or
    /// `Event::CoverFailed`.
    pub fn load_cover(&self, uuid: &str, app_id: i32, version: &str) {
        let _ = self.covers.send(CoverJob {
            uuid: uuid.to_owned(),
            app_id,
            version: version.to_owned(),
            client: self.client(uuid),
        });
    }

    /// Reads `uuid`'s native API on a worker; the answer arrives as `Event::Native`.
    pub fn load_native(&self, uuid: &str) {
        let events = self.events.clone();
        let uuid = uuid.to_owned();
        let client = self.client(&uuid);
        std::thread::Builder::new()
            .name("native".into())
            .spawn(move || {
                let result = (|| -> Result<Box<NativeRead>, String> {
                    let client = client?;
                    let capabilities = client
                        .native_capabilities_with_files()
                        .map_err(|e| e.to_string())?;
                    let library = client
                        .library()
                        .map_err(|e| logf!("native library of {uuid} not read: {e}"))
                        .ok();
                    let update = capabilities
                        .capabilities
                        .features
                        .iter()
                        .any(|f| f == nightjar_core::http::FEATURE_UPDATE)
                        .then(|| client.host_update().ok())
                        .flatten();
                    let pairing_requests = if capabilities.may_approve_pairing() {
                        client
                            .pairing_requests()
                            .map(|r| r.requests)
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let session = client.session().map_err(|e| e.to_string());
                    Ok(Box::new(NativeRead {
                        capabilities,
                        library,
                        session,
                        update,
                        pairing_requests,
                    }))
                })();
                if let Err(e) = &result {
                    logf!("native API of {uuid} not read: {e}");
                }
                send_event(&events, Event::Native { uuid, result });
            })
            .ok();
    }

    /// The engine's view of every PC, for the interface's model.
    pub fn snapshots(&self) -> Vec<HostSnapshot> {
        self.manager.snapshots()
    }

    /// Takes in what another writer saved to `hosts.json` (per-PC settings from the interface).
    pub fn reload(&self) {
        self.manager.reload_from_store();
    }

    pub fn rename(&self, uuid: &str, alias: &str) {
        let alias = alias.trim();
        if let Err(e) = self
            .manager
            .rename_computer(uuid, (!alias.is_empty()).then_some(alias))
        {
            logf!("rename {uuid}: {e}");
        }
        send_event(&self.events, Event::HostsChanged);
    }

    /// Unpairs on the PC where it answers, and forgets its certificate here either way.
    pub fn unpair(&self, uuid: &str) {
        let manager = self.manager.clone();
        let events = self.events.clone();
        let uuid = uuid.to_owned();
        let client = self.client(&uuid);
        std::thread::spawn(move || {
            if let Ok(client) = client
                && let Err(e) = nightjar_core::hosts::pairing::execute_unpair_verified(&client)
            {
                logf!("unpair {uuid}: {e:?}");
            }
            if let Err(e) = manager.forget_certificate(&uuid) {
                logf!("forget certificate {uuid}: {e}");
            }
            manager.poll_host(&uuid, true);
            send_event(&events, Event::HostsChanged);
        });
    }

    /// Closes the running game on the PC, from the PC list (after a disconnect, when the
    /// stream is already gone). Uses the shared quit in [`crate::quit`]: a single `/cancel`
    /// is not enough here, because the host may still be tearing the RTSP session down
    /// and refuse it, or still report the game running (599) while it exits.
    pub fn quit_app(&self, uuid: &str) {
        let events = self.events.clone();
        let uuid = uuid.to_owned();
        let client = self.client(&uuid);
        std::thread::spawn(move || {
            let result = client.and_then(crate::quit::quit_app);
            send_event(&events, Event::Quit { uuid, result });
        });
    }

    pub fn wake(&self, uuid: &str) {
        let Some(s) = self.manager.get_snapshot(uuid) else {
            return;
        };
        let shared = s.entry.shared.clone();
        let events = self.events.clone();
        std::thread::spawn(move || {
            let endpoints = vec![(shared.address.clone(), shared.http_port)];
            let host = nightjar_core::wol::WakeHost {
                mac: shared.mac.as_deref(),
                endpoints: &endpoints,
                wake_macs: &shared.wake_macs,
                wake_broadcasts: &shared.wake_broadcasts,
                own_wake_macs: &shared.own_wake_macs,
                fallback_http_port: DEFAULT_HTTP_PORT,
            };
            let links = nightjar_core::wol::Links {
                broadcasts: local_broadcasts(),
                ..Default::default()
            };
            let result = nightjar_core::wol::plan(&host, &links)
                .and_then(|plan| nightjar_core::wol::send_udp(&plan));
            send_event(&events, Event::Woke { result });
        });
    }

    pub fn shutdown(&self) {
        self.manager.shutdown();
    }
}

/// The same PC can run two hosts on distinct ports. Only skip a sighting when an advertised
/// address and the advertised HTTP port match one of a PC's concrete endpoints.
fn discover_host(
    manager: &HostManager,
    adding: &PendingAdds,
    events: &Sender<Event>,
    addresses: Vec<String>,
    port: u16,
) {
    let Some((first, others)) = addresses.split_first() else {
        return;
    };
    let Some(endpoint) = EndpointSlot::new(first, port) else {
        return;
    };
    if manager.snapshots().iter().any(|host| {
        let slots = host.entry.slots();
        [
            &host.active_endpoint,
            &slots.local,
            &slots.manual,
            &slots.ipv6,
            &slots.remote,
            &slots.pinned,
        ]
        .into_iter()
        .flatten()
        .any(|known| known.port == port && addresses.contains(&known.address))
    }) {
        return;
    }
    add_in_background(manager, adding, events, endpoint, others.to_vec(), false);
}

fn add_in_background(
    manager: &HostManager,
    adding: &PendingAdds,
    events: &Sender<Event>,
    endpoint: EndpointSlot,
    other_addresses: Vec<String>,
    manual: bool,
) {
    match adding
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(endpoint.clone())
    {
        Entry::Occupied(mut pending) => {
            *pending.get_mut() |= manual;
            return;
        }
        Entry::Vacant(pending) => {
            pending.insert(manual);
        }
    }
    let manager = manager.clone();
    let adding = adding.clone();
    let events = events.clone();
    std::thread::spawn(move || {
        let mut entry = HostEntry::default();
        entry.shared.address = endpoint.address.clone();
        entry.shared.http_port = endpoint.port;
        entry.shared.other_addresses = other_addresses;
        entry.shared.manual = manual;
        let added = manager.add_computer_blocking(entry);
        let notify = adding
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&endpoint)
            .unwrap_or(false);
        logf!(
            "add {endpoint}: {}",
            if added.is_some() {
                "found"
            } else {
                "no answer"
            }
        );
        if notify {
            let result = added.map(|s| s.entry.shared.name).ok_or_else(|| {
                format!(
                    "No PC answered at {endpoint}. Check the streaming port in the host's settings."
                )
            });
            send_event(&events, Event::Added { result });
        }
        send_event(&events, Event::HostsChanged);
    });
}

/// One thread fetches covers in the order asked, from the cache in the data folder or the PC. A
/// cover is cached shrunk under its art version, and a PC's placeholder as an empty file.
fn start_cover_worker(events: Sender<Event>) -> Sender<CoverJob> {
    let (tx, rx) = std::sync::mpsc::channel::<CoverJob>();
    let root = crate::paths::data_dir().join("covers");
    let _ = std::thread::Builder::new()
        .name("covers".into())
        .spawn(move || {
            prune_cover_disk_cache(&root, COVER_DISK_BUDGET);
            while let Ok(job) = rx.recv() {
                let dir = root.join(safe_name(&job.uuid));
                let _ = std::fs::create_dir_all(&dir);
                let file = dir.join(format!("{}-{}.png", job.app_id, safe_name(&job.version)));
                enum CoverOutcome {
                    Ready(image::RgbaImage),
                    Missing,
                    Transient,
                }
                let mut wrote_cache = false;
                let cover = match std::fs::read(&file) {
                    Ok(cached) if cached.is_empty() => CoverOutcome::Missing,
                    Ok(cached) => match image::load_from_memory(&cached) {
                        Ok(img) => CoverOutcome::Ready(img.to_rgba8()),
                        Err(_) => {
                            let _ = std::fs::remove_file(&file);
                            CoverOutcome::Transient
                        }
                    },
                    Err(_) => match job.client.as_ref().map(|c| c.box_art(job.app_id)) {
                        Ok(Ok(bytes)) if nightjar_core::http::is_placeholder_box_art(&bytes) => {
                            if std::fs::write(&file, b"").is_ok() {
                                remove_stale_cover_versions(&dir, job.app_id, &file);
                                wrote_cache = true;
                            }
                            CoverOutcome::Missing
                        }
                        Ok(Ok(bytes)) => match thumbnail(&bytes) {
                            Some(thumb) => {
                                let part = file.with_extension("part");
                                match thumb.save_with_format(&part, image::ImageFormat::Png) {
                                    Ok(()) => {
                                        if std::fs::rename(&part, &file).is_ok() {
                                            remove_stale_cover_versions(&dir, job.app_id, &file);
                                            wrote_cache = true;
                                        } else {
                                            let _ = std::fs::remove_file(&part);
                                        }
                                    }
                                    Err(e) => {
                                        let _ = std::fs::remove_file(&part);
                                        logf!("cover {} not cached: {e}", job.app_id);
                                    }
                                }
                                CoverOutcome::Ready(thumb)
                            }
                            None => CoverOutcome::Missing,
                        },
                        Ok(Err(e)) => {
                            logf!("cover {}: {e}", job.app_id);
                            CoverOutcome::Transient
                        }
                        Err(e) => {
                            logf!("cover {}: {e}", job.app_id);
                            CoverOutcome::Transient
                        }
                    },
                };
                if wrote_cache {
                    prune_cover_disk_cache(&root, COVER_DISK_BUDGET);
                }
                let event = match cover {
                    CoverOutcome::Ready(cover) => {
                        let size = [cover.width() as usize, cover.height() as usize];
                        let image = egui::ColorImage::from_rgba_unmultiplied(size, cover.as_raw());
                        // Both the ambient backdrop and the 97-tap Gaussian hero wash are baked here
                        // off the ARM UI thread.
                        let ambient = nightjar_desktop_ui::ambient::bake(&image);
                        let prepared =
                            nightjar_desktop_ui::ambient::PreparedCover::from_cover(&image);
                        Event::Cover {
                            uuid: job.uuid,
                            app_id: job.app_id,
                            version: job.version,
                            image,
                            ambient,
                            prepared,
                        }
                    }
                    CoverOutcome::Missing => Event::CoverMissing {
                        uuid: job.uuid,
                        app_id: job.app_id,
                        version: job.version,
                    },
                    CoverOutcome::Transient => Event::CoverFailed {
                        uuid: job.uuid,
                        app_id: job.app_id,
                        version: job.version,
                    },
                };
                if !send_event(&events, event) {
                    return;
                }
            }
        });
    tx
}

/// Removes stale cached `{app_id}-*.png` files for `app_id` in `dir` other than `keep`.
fn remove_stale_cover_versions(dir: &Path, app_id: i32, keep: &Path) {
    let prefix = format!("{app_id}-");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with(&prefix) && name.ends_with(".png") {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Prunes cached cover files under `root` oldest-mtime-first until total disk usage fits within
/// `budget` bytes.
fn prune_cover_disk_cache(root: &Path, budget: u64) {
    let Ok(hosts) = std::fs::read_dir(root) else {
        return;
    };
    let mut files: Vec<(SystemTime, u64, std::path::PathBuf)> = Vec::new();
    let mut total: u64 = 0;
    let mut collect_file = |path: std::path::PathBuf, meta: std::fs::Metadata| {
        if meta.is_file() {
            let size = meta.len();
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            total = total.saturating_add(size);
            files.push((modified, size, path));
        }
    };
    for entry in hosts.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            if let Ok(inner) = std::fs::read_dir(&path) {
                for item in inner.flatten() {
                    if let Ok(m) = item.metadata() {
                        collect_file(item.path(), m);
                    }
                }
            }
        } else {
            collect_file(path, meta);
        }
    }
    if total <= budget {
        return;
    }
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
    for (_, size, path) in files {
        if total <= budget {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
}

/// A cover from the PC (PNG or JPEG) at a little over the size a tile draws it.
fn thumbnail(bytes: &[u8]) -> Option<image::RgbaImage> {
    Some(
        image::load_from_memory(bytes)
            .ok()?
            .thumbnail(360, 480)
            .to_rgba8(),
    )
}

/// A file name from a PC's id or an art version.
fn safe_name(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn manual_endpoint(text: &str) -> Option<EndpointSlot> {
    let (address, port) = parse_address(text)?;
    let address = if let Ok(ip) = address.parse::<IpAddr>() {
        ip.to_string()
    } else if !address.contains(':') {
        address.to_ascii_lowercase()
    } else {
        address
    };
    EndpointSlot::new(&address, port.unwrap_or(DEFAULT_HTTP_PORT))
}

fn pair_failure_text(kind: PairFailureKind) -> String {
    match kind {
        PairFailureKind::PinWrong
        | PairFailureKind::OneTimePinWrong
        | PairFailureKind::LinkPinWrong => {
            "The PIN did not match. Start pairing again and type the PIN shown on the TV.".into()
        }
        PairFailureKind::AlreadyInProgress => {
            "The PC is pairing with another device. Try again in a moment.".into()
        }
        PairFailureKind::InGame => {
            "The PC is streaming a game. Quit it on the PC, then pair.".into()
        }
        PairFailureKind::Network => "The PC could not be reached while pairing.".into(),
        PairFailureKind::ServerUnverified => "The PC's answer could not be verified.".into(),
        PairFailureKind::Declined | PairFailureKind::Refused => {
            "The PC refused to pair. Allow new devices in the host's settings, then try again."
                .into()
        }
        PairFailureKind::LinkCertMismatch | PairFailureKind::Failed => {
            "Pairing failed. Try again; if it keeps failing, restart the host on the PC.".into()
        }
    }
}

/// Each IPv4 adapter's broadcast address, for Wake-on-LAN.
fn local_broadcasts() -> std::collections::BTreeSet<Ipv4Addr> {
    let mut out = std::collections::BTreeSet::new();
    // SAFETY: getifaddrs fills a list freed with freeifaddrs; each entry is read before that.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut at = list;
        while !at.is_null() {
            let ifa = &*at;
            if !ifa.ifa_addr.is_null()
                && i32::from((*ifa.ifa_addr).sa_family) == libc::AF_INET
                && ifa.ifa_flags & libc::IFF_BROADCAST as u32 != 0
                && ifa.ifa_flags & libc::IFF_LOOPBACK as u32 == 0
            {
                let broad = ifa.ifa_ifu;
                if !broad.is_null() {
                    let sin = &*(broad as *const libc::sockaddr_in);
                    out.insert(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
                }
            }
            at = ifa.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_rubylight_after_sunshine_on_the_same_ip() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc::{self, Receiver, Sender};
        use std::time::Duration;

        fn host(
            name: &'static str,
            uuid: &'static str,
            extra: &'static str,
        ) -> (u16, Receiver<()>, Sender<()>, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let (connected, accepted) = mpsc::channel();
            let (release, respond) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(6);
                let mut socket = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(std::time::Instant::now() < deadline, "no request to {name}");
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => panic!("accept {name}: {e}"),
                    }
                };
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut request = [0; 4096];
                let bytes = socket.read(&mut request).unwrap();
                assert!(request[..bytes].starts_with(b"GET /serverinfo"));
                connected.send(()).unwrap();
                respond.recv_timeout(Duration::from_secs(3)).unwrap();
                let body = format!(
                    r#"<?xml version="1.0"?><root status_code="200"><hostname>{name}</hostname><uniqueid>{uuid}</uniqueid><appversion>7.1.431.-1</appversion><HttpsPort>{port}</HttpsPort><ExternalPort>{port}</ExternalPort><PairStatus>0</PairStatus><state>SUNSHINE_SERVER_FREE</state>{extra}</root>"#
                );
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            });
            (port, accepted, release, worker)
        }

        let dir =
            std::env::temp_dir().join(format!("nightjar-webos-multiseat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let manager = HostManager::open(&dir, None).unwrap();
        manager.set_stun_resolver(Arc::new(|_| None));
        let adding = PendingAdds::default();
        let (events, reports) = mpsc::channel();
        let ip = "127.0.0.1".to_owned();
        let timeout = Duration::from_secs(6);
        let (sun_port, sun_started, sun_release, sun) = host("Sunshine", "sun-seat", "");
        discover_host(&manager, &adding, &events, vec![ip.clone()], sun_port);
        sun_started.recv_timeout(timeout).unwrap();
        sun_release.send(()).unwrap();
        assert!(matches!(
            reports.recv_timeout(timeout),
            Ok(Event::HostsChanged)
        ));
        assert!(manager.get_snapshot("sun-seat").is_some());

        let (ruby_port, ruby_started, ruby_release, ruby) = host(
            "Rubylight",
            "ruby-seat",
            "<RustHostVersion>3.0.0</RustHostVersion>",
        );
        discover_host(&manager, &adding, &events, vec![ip.clone()], ruby_port);
        ruby_started
            .recv_timeout(timeout)
            .expect("Sunshine must not hide Rubylight's port");

        // A manual addition made while the same discovery request runs gets its result too.
        let manual = manual_endpoint(&format!("{ip}:{ruby_port}")).unwrap();
        add_in_background(&manager, &adding, &events, manual, Vec::new(), true);
        ruby_release.send(()).unwrap();
        assert!(
            matches!(reports.recv_timeout(timeout), Ok(Event::Added { result: Ok(name) }) if name == "Rubylight")
        );
        assert!(matches!(
            reports.recv_timeout(timeout),
            Ok(Event::HostsChanged)
        ));

        for (uuid, port) in [("sun-seat", sun_port), ("ruby-seat", ruby_port)] {
            let snapshot = manager.get_snapshot(uuid).unwrap();
            assert_eq!(snapshot.active_endpoint, EndpointSlot::new(&ip, port));
        }
        assert_eq!(manager.snapshots().len(), 2);
        assert!(adding.lock().unwrap().is_empty());
        manager.shutdown();
        sun.join().unwrap();
        ruby.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn manual_endpoint_keeps_the_configured_port() {
        assert_eq!(
            manual_endpoint("192.168.1.20:47985"),
            EndpointSlot::new("192.168.1.20", 47985)
        );
        assert_eq!(
            manual_endpoint("[fd00::1]:47985"),
            EndpointSlot::new("fd00::1", 47985)
        );
        assert_eq!(
            manual_endpoint("pc.local"),
            EndpointSlot::new("pc.local", DEFAULT_HTTP_PORT)
        );
        assert!(manual_endpoint("pc.local:invalid").is_none());
        assert!(manual_endpoint("[fd00::1]:0").is_none());
    }

    #[test]
    fn remove_stale_cover_versions_keeps_current_and_other_apps() {
        let dir = std::env::temp_dir().join(format!(
            "nightjar-webos-stale-covers-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");

        let old_v1 = dir.join("42-v1.png");
        let old_v2 = dir.join("42-v2.png");
        let current = dir.join("42-v3.png");
        let other_app = dir.join("420-v1.png");
        for p in [&old_v1, &old_v2, &current, &other_app] {
            std::fs::write(p, b"png").expect("write cover");
        }

        remove_stale_cover_versions(&dir, 42, &current);

        assert!(!old_v1.exists(), "stale v1 should be removed");
        assert!(!old_v2.exists(), "stale v2 should be removed");
        assert!(current.exists(), "current version must remain");
        assert!(
            other_app.exists(),
            "other app_id with shared prefix must remain"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_cover_disk_cache_evicts_oldest_until_within_budget() {
        let root = std::env::temp_dir().join(format!(
            "nightjar-webos-prune-covers-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let host_a = root.join("host-a");
        let host_b = root.join("host-b");
        std::fs::create_dir_all(&host_a).expect("host a");
        std::fs::create_dir_all(&host_b).expect("host b");

        let f1 = host_a.join("1-v1.png");
        let f2 = host_b.join("2-v1.png");
        let f3 = host_a.join("3-v1.png");
        std::fs::write(&f1, vec![1u8; 40]).expect("write f1");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&f2, vec![2u8; 40]).expect("write f2");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&f3, vec![3u8; 40]).expect("write f3");

        // Total is 120 bytes; budget 80 bytes must evict the oldest file (f1).
        prune_cover_disk_cache(&root, 80);

        assert!(!f1.exists(), "oldest cover should be evicted");
        assert!(f2.exists(), "newer cover f2 should stay");
        assert!(f3.exists(), "newest cover f3 should stay");

        let _ = std::fs::remove_dir_all(&root);
    }
}
