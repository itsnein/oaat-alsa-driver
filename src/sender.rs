use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use oaat_controller::{ClockResponder, ConnectedEndpoint, ControllerConfig, EndpointResponse};
use oaat_core::fec::FecEncoder;
use oaat_core::message::{
    EndpointCapabilities, FEATURE_ENDPOINT_RELEASE, FormatPropose, Message, Play, Stop,
    TrackMetadata,
};
use oaat_core::wire::{AUDIO_HEADER_SIZE, AudioPacketHeader, PacketFlags};
use oaat_core::{ChannelLayout, DEFAULT_CLOCK_PORT};
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

use crate::config::DriverConfig;
use crate::convert::{NegotiatedStreamSpec, samples_to_ns};

pub struct SharedControllerRuntime {
    pub rt: tokio::runtime::Runtime,
    pub controller_config: ControllerConfig,
    pub driver_config: DriverConfig,
}

static RUNTIME: OnceLock<Arc<SharedControllerRuntime>> = OnceLock::new();

pub fn shared_runtime() -> Arc<SharedControllerRuntime> {
    RUNTIME
        .get_or_init(|| {
            let driver_config = DriverConfig::load();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("oaat-drv-rt")
                .enable_all()
                .build()
                .expect("failed to build OAAT driver tokio runtime");

            let clock_port = rt.block_on(async {
                match ClockResponder::spawn(
                    (std::net::Ipv4Addr::UNSPECIFIED, DEFAULT_CLOCK_PORT).into(),
                )
                .await
                {
                    Ok((port, _h)) => port,
                    Err(_) => match ClockResponder::spawn(
                        (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
                    )
                    .await
                    {
                        Ok((port, _h)) => port,
                        Err(e) => {
                            warn!(error = %e, "failed to bind OAAT ClockResponder");
                            0
                        }
                    },
                }
            });

            let controller_config = ControllerConfig {
                controller_id: uuid::Uuid::new_v4().to_string(),
                controller_name: driver_config.controller_name.clone(),
                features: vec![FEATURE_ENDPOINT_RELEASE.to_string()],
                clock_port,
                tls: false,
            };

            info!(
                controller_name = %controller_config.controller_name,
                clock_port,
                fec_group_size = driver_config.fec_group_size,
                play_delay_ms = driver_config.play_delay_ms,
                "OAAT driver runtime initialized"
            );

            Arc::new(SharedControllerRuntime {
                rt,
                controller_config,
                driver_config,
            })
        })
        .clone()
}

/// Probe an OAAT endpoint's capabilities via a short TCP Hello handshake.
pub async fn probe_endpoint_capabilities(
    cfg: &ControllerConfig,
    addr: SocketAddr,
) -> Result<(String, String, EndpointCapabilities), String> {
    let ep = tokio::time::timeout(Duration::from_secs(2), ConnectedEndpoint::connect(cfg, addr))
        .await
        .map_err(|_| format!("connect timeout probing {addr}"))?
        .map_err(|e| format!("connect error probing {addr}: {e}"))?;
    Ok((
        ep.info.endpoint_id.clone(),
        ep.info.endpoint_name.clone(),
        ep.info.capabilities.clone(),
    ))
}

enum WorkerCommand {
    Prepare {
        spec: NegotiatedStreamSpec,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Audio(Vec<u8>),
    Pause(bool),
    Stop {
        drain: bool,
        reply: Option<oneshot::Sender<()>>,
    },
    Shutdown,
}

#[derive(Default)]
pub struct OaatStreamTelemetry {
    pub buffer_frames: AtomicU64,
    pub has_stats: AtomicBool,
    pub underruns: AtomicU64,
    pub packets_lost: AtomicU64,
    pub packets_recovered: AtomicU64,
}

impl OaatStreamTelemetry {
    pub fn reset(&self) {
        self.has_stats.store(false, Ordering::Relaxed);
        self.buffer_frames.store(0, Ordering::Relaxed);
        self.underruns.store(0, Ordering::Relaxed);
    }
}

/// Handle owned by an open ALSA `ioplug` PCM instance to drive one OAAT endpoint.
pub struct OaatStreamHandle {
    tx: SyncSender<WorkerCommand>,
    rt: Arc<SharedControllerRuntime>,
    telemetry: Arc<OaatStreamTelemetry>,
}

impl OaatStreamHandle {
    pub fn spawn(target_addr: SocketAddr, endpoint_name: String) -> Self {
        let rt = shared_runtime();
        let (tx, rx) = mpsc::sync_channel::<WorkerCommand>(512);
        let telemetry = Arc::new(OaatStreamTelemetry::default());
        let rt_clone = rt.clone();
        let tel_clone = telemetry.clone();
        std::thread::Builder::new()
            .name("oaat-stream".into())
            .spawn(move || {
                rt_clone.rt.block_on(stream_worker_loop(
                    rt_clone.clone(),
                    target_addr,
                    endpoint_name,
                    rx,
                    tel_clone,
                ));
            })
            .expect("failed to spawn OAAT stream worker thread");

        Self { tx, rt, telemetry }
    }

    /// Latest receiver buffer fill in seconds reported via OAAT TCP `StreamStats`.
    pub fn telemetry_buffer_seconds(&self, alsa_rate: u32) -> Option<f64> {
        if alsa_rate == 0 || !self.telemetry.has_stats.load(Ordering::Relaxed) {
            return None;
        }
        let frames = self.telemetry.buffer_frames.load(Ordering::Relaxed);
        Some(frames as f64 / alsa_rate as f64)
    }

    pub fn prepare(&self, spec: NegotiatedStreamSpec) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(WorkerCommand::Prepare {
                spec,
                reply: reply_tx,
            })
            .map_err(|_| "OAAT worker channel closed".to_string())?;
        self.rt
            .rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), reply_rx).await })
            .map_err(|_| "timeout waiting for OAAT FormatAccept".to_string())?
            .map_err(|_| "OAAT worker dropped reply".to_string())?
    }

    pub fn push_audio(&self, alsa_bytes: &[u8]) -> Result<(), String> {
        if alsa_bytes.is_empty() {
            return Ok(());
        }
        self.tx
            .send(WorkerCommand::Audio(alsa_bytes.to_vec()))
            .map_err(|_| "OAAT worker channel closed".to_string())
    }

    pub fn pause(&self, paused: bool) {
        let _ = self.tx.try_send(WorkerCommand::Pause(paused));
    }

    pub fn stop(&self, drain: bool) {
        if !drain {
            // Non-blocking fire-and-forget stop so ioplug_stop never blocks Roon's SCHED_FIFO thread
            let _ = self.tx.try_send(WorkerCommand::Stop {
                drain: false,
                reply: None,
            });
            return;
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(WorkerCommand::Stop {
                drain: true,
                reply: Some(reply_tx),
            })
            .is_ok()
        {
            let _ = self
                .rt
                .rt
                .block_on(async { tokio::time::timeout(Duration::from_millis(1500), reply_rx).await });
        }
    }
}

impl Drop for OaatStreamHandle {
    fn drop(&mut self) {
        let _ = self.tx.try_send(WorkerCommand::Shutdown);
    }
}

struct ActiveOaatStream {
    spec: NegotiatedStreamSpec,
    stream_id_str: String,
    stream_id_num: u32,
    sequence: u16,
    sample_offset: u64,
    start_pts_ns: Option<u64>,
    wire_accum: Vec<u8>,
    fec: Option<FecEncoder>,
}

async fn ensure_connected<'a>(
    slot: &'a mut Option<ConnectedEndpoint>,
    cfg: &ControllerConfig,
    addr: SocketAddr,
) -> Result<&'a mut ConnectedEndpoint, String> {
    let needs_reconnect = match slot {
        Some(ep) => !ep.is_reader_alive(),
        None => true,
    };
    if needs_reconnect {
        *slot = None;
        info!(%addr, "connecting to OAAT endpoint");
        let mut ep = ConnectedEndpoint::connect(cfg, addr)
            .await
            .map_err(|e| format!("OAAT connect to {addr} failed: {e}"))?;
        // Quick 3-sample clock sync bootstrap (~60ms instead of 1000ms so Roon starts snappily)
        for seq in 0..3u16 {
            let _ = tokio::time::timeout(Duration::from_millis(150), ep.clock_sync_once(seq)).await;
            if seq < 2 {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }
        *slot = Some(ep);
    }
    Ok(slot.as_mut().unwrap())
}

async fn housekeep_endpoint(
    ep_slot: &mut Option<ConnectedEndpoint>,
    last_clock_ping: &mut std::time::Instant,
    clock_seq: &mut u16,
    telemetry: &OaatStreamTelemetry,
) {
    let Some(ep) = ep_slot.as_mut() else {
        return;
    };
    if !ep.is_reader_alive() {
        return;
    }

    // 1. Drain all pending TCP messages (especially periodic StreamStats) so the controller's
    //    response channel never fills up over multi-hour playback sessions.
    while let Ok(resp) = ep.response_rx.try_recv() {
        match resp {
            EndpointResponse::StreamStats(stats) => {
                let new_u = stats.underruns as u64;
                let prev_u = telemetry.underruns.swap(new_u, Ordering::Relaxed);
                telemetry
                    .buffer_frames
                    .store(stats.buffer_frames as u64, Ordering::Relaxed);
                telemetry
                    .packets_lost
                    .store(stats.packets_lost as u64, Ordering::Relaxed);
                telemetry
                    .packets_recovered
                    .store(stats.packets_recovered as u64, Ordering::Relaxed);
                telemetry.has_stats.store(true, Ordering::Relaxed);
                if new_u > prev_u {
                    warn!(
                        stream_id = %stats.stream_id,
                        underruns = stats.underruns,
                        buffer_frames = stats.buffer_frames,
                        lost = stats.packets_lost,
                        recovered = stats.packets_recovered,
                        "OAAT endpoint reported buffer underrun"
                    );
                }
            }
            _ => {}
        }
    }

    // 2. Keep clock sync refreshed every 2s BOTH during active playback and while idle.
    if last_clock_ping.elapsed() >= Duration::from_secs(2) {
        *last_clock_ping = std::time::Instant::now();
        let _ = tokio::time::timeout(
            Duration::from_millis(40),
            ep.clock_sync_once(*clock_seq),
        )
        .await;
        *clock_seq = clock_seq.wrapping_add(1);
    }
}

async fn stream_worker_loop(
    rt: Arc<SharedControllerRuntime>,
    target_addr: SocketAddr,
    endpoint_name: String,
    rx: Receiver<WorkerCommand>,
    telemetry: Arc<OaatStreamTelemetry>,
) {
    let mut ep_slot: Option<ConnectedEndpoint> = None;
    let mut active: Option<ActiveOaatStream> = None;
    let mut next_stream_num: u32 = 1;
    let mut clock_seq: u16 = 10;
    let mut last_clock_ping = std::time::Instant::now();

    loop {
        housekeep_endpoint(&mut ep_slot, &mut last_clock_ping, &mut clock_seq, &telemetry).await;

        let cmd = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(cmd) => cmd,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        match cmd {
            WorkerCommand::Prepare { spec, reply } => {
                // If already prepared for the exact same format and no audio has been sent yet,
                // avoid redundant teardown when RAATServer calls snd_pcm_prepare twice.
                if let Some(cur) = active.as_ref()
                    && cur.spec == spec
                    && cur.sample_offset == 0
                    && ep_slot.as_ref().is_some_and(|e| e.is_reader_alive())
                {
                    let _ = reply.send(Ok(()));
                    continue;
                }

                telemetry.reset();

                // Cleanly flush & stop any previous stream before negotiating new format
                if let (Some(prev), Some(ep)) = (active.take(), ep_slot.as_mut()) {
                    flush_and_stop_stream(ep, prev, true).await;
                }

                let res = negotiate_and_start(
                    &mut ep_slot,
                    &rt,
                    target_addr,
                    &endpoint_name,
                    spec,
                    &mut next_stream_num,
                )
                .await;

                match res {
                    Ok(new_active) => {
                        active = Some(new_active);
                        let _ = reply.send(Ok(()));
                    }
                    Err(e) => {
                        warn!(%target_addr, error = %e, "OAAT stream prepare failed");
                        let _ = reply.send(Err(e));
                    }
                }
            }
            WorkerCommand::Audio(alsa_bytes) => {
                let (Some(st), Some(ep)) = (active.as_mut(), ep_slot.as_mut()) else {
                    continue;
                };
                st.spec.convert_alsa_to_wire(&alsa_bytes, &mut st.wire_accum);

                let pkt_bytes = st.spec.frames_per_packet() * st.spec.wire_frame_bytes();
                while st.wire_accum.len() >= pkt_bytes {
                    let base_pts = *st.start_pts_ns.get_or_insert_with(|| {
                        oaat_core::time::now_ns() + rt.driver_config.play_delay_ms * 1_000_000
                    });
                    let pts_ns =
                        base_pts + samples_to_ns(st.sample_offset, st.spec.wire_sample_rate);
                    let flags = if st.sample_offset == 0 {
                        PacketFlags::FIRST_PACKET
                    } else {
                        PacketFlags::empty()
                    };

                    let chunk: Vec<u8> = st.wire_accum.drain(..pkt_bytes).collect();
                    let frames = (chunk.len() / st.spec.wire_frame_bytes()) as u64;

                    if let Err(e) = send_udp_audio_packet(
                        ep,
                        st.stream_id_num,
                        st.spec.wire_format,
                        &mut st.sequence,
                        pts_ns,
                        st.sample_offset,
                        &chunk,
                        flags,
                        &mut st.fec,
                    )
                    .await
                    {
                        warn!(error = %e, "OAAT UDP audio send failed");
                    }
                    st.sample_offset += frames;
                }
            }
            WorkerCommand::Pause(paused) => {
                telemetry.has_stats.store(false, Ordering::Relaxed);
                if let (Some(st), Some(ep)) = (active.as_mut(), ep_slot.as_mut()) {
                    let msg = if paused {
                        Message::Pause(oaat_core::message::Pause {
                            stream_id: st.stream_id_str.clone(),
                        })
                    } else {
                        // Re-anchor start_pts_ns so monotonic sample_offset continues smoothly
                        // without rewinding sample_offset to 0 or re-emitting FIRST_PACKET mid-stream.
                        let target_pts =
                            oaat_core::time::now_ns() + rt.driver_config.play_delay_ms * 1_000_000;
                        let elapsed_pts = samples_to_ns(st.sample_offset, st.spec.wire_sample_rate);
                        st.start_pts_ns = Some(target_pts.saturating_sub(elapsed_pts));
                        Message::Play(Play {
                            stream_id: st.stream_id_str.clone(),
                        })
                    };
                    let _ = ep.send_message(&msg).await;
                }
            }
            WorkerCommand::Stop { drain, reply } => {
                telemetry.reset();
                if let (Some(prev), Some(ep)) = (active.take(), ep_slot.as_mut()) {
                    flush_and_stop_stream(ep, prev, drain).await;
                }
                if let Some(r) = reply {
                    let _ = r.send(());
                }
            }
            WorkerCommand::Shutdown => {
                if let (Some(prev), Some(ep)) = (active.take(), ep_slot.as_mut()) {
                    flush_and_stop_stream(ep, prev, false).await;
                }
                break;
            }
        }
    }
}

async fn negotiate_and_start(
    ep_slot: &mut Option<ConnectedEndpoint>,
    rt: &SharedControllerRuntime,
    target_addr: SocketAddr,
    endpoint_name: &str,
    spec: NegotiatedStreamSpec,
    next_stream_num: &mut u32,
) -> Result<ActiveOaatStream, String> {
    let ep = ensure_connected(ep_slot, &rt.controller_config, target_addr).await?;

    // Drain any stale responses from previous streams
    while ep.response_rx.try_recv().is_ok() {}

    let stream_num = *next_stream_num;
    *next_stream_num = next_stream_num.wrapping_add(1).max(1);
    let stream_id_str = format!("roon-oaat-{stream_num}");

    let channel_layout = match spec.channels {
        1 => ChannelLayout::Mono,
        2 => ChannelLayout::Stereo,
        3 => ChannelLayout::TwoPointOne,
        4 => ChannelLayout::Quad,
        6 => ChannelLayout::FivePointOne,
        8 => ChannelLayout::SevenPointOne,
        _ => ChannelLayout::Stereo,
    };

    let propose = Message::FormatPropose(FormatPropose {
        stream_id: stream_id_str.clone(),
        format: spec.wire_format,
        sample_rate: spec.wire_sample_rate,
        channels: spec.channels,
        channel_layout,
        bits_per_sample: spec.bits_per_sample,
        dsd_rate: spec.dsd_rate,
    });

    ep.send_message(&propose)
        .await
        .map_err(|e| format!("failed sending FormatPropose: {e}"))?;

    // Wait for FormatAccept / FormatReject from Tune Bridge
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for FormatAccept".into());
        }
        match tokio::time::timeout(remaining, ep.response_rx.recv()).await {
            Ok(Some(EndpointResponse::FormatAccept(fa))) if fa.stream_id == stream_id_str => {
                debug!(stream_id = %stream_id_str, "OAAT FormatAccept received");
                break;
            }
            Ok(Some(EndpointResponse::FormatReject(fr))) if fr.stream_id == stream_id_str => {
                return Err(format!("endpoint rejected format: {}", fr.reason));
            }
            Ok(Some(EndpointResponse::FormatCounter(fc))) if fc.stream_id == stream_id_str => {
                return Err(format!(
                    "endpoint counter-proposed {}Hz/{}bit instead of {}Hz/{}bit",
                    fc.sample_rate, fc.bits_per_sample, spec.wire_sample_rate, spec.bits_per_sample
                ));
            }
            Ok(Some(_)) => continue,
            Ok(None) => {
                *ep_slot = None;
                return Err("endpoint closed connection during format negotiation".into());
            }
            Err(_) => return Err("timed out waiting for FormatAccept".into()),
        }
    }

    // Ensure unity volume (bit-perfect) on endpoint unless user changes endpoint mixer
    let _ = ep.send_volume(100).await;
    let fmt_desc = match spec.dsd_rate {
        Some(mult) => format!("DSD{mult}"),
        None => format!("PCM {}/{}kHz", spec.bits_per_sample, spec.wire_sample_rate / 1000),
    };
    let _ = ep
        .send_metadata(TrackMetadata {
            title: format!("Roon Stream ({fmt_desc})"),
            artist: rt.controller_config.controller_name.clone(),
            album: endpoint_name.to_string(),
            duration_ms: 0,
            artwork_url: None,
            format: Some(fmt_desc),
        })
        .await;

    ep.send_message(&Message::Play(Play {
        stream_id: stream_id_str.clone(),
    }))
    .await
    .map_err(|e| format!("failed sending Play: {e}"))?;

    let fec = if rt.driver_config.fec_group_size >= 2 {
        Some(FecEncoder::new(rt.driver_config.fec_group_size))
    } else {
        None
    };

    info!(
        endpoint = %endpoint_name,
        %target_addr,
        stream_id = %stream_id_str,
        wire_format = %spec.wire_format,
        rate = spec.wire_sample_rate,
        channels = spec.channels,
        dsd = ?spec.dsd_rate,
        "OAAT stream started"
    );

    Ok(ActiveOaatStream {
        spec,
        stream_id_str,
        stream_id_num: stream_num,
        sequence: 0,
        sample_offset: 0,
        start_pts_ns: None,
        wire_accum: Vec::with_capacity(4096),
        fec,
    })
}

#[allow(clippy::too_many_arguments)]
async fn send_udp_audio_packet(
    ep: &ConnectedEndpoint,
    stream_id: u32,
    format: oaat_core::AudioFormat,
    sequence: &mut u16,
    pts_ns: u64,
    sample_offset: u64,
    payload: &[u8],
    flags: PacketFlags,
    fec: &mut Option<FecEncoder>,
) -> Result<(), String> {
    let (fec_group_size, fec_index) = match fec {
        Some(f) if !flags.contains(PacketFlags::LAST_PACKET) => (f.group_size(), f.next_index()),
        _ => (0, 0),
    };

    let header = AudioPacketHeader {
        version: AudioPacketHeader::CURRENT_VERSION,
        flags,
        format,
        sequence: *sequence,
        stream_id,
        pts_ns,
        sample_offset,
        payload_len: payload.len() as u16,
        fec_group_size,
        fec_index,
        fec_len_xor: 0,
    };
    *sequence = sequence.wrapping_add(1);

    let mut pkt = vec![0u8; AUDIO_HEADER_SIZE + payload.len()];
    let mut hdr_bytes = [0u8; AUDIO_HEADER_SIZE];
    header.encode(&mut hdr_bytes);
    pkt[..AUDIO_HEADER_SIZE].copy_from_slice(&hdr_bytes);
    pkt[AUDIO_HEADER_SIZE..].copy_from_slice(payload);

    ep.audio_socket
        .send_to(&pkt, ep.audio_target)
        .await
        .map_err(|e| e.to_string())?;

    if !flags.contains(PacketFlags::LAST_PACKET)
        && !payload.is_empty()
        && let Some(f) = fec.as_mut()
        && let Some(parity) = f.feed(payload)
    {
        let parity_hdr = AudioPacketHeader {
            version: AudioPacketHeader::CURRENT_VERSION,
            flags: PacketFlags::FEC,
            format,
            sequence: *sequence,
            stream_id,
            pts_ns,
            sample_offset,
            payload_len: parity.payload.len() as u16,
            fec_group_size,
            fec_index: 0,
            fec_len_xor: parity.len_xor,
        };
        *sequence = sequence.wrapping_add(1);

        let mut p_pkt = vec![0u8; AUDIO_HEADER_SIZE + parity.payload.len()];
        let mut p_hdr = [0u8; AUDIO_HEADER_SIZE];
        parity_hdr.encode(&mut p_hdr);
        p_pkt[..AUDIO_HEADER_SIZE].copy_from_slice(&p_hdr);
        p_pkt[AUDIO_HEADER_SIZE..].copy_from_slice(&parity.payload);
        let _ = ep.audio_socket.send_to(&p_pkt, ep.audio_target).await;
    }

    Ok(())
}

async fn flush_and_stop_stream(
    ep: &mut ConnectedEndpoint,
    mut st: ActiveOaatStream,
    drain: bool,
) {
    let wfb = st.spec.wire_frame_bytes();
    if drain && st.wire_accum.len() >= wfb {
        let rem_len = st.wire_accum.len() - (st.wire_accum.len() % wfb);
        let chunk: Vec<u8> = st.wire_accum.drain(..rem_len).collect();
        let frames = (chunk.len() / wfb) as u64;
        let base_pts = st
            .start_pts_ns
            .unwrap_or_else(|| oaat_core::time::now_ns() + 100_000_000);
        let pts_ns = base_pts + samples_to_ns(st.sample_offset, st.spec.wire_sample_rate);
        let flags = if st.sample_offset == 0 {
            PacketFlags::FIRST_PACKET
        } else {
            PacketFlags::empty()
        };
        let _ = send_udp_audio_packet(
            ep,
            st.stream_id_num,
            st.spec.wire_format,
            &mut st.sequence,
            pts_ns,
            st.sample_offset,
            &chunk,
            flags,
            &mut st.fec,
        )
        .await;
        st.sample_offset += frames;
    }

    if st.sample_offset > 0 {
        let base_pts = st.start_pts_ns.unwrap_or_else(oaat_core::time::now_ns);
        let end_pts = base_pts + samples_to_ns(st.sample_offset, st.spec.wire_sample_rate);
        let _ = send_udp_audio_packet(
            ep,
            st.stream_id_num,
            st.spec.wire_format,
            &mut st.sequence,
            end_pts,
            st.sample_offset,
            &[],
            PacketFlags::LAST_PACKET,
            &mut None,
        )
        .await;
    }

    let _ = ep
        .send_message(&Message::Stop(Stop {
            stream_id: st.stream_id_str.clone(),
        }))
        .await;
    info!(stream_id = %st.stream_id_str, samples = st.sample_offset, "OAAT stream stopped");
}
