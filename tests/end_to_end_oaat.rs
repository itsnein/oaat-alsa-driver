use std::net::SocketAddr;
use std::time::Duration;

use asound_module_pcm_oaat::convert::{
    NegotiatedStreamSpec, SND_PCM_FORMAT_DSD_U32_BE, SND_PCM_FORMAT_S24_LE,
};
use asound_module_pcm_oaat::sender::OaatStreamHandle;
use oaat_core::format::AudioFormat;
use oaat_core::message::{EndpointCapabilities, FormatAccept, Message};
use oaat_endpoint::{EndpointConfig, EndpointEvent, EndpointTransport};
use tokio::sync::mpsc;

#[test]
fn end_to_end_pcm24_and_dsd64_bit_perfect() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // Reserve a free local TCP port for the test OAAT endpoint
    let probe_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let control_addr: SocketAddr = probe_listener.local_addr().unwrap();
    drop(probe_listener);

    let (event_tx, mut event_rx) = mpsc::channel::<EndpointEvent>(512);
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<Message>(32);

    let ep_cfg = EndpointConfig {
        endpoint_id: "test-oaat-ep".into(),
        endpoint_name: "OAAT Test Endpoint".into(),
        control_addr,
        audio_addr: "127.0.0.1:0".parse().unwrap(),
        clock_addr: "127.0.0.1:0".parse().unwrap(),
        capabilities: EndpointCapabilities {
            pcm_max_rate: 768_000,
            pcm_max_bits: 32,
            dsd_max_rate: Some(512),
            channels_max: 2,
            formats: vec![
                AudioFormat::PcmS16le,
                AudioFormat::PcmS24le,
                AudioFormat::PcmS32le,
                AudioFormat::DsdU32le,
            ],
            volume: None,
            gapless: true,
            seek: true,
        },
        buffer_size_ms: 1000,
        tls: false,
        defer_format_accept: true,
    };

    rt.spawn(async move {
        let _ = EndpointTransport::run(ep_cfg, event_tx, ctrl_rx).await;
    });

    // Mock endpoint event consumer confirming deferred FormatAccept and collecting audio bytes
    let (collected_tx, mut collected_rx) =
        mpsc::channel::<(AudioFormat, u32, Option<u16>, Vec<u8>)>(8);

    rt.spawn(async move {
        let mut cur_fmt = AudioFormat::PcmS16le;
        let mut cur_rate = 0u32;
        let mut cur_dsd = None;
        let mut audio_buf = Vec::new();

        while let Some(ev) = event_rx.recv().await {
            match ev {
                EndpointEvent::FormatProposed(fp) => {
                    cur_fmt = fp.format;
                    cur_rate = fp.sample_rate;
                    cur_dsd = fp.dsd_rate;
                    audio_buf.clear();
                    let _ = ctrl_tx
                        .send(Message::FormatAccept(FormatAccept {
                            stream_id: fp.stream_id,
                        }))
                        .await;
                }
                EndpointEvent::AudioPacket { payload, .. } => {
                    audio_buf.extend_from_slice(&payload);
                }
                EndpointEvent::Playback(oaat_endpoint::transport::PlaybackCommand::Stop(_)) => {
                    let _ = collected_tx
                        .send((cur_fmt, cur_rate, cur_dsd, std::mem::take(&mut audio_buf)))
                        .await;
                }
                _ => {}
            }
        }
    });

    std::thread::sleep(Duration::from_millis(80));

    let handle = OaatStreamHandle::spawn(control_addr, "OAAT Test Endpoint".into());

    // 1. Stream 96kHz / 24-bit (ALSA S24_LE 4-byte -> OAAT PcmS24le 3-byte)
    let spec_pcm = NegotiatedStreamSpec::from_alsa(SND_PCM_FORMAT_S24_LE, 96_000, 2).unwrap();
    handle.prepare(spec_pcm).expect("PCM24 prepare should succeed");

    let mut alsa_pcm = Vec::with_capacity(500 * 8);
    let mut expected_wire_pcm = Vec::with_capacity(500 * 6);
    for i in 0..500u32 {
        let l = [
            (i & 0xFF) as u8,
            ((i >> 4) & 0xFF) as u8,
            0x5A,
            0x00,
        ];
        let r = [0x11, 0x22, (i & 0x7F) as u8, 0x00];
        alsa_pcm.extend_from_slice(&l);
        alsa_pcm.extend_from_slice(&r);
        expected_wire_pcm.extend_from_slice(&l[..3]);
        expected_wire_pcm.extend_from_slice(&r[..3]);
    }
    handle.push_audio(&alsa_pcm).unwrap();
    handle.stop(true);

    let (got_fmt, got_rate, got_dsd, got_bytes) = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), collected_rx.recv()).await })
        .expect("timeout waiting for PCM stream")
        .expect("channel closed");
    assert_eq!(got_fmt, AudioFormat::PcmS24le);
    assert_eq!(got_rate, 96_000);
    assert_eq!(got_dsd, None);
    assert_eq!(got_bytes, expected_wire_pcm);

    // 2. Reformat on the same persistent connection to Native DSD64 (DSD_U32_BE @ 88200 Hz)
    let spec_dsd = NegotiatedStreamSpec::from_alsa(SND_PCM_FORMAT_DSD_U32_BE, 88_200, 2).unwrap();
    handle.prepare(spec_dsd).expect("DSD64 prepare should succeed");

    let mut alsa_dsd = Vec::with_capacity(400 * 8);
    let mut expected_wire_dsd = Vec::with_capacity(400 * 8);
    for i in 0..400u32 {
        let b = (i & 0xFF) as u8;
        let word_be = [0x69, b, 0x96, b.wrapping_add(1)];
        alsa_dsd.extend_from_slice(&word_be);
        alsa_dsd.extend_from_slice(&word_be);
        let word_le = [word_be[3], word_be[2], word_be[1], word_be[0]];
        expected_wire_dsd.extend_from_slice(&word_le);
        expected_wire_dsd.extend_from_slice(&word_le);
    }
    handle.push_audio(&alsa_dsd).unwrap();
    handle.stop(true);

    let (got_fmt2, got_rate2, got_dsd2, got_bytes2) = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), collected_rx.recv()).await })
        .expect("timeout waiting for DSD stream")
        .expect("channel closed");
    assert_eq!(got_fmt2, AudioFormat::DsdU32le);
    assert_eq!(got_rate2, 88_200);
    assert_eq!(got_dsd2, Some(64));
    assert_eq!(got_bytes2, expected_wire_dsd);
}

#[test]
fn hw_volume_preserved_and_endpoint_release_aborts_stream() {
    use oaat_core::message::{EndpointRelease, ReleaseReason, VolumeCapability, VolumeType};
    use oaat_endpoint::transport::VolumeCommand;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let probe_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let control_addr: SocketAddr = probe_listener.local_addr().unwrap();
    drop(probe_listener);

    let (event_tx, mut event_rx) = mpsc::channel::<EndpointEvent>(512);
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<Message>(32);

    let ep_cfg = EndpointConfig {
        endpoint_id: "test-oaat-hwvol".into(),
        endpoint_name: "OAAT HW Volume DAC".into(),
        control_addr,
        audio_addr: "127.0.0.1:0".parse().unwrap(),
        clock_addr: "127.0.0.1:0".parse().unwrap(),
        capabilities: EndpointCapabilities {
            pcm_max_rate: 192_000,
            pcm_max_bits: 32,
            dsd_max_rate: None,
            channels_max: 2,
            formats: vec![AudioFormat::PcmS24le],
            volume: Some(VolumeCapability {
                vol_type: VolumeType::Hw,
                range: [0, 100],
                step: 1,
            }),
            gapless: true,
            seek: true,
        },
        buffer_size_ms: 1000,
        tls: false,
        defer_format_accept: true,
    };

    rt.spawn(async move {
        let _ = EndpointTransport::run(ep_cfg, event_tx, ctrl_rx).await;
    });

    let saw_volume_set = Arc::new(AtomicBool::new(false));
    let saw_vol_bg = saw_volume_set.clone();
    let ctrl_tx_release = ctrl_tx.clone();

    rt.spawn(async move {
        while let Some(ev) = event_rx.recv().await {
            match ev {
                EndpointEvent::FormatProposed(fp) => {
                    let _ = ctrl_tx
                        .send(Message::FormatAccept(FormatAccept {
                            stream_id: fp.stream_id,
                        }))
                        .await;
                }
                EndpointEvent::Volume(VolumeCommand::Set(_)) => {
                    saw_vol_bg.store(true, Ordering::SeqCst);
                }
                _ => {}
            }
        }
    });

    std::thread::sleep(Duration::from_millis(80));

    let handle = OaatStreamHandle::spawn(control_addr, "OAAT HW Volume DAC".into());
    let spec = NegotiatedStreamSpec::from_alsa(SND_PCM_FORMAT_S24_LE, 96_000, 2).unwrap();
    handle.prepare(spec).expect("prepare should succeed");
    handle.push_audio(&[0u8; 64]).expect("initial push should succeed");
    handle.drain_tail();

    assert!(
        !saw_volume_set.load(Ordering::SeqCst),
        "must NEVER force VolumeSet(100) on a VolumeType::Hw hardware DAC mixer"
    );
    assert!(!handle.is_aborted());

    // Simulate endpoint giving up DAC to a local input (RFC §7.3.1 EndpointRelease)
    rt.block_on(async {
        ctrl_tx_release
            .send(Message::EndpointRelease(EndpointRelease {
                stream_id: "roon-oaat-1".into(),
                reason: ReleaseReason::LocalSource,
            }))
            .await
            .unwrap();
    });

    for _ in 0..40 {
        let _ = handle.push_audio(&[0u8; 64]);
        if handle.is_aborted() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        handle.is_aborted(),
        "EndpointRelease must mark stream handle as aborted so ALSA returns -EIO"
    );
    assert!(handle.push_audio(&[0u8; 64]).is_err());
}
