use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use oaat_core::SERVICE_TYPE;
use oaat_core::format::AudioFormat;
use oaat_core::message::EndpointCapabilities;
use tracing::{debug, info, warn};

use crate::config::TargetEndpointConfig;
use crate::sender::{probe_endpoint_capabilities, shared_runtime};

/// Base ALSA virtual card index so we never collide with physical kernel cards (0..23) or CMSP cards (24..31).
pub const VIRTUAL_CARD_BASE: i32 = 100;
pub const MAX_VIRTUAL_CARDS: i32 = 16;

const HEALTH_POLL_INTERVAL: Duration = Duration::from_secs(10);
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(400);
const MDNS_VERIFY_TIMEOUT: Duration = Duration::from_secs(3);
const OFFLINE_FAILURE_THRESHOLD: u8 = 2;

#[derive(Debug, Clone)]
pub struct VirtualOaatCard {
    /// Assigned ALSA card number (100..115). Never changes once assigned.
    pub card_num: i32,
    /// ALSA short card ID (max 15 ASCII alphanumeric/underscore chars, e.g. `OAATR30`).
    pub card_id: String,
    /// Friendly card name (max 31 bytes, e.g. `Gustard R30 (OAAT)`).
    pub card_name: String,
    /// Long description (max 79 bytes).
    pub long_name: String,
    /// OAAT endpoint `IP:port`.
    pub addr: SocketAddr,
    /// Optional stable OAAT endpoint UUID (`id` from mDNS TXT or `HelloAck.endpoint_id`).
    pub endpoint_id: Option<String>,
    /// Optional mDNS service instance fullname (`None` for purely static targets).
    pub mdns_fullname: Option<String>,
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
    local_ips: HashSet<IpAddr>,
    mdns: Option<ServiceDaemon>,
    poll_tick: AtomicU64,
}

static REGISTRY: OnceLock<CardRegistry> = OnceLock::new();

pub fn registry() -> &'static CardRegistry {
    REGISTRY.get_or_init(|| {
        let rt = shared_runtime();
        let local_ips = detect_local_ipv4s();
        let mdns = if rt.driver_config.auto_discover {
            match ServiceDaemon::new() {
                Ok(d) => Some(d),
                Err(e) => {
                    warn!(error = %e, "failed to start OAAT mDNS daemon; using static targets only");
                    None
                }
            }
        } else {
            None
        };
        let reg = CardRegistry {
            cards: RwLock::new(Vec::new()),
            active_streams: Mutex::new(HashMap::new()),
            local_ips,
            mdns,
            poll_tick: AtomicU64::new(0),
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
    /// - `"hw:100"`, `"hw:100,0"`, `"plughw:100,0"`, `"default:CARD=OAATR30"`
    /// - `"hw:CARD=OAATR30"`, `"hw:CARD=OAATR30,DEV=0"`
    pub fn resolve_alsa_name(&self, name: &str) -> Option<VirtualOaatCard> {
        let rest = name
            .strip_prefix("hw:")
            .or_else(|| name.strip_prefix("plughw:"))
            .or_else(|| name.strip_prefix("sysdefault:"))
            .or_else(|| name.strip_prefix("default:"))?;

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
                if (VIRTUAL_CARD_BASE..VIRTUAL_CARD_BASE + MAX_VIRTUAL_CARDS).contains(&num) {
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
            if let Ok(Ok((ep_id, ep_name, caps))) = rt.rt.block_on(async move {
                tokio::time::timeout(
                    Duration::from_millis(400),
                    probe_endpoint_capabilities(&ctrl_cfg, addr),
                )
                .await
            }) {
                self.update_probed_capabilities(addr, Some(&ep_id), &ep_name, &caps);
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
        let mut cards = self.cards.write().unwrap();
        if let Some(c) = cards
            .iter_mut()
            .find(|c| c.mdns_fullname.as_deref() == Some(fullname))
        {
            if c.online {
                info!(card_id = %c.card_id, addr = %c.addr, "OAAT endpoint mDNS removed — hiding virtual card");
            }
            c.online = false;
            c.consecutive_failures = OFFLINE_FAILURE_THRESHOLD;
        }
    }

    pub fn poll_health_once(&self) {
        let tick = self.poll_tick.fetch_add(1, Ordering::Relaxed);
        let snapshot: Vec<(SocketAddr, bool, bool, Option<String>)> = {
            let cards = self.cards.read().unwrap();
            cards
                .iter()
                .map(|c| (c.addr, c.online, c.probed, c.mdns_fullname.clone()))
                .collect()
        };
        let rt = shared_runtime();
        let ctrl_cfg = rt.controller_config.clone();

        for (addr, was_online, was_probed, mdns_fullname) in snapshot {
            if self.is_stream_active(addr) {
                continue;
            }

            // For online & probed mDNS-discovered endpoints, verify liveness via mDNS query
            // instead of opening raw TCP connections to tune-bridge:9740 (which runs single-session
            // inline accept() and logs 4 lines per TCP probe or queues CLOSE_WAIT sockets while busy).
            if let Some(fullname) = mdns_fullname {
                if was_online {
                    if let Some(ref daemon) = self.mdns {
                        let _ = daemon.verify(fullname, MDNS_VERIFY_TIMEOUT);
                    }
                    if !was_probed {
                        let cfg_c = ctrl_cfg.clone();
                        if let Ok(Ok((ep_id, ep_name, caps))) = rt.rt.block_on(async move {
                            tokio::time::timeout(
                                Duration::from_millis(500),
                                probe_endpoint_capabilities(&cfg_c, addr),
                            )
                            .await
                        }) {
                            self.update_probed_capabilities(addr, Some(&ep_id), &ep_name, &caps);
                        }
                    }
                }
                // Offline mDNS cards automatically wake via the continuous `_oaat._tcp.local.` browse stream.
                continue;
            }

            // Static targets (no mDNS fullname): probe when offline/unprobed, or check TCP every 30s (every 3rd tick).
            if !was_online || !was_probed {
                let cfg_c = ctrl_cfg.clone();
                let res = rt.rt.block_on(async move {
                    tokio::time::timeout(
                        Duration::from_millis(500),
                        probe_endpoint_capabilities(&cfg_c, addr),
                    )
                    .await
                });
                if let Ok(Ok((ep_id, ep_name, caps))) = res {
                    self.update_probed_capabilities(addr, Some(&ep_id), &ep_name, &caps);
                } else {
                    self.record_probe_failure(addr);
                }
            } else if tick.is_multiple_of(3) {
                if TcpStream::connect_timeout(&addr, HEALTH_PROBE_TIMEOUT).is_ok() {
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
        {
            let cards = self.cards.read().unwrap();
            if cards.len() as i32 >= MAX_VIRTUAL_CARDS || cards.iter().any(|c| c.addr == t.addr) {
                return;
            }
        }

        let rt = shared_runtime();
        let ctrl_cfg = rt.controller_config.clone();
        let addr = t.addr;
        let probed_res = rt.rt.block_on(async move {
            tokio::time::timeout(
                Duration::from_millis(350),
                probe_endpoint_capabilities(&ctrl_cfg, addr),
            )
            .await
        });

        let mut cards = self.cards.write().unwrap();
        if cards.len() as i32 >= MAX_VIRTUAL_CARDS || cards.iter().any(|c| c.addr == t.addr) {
            return;
        }
        let card_num = VIRTUAL_CARD_BASE + cards.len() as i32;
        let raw_suffix = t.id.as_deref().unwrap_or(&t.name);
        let card_id = make_unique_card_id(&cards, raw_suffix, card_num);
        let card_name = truncate_ascii(&format!("{} (OAAT)", t.name.trim()), 31);
        let long_name = truncate_ascii(&format!("{} via OAAT ({})", t.name.trim(), t.addr), 79);

        let mut card = VirtualOaatCard {
            card_num,
            card_id: card_id.clone(),
            card_name: card_name.clone(),
            long_name,
            addr: t.addr,
            endpoint_id: None,
            mdns_fullname: None,
            pcm_max_rate: 768_000,
            pcm_max_bits: 32,
            dsd_max_rate: None,
            channels_max: 2,
            probed: false,
            online: false,
            consecutive_failures: 0,
        };

        if let Ok(Ok((ep_id, ep_name, caps))) = probed_res {
            card.apply_capabilities(&caps);
            if !ep_id.trim().is_empty() {
                card.endpoint_id = Some(ep_id);
            }
            if !ep_name.trim().is_empty() && t.name.trim().is_empty() {
                card.card_name = truncate_ascii(&format!("{} (OAAT)", ep_name.trim()), 31);
                card.long_name =
                    truncate_ascii(&format!("{} via OAAT ({})", ep_name.trim(), t.addr), 79);
            }
            card.probed = true;
            card.online = true;
        }

        info!(
            card_num,
            %card_id,
            card_name = %card.card_name,
            addr = %t.addr,
            online = card.online,
            "registered static OAAT target"
        );
        cards.push(card);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_discovered(
        &self,
        name: &str,
        addr: SocketAddr,
        endpoint_id: Option<&str>,
        mdns_fullname: Option<&str>,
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

        let clean_ep_id = endpoint_id.map(str::trim).filter(|s| !s.is_empty());
        let clean_fullname = mdns_fullname.map(str::trim).filter(|s| !s.is_empty());

        let mut cards = self.cards.write().unwrap();
        // Match by endpoint UUID, mDNS fullname, or IP:port so DHCP IP renewals update in place
        // and preserve Roon's ALSA `card_id` zone binding.
        if let Some(existing) = cards.iter_mut().find(|c| {
            c.addr == addr
                || (clean_ep_id.is_some() && c.endpoint_id.as_deref() == clean_ep_id)
                || (clean_fullname.is_some() && c.mdns_fullname.as_deref() == clean_fullname)
        }) {
            let ip_changed = existing.addr != addr;
            if ip_changed {
                info!(
                    card_id = %existing.card_id,
                    old_addr = %existing.addr,
                    new_addr = %addr,
                    "OAAT endpoint IP updated in place"
                );
                existing.addr = addr;
            }
            if !existing.online {
                info!(card_id = %existing.card_id, %addr, "OAAT endpoint came back online");
            }
            existing.online = true;
            existing.consecutive_failures = 0;
            if let Some(eid) = clean_ep_id {
                existing.endpoint_id = Some(eid.to_string());
            }
            if let Some(fname) = clean_fullname {
                existing.mdns_fullname = Some(fname.to_string());
            }
            existing.pcm_max_rate = pcm_max_rate.clamp(44_100, 768_000);
            existing.pcm_max_bits = pcm_max_bits.clamp(16, 32);
            existing.dsd_max_rate = dsd_max_rate;
            existing.channels_max = channels_max.clamp(2, 8);
            if !name.trim().is_empty() && (existing.card_name.starts_with("OAAT ") || ip_changed) {
                existing.card_name = truncate_ascii(&format!("{} (OAAT)", name.trim()), 31);
                existing.long_name =
                    truncate_ascii(&format!("{} via OAAT ({addr})", name.trim()), 79);
            }
            return if !existing.probed || ip_changed {
                Some(addr)
            } else {
                None
            };
        }

        if cards.len() as i32 >= MAX_VIRTUAL_CARDS {
            warn!(%addr, "max virtual OAAT cards reached ({MAX_VIRTUAL_CARDS})");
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
            endpoint_id: clean_ep_id.map(str::to_string),
            mdns_fullname: clean_fullname.map(str::to_string),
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
        ep_id: Option<&str>,
        ep_name: &str,
        caps: &EndpointCapabilities,
    ) {
        let mut cards = self.cards.write().unwrap();
        if let Some(card) = cards.iter_mut().find(|c| c.addr == addr) {
            card.apply_capabilities(caps);
            if let Some(id) = ep_id.map(str::trim).filter(|s| !s.is_empty()) {
                card.endpoint_id = Some(id.to_string());
            }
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

    // Background presence monitor: automatically hides offline/powered-off OAAT endpoints
    std::thread::Builder::new()
        .name("oaat-health-monitor".into())
        .spawn(move || loop {
            std::thread::sleep(HEALTH_POLL_INTERVAL);
            registry().poll_health_once();
        })
        .ok();

    let Some(ref daemon) = REGISTRY.get().unwrap().mdns else {
        return;
    };
    let service_type = format!("{SERVICE_TYPE}.local.");
    let Ok(rx) = daemon.browse(&service_type) else {
        warn!("failed to browse {service_type}");
        return;
    };

    let exclude_local = rt.driver_config.exclude_local;
    std::thread::Builder::new()
        .name("oaat-mdns".into())
        .spawn(move || {
            info!("browsing _oaat._tcp.local. for OAAT endpoints");

            while let Ok(ev) = rx.recv() {
                match ev {
                    ServiceEvent::ServiceResolved(info) => {
                        let Some(&ipv4) = info.get_addresses_v4().iter().next() else {
                            continue;
                        };
                        let addr = SocketAddr::new(IpAddr::V4(ipv4), info.get_port());
                        let fullname = info.get_fullname().to_string();
                        let props = info.get_properties();
                        let ep_id = props.get("id").map(|p| p.val_str().to_string());
                        let name = props
                            .get("name")
                            .map(|p| p.val_str().to_string())
                            .unwrap_or_else(|| fullname.clone());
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
                            ep_id.as_deref(),
                            Some(&fullname),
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
                                if let Ok((id, ep_name, caps)) =
                                    probe_endpoint_capabilities(&ctrl_cfg, new_addr).await
                                {
                                    registry().update_probed_capabilities(
                                        new_addr,
                                        Some(&id),
                                        &ep_name,
                                        &caps,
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
