use std::net::SocketAddr;

use oaat_core::format::AudioFormat;
use oaat_core::message::{EndpointCapabilities, FormatAccept, Message};
use oaat_endpoint::{EndpointConfig, EndpointEvent, EndpointTransport};
use tokio::sync::mpsc;

#[tokio::main]
async fn main() {
    let addr: SocketAddr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:19740".into())
        .parse()
        .expect("valid SocketAddr");

    let (event_tx, mut event_rx) = mpsc::channel::<EndpointEvent>(512);
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<Message>(32);

    let ep_cfg = EndpointConfig {
        endpoint_id: "mock-oaat-endpoint".into(),
        endpoint_name: "Mock OAAT DAC".into(),
        control_addr: addr,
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

    tokio::spawn(async move {
        let _ = EndpointTransport::run(ep_cfg, event_tx, ctrl_rx).await;
    });

    println!("[mock-ep] Listening on {addr}");
    let mut total_bytes = 0usize;
    while let Some(ev) = event_rx.recv().await {
        match ev {
            EndpointEvent::FormatProposed(fp) => {
                total_bytes = 0;
                println!(
                    "[mock-ep] FormatProposed: {} {}Hz {}ch {}bit dsd={:?}",
                    fp.format, fp.sample_rate, fp.channels, fp.bits_per_sample, fp.dsd_rate
                );
                let _ = ctrl_tx
                    .send(Message::FormatAccept(FormatAccept {
                        stream_id: fp.stream_id,
                    }))
                    .await;
            }
            EndpointEvent::AudioPacket { payload, .. } => {
                total_bytes += payload.len();
            }
            EndpointEvent::Playback(cmd) => {
                println!("[mock-ep] Playback({cmd:?}) total_wire_bytes={total_bytes}");
            }
            _ => {}
        }
    }
}
