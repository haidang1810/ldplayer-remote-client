// Non-Windows stand-in for gpu.rs (window capture + hardware encoder exist only on Windows).
// It keeps the hub's types in place; the hub never starts it on Linux because the redroid
// backend reports no window, so viewers get scrcpy video.
use bytes::Bytes;
use tokio::sync::mpsc;

#[allow(dead_code)]
pub enum GpuEvent {
    Size { width: u32, height: u32 },
    Packet { key: bool, pts_us: u64, data: Bytes },
    Stalled,
    Resumed,
    Closed(Option<String>),
}

#[allow(dead_code)]
pub enum GpuCtl {
    Keyframe,
    Bitrate(u32),
}

#[allow(dead_code)]
pub struct GpuOpts {
    pub top: isize,
    pub render: isize,
    pub bit_rate: u32,
    pub max_fps: u32,
    pub max_size: u32,
    pub display: (u32, u32),
}

pub struct GpuSource;

impl GpuSource {
    pub fn send(&self, _c: GpuCtl) {}
}

pub fn start(_opts: GpuOpts, events: mpsc::UnboundedSender<GpuEvent>) -> GpuSource {
    // Reported as a failure so the hub falls back to scrcpy video for good.
    let _ = events.send(GpuEvent::Closed(Some("GPU capture is only available on Windows".into())));
    GpuSource
}
