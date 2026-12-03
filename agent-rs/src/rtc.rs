// WebRTC transport for one viewer (str0m, sans-IO): the scrcpy H.264 stream is packetized straight
// into RTP (no re-encode) on a send-only video track, and input arrives on a DataChannel. The
// viewer's WebSocket carries the signaling (offer/answer/candidates).
//
// We gather a host and a server-reflexive candidate ourselves (one STUN binding request). The
// browser has TURN, so when no direct path exists it reaches us through its relay candidate.
use anyhow::{anyhow, Context, Result};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use str0m::bwe::BweKind;
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::channel::ChannelId;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub enum RtcCmd {
    Answer(String),
    Candidate(String),
    /// Annex B access unit and its scrcpy PTS in microseconds.
    Frame(Arc<[u8]>, u64),
    /// Video bit rate now being encoded (bps): packets are paced a bit above it.
    Bitrate(u64),
}

/// Packets may leave at most this much faster than the video bit rate.
const PACE_FACTOR: f64 = 1.5;
/// Never pace slower than this (bps), so key frames still clear quickly at low bit rates.
const PACE_MIN_BPS: u64 = 8_000_000;
/// Bytes that may go out back to back before pacing kicks in (a few packets).
const PACE_BURST: f64 = 6_000.0;

fn pace_rate(bitrate: u64) -> u64 {
    ((bitrate as f64 * PACE_FACTOR) as u64).max(PACE_MIN_BPS)
}

/// Sends packets on its own thread, spread out at `rate` bps. Without this a key frame (100+
/// packets) leaves at line rate, and TURN relays / routers on the way drop much of the burst
/// (measured: 60+ packets lost per key frame at 2 Mbit/s average), which freezes desktop Chrome
/// until the next key frame. std's sleep is high resolution on Windows, tokio's timer is not.
fn spawn_pacer(socket: std::net::UdpSocket, rate: Arc<AtomicU64>) -> std::sync::mpsc::Sender<(Vec<u8>, SocketAddr)> {
    let (tx, rx) = std::sync::mpsc::channel::<(Vec<u8>, SocketAddr)>();
    std::thread::spawn(move || {
        let mut tokens = PACE_BURST;
        let mut last = Instant::now();
        while let Ok((pkt, dst)) = rx.recv() {
            let len = pkt.len() as f64;
            loop {
                let now = Instant::now();
                let bytes_per_sec = rate.load(Ordering::Relaxed) as f64 / 8.0;
                tokens = (tokens + now.duration_since(last).as_secs_f64() * bytes_per_sec).min(PACE_BURST);
                last = now;
                if tokens >= len {
                    break;
                }
                std::thread::sleep(Duration::from_secs_f64((len - tokens) / bytes_per_sec));
            }
            tokens -= len;
            // The socket is non-blocking (shared with tokio): retry briefly if the buffer is full.
            for _ in 0..50 {
                match socket.send_to(&pkt, dst) {
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(1)),
                    _ => break,
                }
            }
        }
    });
    tx
}

pub enum RtcEvent {
    Offer(String),
    /// Media can flow (ICE + DTLS up); carries a description of the selected path.
    Connected(String),
    KeyframeRequest,
    /// Send-side bandwidth estimate (TWCC), bits per second.
    Bandwidth(u64),
    Data(bool, Vec<u8>),
    Failed(String),
}

pub struct RtcPeer {
    tx: mpsc::UnboundedSender<RtcCmd>,
    task: JoinHandle<()>,
}

impl RtcPeer {
    pub fn send(&self, cmd: RtcCmd) {
        let _ = self.tx.send(cmd);
    }
}

impl Drop for RtcPeer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// STUN servers from the browser-format ICE list the relay sends ({urls, username?, credential?}).
pub fn stun_servers(ice_browser: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    for server in ice_browser.as_array().into_iter().flatten() {
        let urls = match server.get("urls") {
            Some(serde_json::Value::String(s)) => vec![s.clone()],
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(String::from)).collect(),
            _ => vec![],
        };
        for u in urls {
            if let Some(rest) = u.strip_prefix("stun:") {
                out.push(rest.to_string());
            }
        }
    }
    // Public fallback in case the relay's STUN port is firewalled.
    out.push("stun.l.google.com:19302".into());
    out
}

/// `max_bps`: the most this viewer's video could use; BWE probes up to it.
pub fn start(stun: Vec<String>, max_bps: u64, events: impl Fn(RtcEvent) + Send + Sync + 'static) -> RtcPeer {
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        use futures_util::FutureExt;
        // A bug in one peer must not take the agent down: report it and let the viewer fall back.
        match std::panic::AssertUnwindSafe(run(stun, max_bps, rx, &events)).catch_unwind().await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => events(RtcEvent::Failed(format!("{e:#}"))),
            Err(_) => events(RtcEvent::Failed("internal error (panic, see agent-crash.log)".into())),
        }
    });
    RtcPeer { tx, task }
}

/// The address of the interface that routes to the Internet (no packet is sent).
fn primary_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    Some(s.local_addr().ok()?.ip())
}

/// WSAECONNRESET / WSAENETRESET on a UDP socket: an ICMP error for a previous datagram, not a
/// broken socket.
fn is_icmp_reset(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted) || matches!(e.raw_os_error(), Some(10054) | Some(10052))
}

/// One STUN binding request (RFC 5389) from `socket`; returns our public address.
async fn stun_binding(socket: &UdpSocket, server: &str) -> Result<SocketAddr> {
    let addr = tokio::net::lookup_host(server).await?.find(SocketAddr::is_ipv4).ok_or_else(|| anyhow!("no IPv4 for {server}"))?;
    let txid: [u8; 12] = rand::random();
    let mut req = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
    req.extend_from_slice(&txid);
    let mut buf = [0u8; 1500];
    for attempt in 0..3 {
        socket.send_to(&req, addr).await?;
        let wait = Duration::from_millis(300 * (attempt + 1));
        let deadline = tokio::time::Instant::now() + wait;
        while let Ok(r) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await {
            let (n, from) = match r {
                Ok(x) => x,
                Err(e) if is_icmp_reset(&e) => continue,
                Err(_) => break,
            };
            if from != addr || n < 20 || buf[0..2] != [0x01, 0x01] || buf[8..20] != txid {
                continue;
            }
            let mut i = 20;
            while i + 4 <= n {
                let ty = u16::from_be_bytes([buf[i], buf[i + 1]]);
                let len = u16::from_be_bytes([buf[i + 2], buf[i + 3]]) as usize;
                let v = &buf[i + 4..(i + 4 + len).min(n)];
                if ty == 0x0020 && v.len() >= 8 && v[1] == 0x01 {
                    let port = u16::from_be_bytes([v[2], v[3]]) ^ 0x2112;
                    let ip = [v[4] ^ 0x21, v[5] ^ 0x12, v[6] ^ 0xa4, v[7] ^ 0x42];
                    return Ok(SocketAddr::from((ip, port)));
                }
                i += 4 + len.div_ceil(4) * 4;
            }
        }
    }
    Err(anyhow!("no STUN response from {server}"))
}

async fn run(stun: Vec<String>, max_bps: u64, mut rx: mpsc::UnboundedReceiver<RtcCmd>, events: &(impl Fn(RtcEvent) + Send + Sync)) -> Result<()> {
    let std_socket = std::net::UdpSocket::bind("0.0.0.0:0").context("binding UDP")?;
    std_socket.set_nonblocking(true)?;
    let pace = Arc::new(AtomicU64::new(pace_rate(max_bps)));
    let pacer = spawn_pacer(std_socket.try_clone()?, pace.clone());
    let socket = UdpSocket::from_std(std_socket)?;
    let port = socket.local_addr()?.port();
    let host_ip = primary_ip().ok_or_else(|| anyhow!("no network interface"))?;
    let local = SocketAddr::new(host_ip, port);

    // No send-side bandwidth estimation: str0m paces packets at its estimate, which sat at
    // ~5 Mbit/s on links with no loss at all (even on the LAN), holding back bitrate and making
    // key frames queue. The hub backs off on loss the browser reports instead (`rtc-net`).
    let _ = max_bps;
    let mut rtc = RtcConfig::new().clear_codecs().enable_h264(true).build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp")?);
    let mut public_addr = None;
    for server in &stun {
        match stun_binding(&socket, server).await {
            Ok(public) => {
                if public != local {
                    if let Ok(c) = Candidate::server_reflexive(public, local, "udp") {
                        rtc.add_local_candidate(c);
                    }
                }
                public_addr = Some(public);
                break;
            }
            Err(e) => tracing::warn!("webrtc: STUN {server} failed: {e:#}"),
        }
    }
    tracing::info!("webrtc: local candidates host {local}, public {}", public_addr.map_or("none (STUN failed)".to_string(), |a| a.to_string()));

    let mut api = rtc.sdp_api();
    let mid: Mid = api.add_media(MediaKind::Video, Direction::SendOnly, Some("ldplayer".into()), Some("video".into()), None);
    let _control: ChannelId = api.add_channel("control".into());
    let (offer, pending) = api.apply().ok_or_else(|| anyhow!("no SDP changes"))?;
    let mut pending: Option<SdpPendingOffer> = Some(pending);
    // Browsers start trickling candidates while they create the answer, so some arrive before it;
    // keep them until the answer is applied or they would be lost (and remote viewers never connect).
    let mut early_candidates: Vec<Candidate> = Vec::new();
    let mut remote_kinds: Vec<String> = Vec::new();
    events(RtcEvent::Offer(offer.to_sdp_string()));

    let mut connected = false;
    let mut buf = vec![0u8; 2000];
    // RTP time follows the wall clock at send time, not the source PTS: the source can switch
    // (GPU capture <-> scrcpy stand-in) and each has its own clock, which made the browser's
    // jitter buffer grow to hundreds of ms after a switch.
    let rtp_base: u64 = rand::random::<u32>() as u64;
    let rtp_start = Instant::now();
    let mut rtp_time: u64 = rtp_base;
    let mut last_estimate_log = Instant::now();
    let mut video_pt = None;

    loop {
        // Drain output until str0m wants to wait.
        let deadline = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    let _ = pacer.send((t.contents.to_vec(), t.destination));
                }
                Output::Event(ev) => match ev {
                    Event::Connected => {
                        connected = true;
                        events(RtcEvent::Connected(format!("local {host_ip}, remote candidates: {}", remote_kinds.join("/"))));
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        return Err(anyhow!("ICE disconnected"));
                    }
                    Event::IceConnectionStateChange(s) => tracing::debug!("webrtc: ICE {s:?}"),
                    Event::KeyframeRequest(_) => events(RtcEvent::KeyframeRequest),
                    Event::ChannelData(d) => events(RtcEvent::Data(d.binary, d.data)),
                    Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                        if last_estimate_log.elapsed() > Duration::from_secs(30) {
                            last_estimate_log = Instant::now();
                            tracing::debug!("bandwidth estimate: {estimate}");
                        }
                        events(RtcEvent::Bandwidth(estimate.as_u64()));
                    }
                    Event::Closed => return Err(anyhow!("closed")),
                    _ => {}
                },
            }
        };

        let wait = tokio::time::Instant::from_std(deadline.max(Instant::now()));
        tokio::select! {
            r = socket.recv_from(&mut buf) => {
                let (n, source) = match r {
                    Ok(x) => x,
                    // Windows reports an ICMP "port unreachable" for an earlier send (e.g. to our own
                    // public address when the router does not hairpin) as WSAECONNRESET on the next
                    // receive. Only that candidate pair failed: keep going so ICE tries the others.
                    Err(e) if is_icmp_reset(&e) => continue,
                    Err(e) => return Err(e.into()),
                };
                if let Ok(contents) = buf[..n].try_into() {
                    let input = Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination: local, contents });
                    if rtc.accepts(&input) {
                        rtc.handle_input(input)?;
                    }
                }
            }
            _ = tokio::time::sleep_until(wait) => {
                rtc.handle_input(Input::Timeout(Instant::now()))?;
            }
            cmd = rx.recv() => match cmd {
                None => return Ok(()),
                Some(RtcCmd::Bitrate(bps)) => pace.store(pace_rate(bps), Ordering::Relaxed),
                Some(RtcCmd::Answer(sdp)) => {
                    let answer = SdpAnswer::from_sdp_string(&sdp).map_err(|e| anyhow!("bad answer: {e}"))?;
                    if let Some(p) = pending.take() {
                        rtc.sdp_api().accept_answer(p, answer)?;
                        for c in early_candidates.drain(..) {
                            rtc.add_remote_candidate(c);
                        }
                    }
                }
                Some(RtcCmd::Candidate(c)) => {
                    // Browsers hide host addresses behind mDNS names; those fail to parse and are skipped.
                    if let Ok(c) = Candidate::from_sdp_string(c.trim_start_matches("a=")) {
                        let kind = format!("{:?}", c.kind()).to_lowercase();
                        if !remote_kinds.contains(&kind) {
                            tracing::info!("webrtc: remote candidate {kind} {}", c.addr());
                            remote_kinds.push(kind);
                        }
                        if pending.is_some() {
                            early_candidates.push(c);
                        } else {
                            rtc.add_remote_candidate(c);
                        }
                    }
                }
                Some(RtcCmd::Frame(data, pts)) => {
                    if !connected {
                        continue;
                    }
                    let _ = pts;
                    rtp_time = (rtp_base + rtp_start.elapsed().as_micros() as u64 * 9 / 100).max(rtp_time + 1);
                    if let Some(writer) = rtc.writer(mid) {
                        if video_pt.is_none() {
                            // scrcpy sends constrained-baseline H.264 in FU-A packets: needs
                            // packetization-mode=1; prefer a baseline (0x42…) profile entry.
                            let params: Vec<_> = writer.payload_params().map(|p| (p.pt(), p.spec().format)).collect();
                            let score = |f: &str0m::format::FormatParams| {
                                (f.packetization_mode == Some(1)) as u8 * 2 + f.profile_level_id.is_some_and(|id| id >> 16 == 0x42) as u8
                            };
                            video_pt = params.iter().max_by_key(|(_, f)| score(f)).map(|(pt, _)| *pt);
                            tracing::info!("webrtc video payload type {video_pt:?} (of {})", params.len());
                        }
                        if let Some(pt) = video_pt {
                            if let Err(e) = writer.write(pt, Instant::now(), MediaTime::new(rtp_time, Frequency::NINETY_KHZ), data) {
                                tracing::debug!("rtc write: {e}");
                            }
                        }
                    }
                }
            }
        }
    }
}
