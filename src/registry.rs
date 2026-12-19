use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::Duration;

use mdns_sd::ServiceEvent;
use oaat_controller::ControllerDiscovery;
use oaat_core::format::AudioFormat;
use oaat_core::message::EndpointCapabilities;
use tracing::{debug, info, warn};

use crate::config::TargetEndpointConfig;
use crate::sender::{probe_endpoint_capabilities, shared_runtime};

/// Base ALSA virtual card index so we never collide with physical kernel cards (0..99).
pub const VIRTUAL_CARD_BASE: i32 = 100;

const HEALTH_POLL_INTERVAL: Duration = Duration::from_secs(5);
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(350);
const OFFLINE_FAILURE_THRESHOLD: u8 = 2;

#[derive(Debug, Clone)]
pub struct VirtualOaatCard {
    /// Assigned ALSA card number (100, 101, ...). Never changes once assigned.
    pub card_num: i32,
    /// ALSA short card ID (max 15 ASCII alphanumeric/underscore chars, e.g. `OAATR30`).
    pub card_id: String,
    /// Friendly card name (max 31 bytes, e.g. `Gustard R30 (OAAT)`).
    pub card_name: String,
    /// Long description (max 79 bytes).
    pub long_name: String,
    /// OAAT endpoint `IP:port`.
    pub addr: SocketAddr,
    /// Cached capabilities from mDNS TXT or TCP `HelloAck`.
    pub pcm_max_rate: u32,
    pub pcm_max_bits: u8,
    pub dsd_max_rate: Option<u16>,
    pub channels_max: u8,
    /// True once TCP HelloAck capabilities have been probed at least once.
    pub probed: bool,
    /// True if online/reachable right now (offline cards stay hidden from Roon while preserving card_id).
    pub online: bool,
    /// Consecutive failed idle reachability probes.
    pub consecutive_failures: u8,
}

impl VirtualOaatCard {
    pub fn apply_capabilities(&mut self, caps: &EndpointCapabilities) {
        self.pcm_max_rate = caps.pcm_max_rate.clamp(44_100, 768_000);
        self.pcm_max_bits = caps.pcm_max_bits.clamp(16, 32);
        self.dsd_max_rate = if caps.formats.iter().any(|f| f.is_dsd()) {
            caps.dsd_max_rate
        } else {
            None
        };
        self.channels_max = caps.channels_max.clamp(2, 8);
    }
}

pub struct CardRegistry {
    cards: RwLock<Vec<VirtualOaatCard>>,
    active_streams: Mutex<HashMap<SocketAddr, usize>>,
    mdns_fullname_to_addr: Mutex<HashMap<String, SocketAddr>>,
    local_ips: HashSet<IpAddr>,
}

static REGISTRY: OnceLock<CardRegistry> = OnceLock::new();

pub fn registry() -> &'static CardRegistry {
    REGISTRY.get_or_init(|| {
        let rt = shared_runtime();
        let local_ips = detect_local_ipv4s();
        let reg = CardRegistry {
            cards: RwLock::new(Vec::new()),
            active_streams: Mutex::new(HashMap::new()),
            mdns_fullname_to_addr: Mutex::new(HashMap::new()),
            local_ips,
        };

        // 1. Register any statically configured targets (only marked online if reachable!)
        for t in &rt.driver_config.targets {
            reg.upsert_static(t);
        }

        reg
    });
    static THREADS_STARTED: OnceLock<()> = OnceLock::new();
    THREADS_STARTED.get_or_init(|| {
        spawn_discovery_threads();
    });
    REGISTRY.get().unwrap()
}

impl CardRegistry {
    pub fn list_online_cards(&self) -> Vec<VirtualOaatCard> {
        self.cards
            .read()
            .unwrap()
            .iter()
            .filter(|c| c.online)
            .cloned()
            .collect()
    }

    pub fn find_by_card_num(&self, card_num: i32) -> Option<VirtualOaatCard> {
        self.cards
            .read()
            .unwrap()
            .iter()
            .find(|c| c.card_num == card_num && c.online)
            .cloned()
    }

    pub fn find_by_card_id(&self, card_id: &str) -> Option<VirtualOaatCard> {
        self.cards
            .read()
            .unwrap()
            .iter()
            .find(|c| c.card_id.eq_ignore_ascii_case(card_id) && c.online)
            .cloned()
    }

    pub fn first_card(&self) -> Option<VirtualOaatCard> {
        self.cards
            .read()
            .unwrap()
            .iter()
            .find(|c| c.online)
            .cloned()
    }

    /// Parse ALSA control or PCM name if it targets one of our virtual OAAT cards:
    /// - `"hw:100"`, `"hw:100,0"`, `"plughw:100,0"`
    /// - `"hw:CARD=OAATR30"`, `"hw:CARD=OAATR30,DEV=0"`
    pub fn resolve_alsa_name(&self, name: &str) -> Option<VirtualOaatCard> {
        let rest = name
            .strip_prefix("hw:")
            .or_else(|| name.strip_prefix("plughw:"))
            .or_else(|| name.strip_prefix("sysdefault:"))?;

        let found = if let Some(after_card) = rest.strip_prefix("CARD=") {
            let card_key = after_card.split(',').next()?.trim();
            if let Ok(num) = card_key.parse::<i32>() {
                self.find_by_card_num(num)
            } else {
                self.find_by_card_id(card_key)
            }
        } else {
            let first_seg = rest.split(',').next()?.trim();
            if let Ok(num) = first_seg.parse::<i32>() {
                if num >= VIRTUAL_CARD_BASE {
                    self.find_by_card_num(num)
                } else {
                    None
                }
            } else {
                self.find_by_card_id(first_seg)
            }
        }?;

        if !found.probed {
            let addr = found.addr;
            let rt = shared_runtime();
            let ctrl_cfg = rt.controller_config.clone();
            if let Ok(Ok((_id, ep_name, caps))) = rt.rt.block_on(async move {
                tokio::time::timeout(
                    Duration::from_millis(400),
                    probe_endpoint_capabilities(&ctrl_cfg, addr),
                )
                .await
            }) {
                self.update_probed_capabilities(addr, &ep_name, &caps);
                return self.find_by_card_num(found.card_num).or(Some(found));
            }
        }

        Some(found)
    }

    pub fn mark_stream_active(&self, addr: SocketAddr) {
        let mut active = self.active_streams.lock().unwrap();
        *active.entry(addr).or_insert(0) += 1;
    }

    pub fn mark_stream_inactive(&self, addr: SocketAddr) {
        let mut active = self.active_streams.lock().unwrap();
        if let Some(count) = active.get_mut(&addr) {
            if *count <= 1 {
                active.remove(&addr);
            } else {
                *count -= 1;
            }
        }
    }

    fn is_stream_active(&self, addr: SocketAddr) -> bool {
        self.active_streams
            .lock()
            .unwrap()
            .get(&addr)
            .copied()
            .unwrap_or(0)
            > 0
    }

    pub fn mark_offline_by_fullname(&self, fullname: &str) {
        if let Some(addr) = self.mdns_fullname_to_addr.lock().unwrap().remove(fullname) {
            let mut cards = self.cards.write().unwrap();
            if let Some(c) = cards.iter_mut().find(|c| c.addr == addr) {
                info!(card_id = %c.card_id, %addr, "OAAT endpoint mDNS goodbye — hiding virtual card");
                c.online = false;
                c.consecutive_failures = OFFLINE_FAILURE_THRESHOLD;
            }
        }
    }

    pub fn poll_health_once(&self) {
        let snapshot: Vec<(SocketAddr, bool, bool)> = {
            let cards = self.cards.read().unwrap();
            cards.iter().map(|c| (c.addr, c.online, c.probed)).collect()
        };
        let rt = shared_runtime();
        let ctrl_cfg = rt.controller_config.clone();

        for (addr, was_online, was_probed) in snapshot {
            if self.is_stream_active(addr) {
                continue;
            }
            if !was_online || !was_probed {
                let cfg_c = ctrl_cfg.clone();
                let res = rt.rt.block_on(async move {
                    tokio::time::timeout(
                        Duration::from_millis(500),
                        probe_endpoint_capabilities(&cfg_c, addr),
                    )
                    .await
                });
                if let Ok(Ok((_id, ep_name, caps))) = res {
                    self.update_probed_capabilities(addr, &ep_name, &caps);
                } else {
                    self.record_probe_failure(addr);
                }
            } else if TcpStream::connect_timeout(&addr, HEALTH_PROBE_TIMEOUT).is_ok() {
                let mut cards = self.cards.write().unwrap();
                if let Some(c) = cards.iter_mut().find(|c| c.addr == addr) {
                    c.consecutive_failures = 0;
                    c.online = true;
                }
            } else {
                self.record_probe_failure(addr);
            }
        }
    }

    fn record_probe_failure(&self, addr: SocketAddr) {
        let mut cards = self.cards.write().unwrap();
        if let Some(c) = cards.iter_mut().find(|c| c.addr == addr) {
            c.consecutive_failures = c.consecutive_failures.saturating_add(1);
            if c.online && c.consecutive_failures >= OFFLINE_FAILURE_THRESHOLD {
                info!(
                    card_id = %c.card_id,
                    %addr,
                    failures = c.consecutive_failures,
                    "OAAT endpoint unreachable — hiding virtual ALSA card until it returns"
                );
                c.online = false;
            }
        }
    }

    fn upsert_static(&self, t: &TargetEndpointConfig) {
        let mut cards = self.cards.write().unwrap();
        if cards.iter().any(|c| c.addr == t.addr) {
            return;
        }
        let card_num = VIRTUAL_CARD_BASE + cards.len() as i32;
        let raw_suffix = t.id.as_deref().unwrap_or(&t.name);
        let card_id = make_unique_card_id(&cards, raw_suffix, card_num);
        let card_name = truncate_ascii(&format!("{} (OAAT)", t.name.trim()), 31);
        let long_name = truncate_ascii(&format!("{} via OAAT ({})", t.name.trim(), t.addr), 79);

        let reachable = TcpStream::connect_timeout(&t.addr, Duration::from_millis(300)).is_ok();
        info!(card_num, %card_id, %card_name, addr = %t.addr, reachable, "registered static OAAT target");
        cards.push(VirtualOaatCard {
            card_num,
            card_id,
            card_name,
            long_name,
            addr: t.addr,
            pcm_max_rate: 768_000,
            pcm_max_bits: 32,
            dsd_max_rate: None,
            channels_max: 2,
            probed: false,
            online: reachable,
            consecutive_failures: 0,
        });
    }

    pub fn upsert_discovered(
        &self,
        name: &str,
        addr: SocketAddr,
        pcm_max_rate: u32,
        pcm_max_bits: u8,
        dsd_max_rate: Option<u16>,
        channels_max: u8,
        exclude_local: bool,
    ) -> Option<SocketAddr> {
        if exclude_local && self.local_ips.contains(&addr.ip()) {
            debug!(%addr, name, "ignoring local OAAT endpoint on same host");
            return None;
        }

        let mut cards = self.cards.write().unwrap();
        if let Some(existing) = cards.iter_mut().find(|c| c.addr == addr) {
            if !existing.online {
                info!(card_id = %existing.card_id, %addr, "OAAT endpoint came back online");
            }
            existing.online = true;
            existing.consecutive_failures = 0;
            existing.pcm_max_rate = pcm_max_rate.clamp(44_100, 768_000);
            existing.pcm_max_bits = pcm_max_bits.clamp(16, 32);
            existing.dsd_max_rate = dsd_max_rate;
            existing.channels_max = channels_max.clamp(2, 8);
            if !name.trim().is_empty() && existing.card_name.starts_with("OAAT ") {
                existing.card_name = truncate_ascii(&format!("{} (OAAT)", name.trim()), 31);
                existing.long_name = truncate_ascii(&format!("{} via OAAT ({addr})", name.trim()), 79);
            }
            return None;
        }

        let card_num = VIRTUAL_CARD_BASE + cards.len() as i32;
        let card_id = make_unique_card_id(&cards, name, card_num);
        let clean_name = if name.trim().is_empty() {
            format!("Endpoint {}", addr.ip())
        } else {
            name.trim().to_string()
        };
        let card_name = truncate_ascii(&format!("{clean_name} (OAAT)"), 31);
        let long_name = truncate_ascii(&format!("{clean_name} via OAAT ({addr})"), 79);

        info!(
            card_num,
            %card_id,
            %card_name,
            %addr,
            pcm_max_rate,
            dsd = ?dsd_max_rate,
            "discovered OAAT virtual ALSA card"
        );
        cards.push(VirtualOaatCard {
            card_num,
            card_id,
            card_name,
            long_name,
            addr,
            pcm_max_rate: pcm_max_rate.clamp(44_100, 768_000),
            pcm_max_bits: pcm_max_bits.clamp(16, 32),
            dsd_max_rate,
            channels_max: channels_max.clamp(2, 8),
            probed: false,
            online: true,
            consecutive_failures: 0,
        });
        Some(addr)
    }

    pub fn update_probed_capabilities(
        &self,
        addr: SocketAddr,
        ep_name: &str,
        caps: &EndpointCapabilities,
    ) {
        let mut cards = self.cards.write().unwrap();
        if let Some(card) = cards.iter_mut().find(|c| c.addr == addr) {
            card.apply_capabilities(caps);
            card.probed = true;
            card.online = true;
            card.consecutive_failures = 0;
            if !ep_name.trim().is_empty() {
                card.card_name = truncate_ascii(&format!("{} (OAAT)", ep_name.trim()), 31);
                card.long_name =
                    truncate_ascii(&format!("{} via OAAT ({addr})", ep_name.trim()), 79);
            }
            info!(
                card_num = card.card_num,
                card_id = %card.card_id,
                card_name = %card.card_name,
                pcm_max_rate = card.pcm_max_rate,
                pcm_max_bits = card.pcm_max_bits,
                dsd_max = ?card.dsd_max_rate,
                "probed OAAT endpoint capabilities"
            );
        }
    }
}

fn spawn_discovery_threads() {
    let rt = shared_runtime();

    // Probe any static targets right away on the tokio runtime
    let static_targets: Vec<SocketAddr> = rt.driver_config.targets.iter().map(|t| t.addr).collect();
    for addr in static_targets {
        let rt_c = rt.clone();
        rt.rt.spawn(async move {
            if let Ok((_id, ep_name, caps)) =
                probe_endpoint_capabilities(&rt_c.controller_config, addr).await
            {
                registry().update_probed_capabilities(addr, &ep_name, &caps);
            }
        });
    }

    // Background presence monitor: automatically hides offline/powered-off OAAT endpoints
    std::thread::Builder::new()
        .name("oaat-health-monitor".into())
        .spawn(move || loop {
            std::thread::sleep(HEALTH_POLL_INTERVAL);
            registry().poll_health_once();
        })
        .ok();

    if !rt.driver_config.auto_discover {
        return;
    }

    let exclude_local = rt.driver_config.exclude_local;
    std::thread::Builder::new()
        .name("oaat-mdns".into())
        .spawn(move || {
            let Ok(disc) = ControllerDiscovery::new() else {
                warn!("failed to start OAAT mDNS discovery daemon");
                return;
            };
            let Ok(rx) = disc.browse() else {
                warn!("failed to browse _oaat._tcp.local.");
                return;
            };
            info!("browsing _oaat._tcp.local. for OAAT endpoints");

            while let Ok(ev) = rx.recv() {
                match ev {
                    ServiceEvent::ServiceResolved(info) => {
                        let Some(&ipv4) = info.get_addresses_v4().iter().next() else {
                            continue;
                        };
                        let addr = SocketAddr::new(IpAddr::V4(ipv4), info.get_port());
                        let fullname = info.get_fullname().to_string();
                        registry()
                            .mdns_fullname_to_addr
                            .lock()
                            .unwrap()
                            .insert(fullname, addr);
                        let props = info.get_properties();
                        let name = props
                            .get("name")
                            .map(|p| p.val_str().to_string())
                            .unwrap_or_else(|| info.get_fullname().to_string());
                        let ch_max = props
                            .get("ch")
                            .and_then(|p| p.val_str().parse::<u8>().ok())
                            .unwrap_or(2);
                        let parsed_caps = props.get("caps").and_then(|p| {
                            oaat_core::capability::Capabilities::parse(p.val_str()).ok()
                        });

                        let pcm_rate = parsed_caps
                            .as_ref()
                            .map(|c| c.pcm_max_rate_khz * 1000)
                            .unwrap_or(768_000);
                        let pcm_bits = parsed_caps
                            .as_ref()
                            .map(|c| c.pcm_max_bits)
                            .unwrap_or(32);
                        let dsd_max = parsed_caps.as_ref().and_then(|c| c.dsd_max_multiplier);

                        if let Some(new_addr) = registry().upsert_discovered(
                            &name,
                            addr,
                            pcm_rate,
                            pcm_bits,
                            dsd_max,
                            ch_max,
                            exclude_local,
                        ) {
                            let rt_c = shared_runtime();
                            let ctrl_cfg = rt_c.controller_config.clone();
                            rt_c.rt.spawn(async move {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                if let Ok((_id, ep_name, caps)) =
                                    probe_endpoint_capabilities(&ctrl_cfg, new_addr).await
                                {
                                    registry().update_probed_capabilities(
                                        new_addr, &ep_name, &caps,
                                    );
                                }
                            });
                        }
                    }
                    ServiceEvent::ServiceRemoved(_ty, fullname) => {
                        registry().mark_offline_by_fullname(&fullname);
                    }
                    _ => {}
                }
            }
        })
        .ok();
}

fn make_unique_card_id(existing: &[VirtualOaatCard], raw: &str, card_num: i32) -> String {
    let mut slug: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .take(9)
        .collect();
    if slug.is_empty() {
        slug = format!("EP{}", card_num - VIRTUAL_CARD_BASE);
    }
    let base = format!("OAAT{slug}");
    let mut candidate = truncate_ascii(&base, 15);
    let mut n = 2u32;
    while existing
        .iter()
        .any(|c| c.card_id.eq_ignore_ascii_case(&candidate))
    {
        let suffix = n.to_string();
        let prefix = truncate_ascii(&base, 15usize.saturating_sub(suffix.len()));
        candidate = format!("{prefix}{suffix}");
        n += 1;
    }
    candidate
}

fn truncate_ascii(s: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_bytes));
    for ch in s.chars() {
        let ascii = if ch.is_ascii() && !ch.is_ascii_control() {
            ch
        } else {
            ' '
        };
        if out.len() + 1 > max_bytes {
            break;
        }
        out.push(ascii);
    }
    out.trim().to_string()
}

fn detect_local_ipv4s() -> HashSet<IpAddr> {
    let mut set = HashSet::new();
    set.insert(IpAddr::from([127, 0, 0, 1]));

    #[cfg(unix)]
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = &*cur;
                if !ifa.ifa_addr.is_null() && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let octets = sin.sin_addr.s_addr.to_ne_bytes();
                    set.insert(IpAddr::from(octets));
                }
                cur = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
        }
    }
    set
}

#[allow(dead_code)]
pub fn default_pcm_only_capabilities() -> EndpointCapabilities {
    EndpointCapabilities {
        pcm_max_rate: 768_000,
        pcm_max_bits: 32,
        dsd_max_rate: None,
        channels_max: 2,
        formats: vec![
            AudioFormat::PcmS16le,
            AudioFormat::PcmS24le,
            AudioFormat::PcmS32le,
        ],
        volume: None,
        gapless: true,
        seek: true,
    }
}
