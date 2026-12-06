// Linux backend: redroid (Android in a Docker container) behind the same interface ldplayer.rs
// gives the rest of the agent on Windows, so hub.rs / manage.rs / relay.rs stay the same.
//
// Each instance N is a folder `<root>/N` (`data/` = Android's /data, `ipc/` = redroid's stream
// sockets, `meta.json` = its title) and, while running, a container `ldr-redroid-N` whose adb
// port is published on 127.0.0.1:(5555 + 2N) — the numbering LDPlayer uses, so the serial <->
// index mapping is shared. A stopped instance has no container; its data stays in the folder.
use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

use crate::config::Config;

const CONTAINER_PREFIX: &str = "ldr-redroid-";
const MAX_INSTANCES: u32 = 64;

pub async fn run(exe: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut cmd = Command::new(exe);
    cmd.args(args).kill_on_drop(true);
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| anyhow!("{} {} timed out", exe.display(), args.join(" ")))?
        .with_context(|| format!("running {}", exe.display()))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr }).trim().to_string();
        return Err(anyhow!("{} {} failed: {msg}", exe.file_name().unwrap_or_default().to_string_lossy(), args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[derive(Serialize, Clone, Debug)]
pub struct DeviceInfo {
    /// adb serial when the instance is reachable over adb, else null.
    pub id: Option<String>,
    pub name: String,
    pub index: Option<u32>,
    pub running: bool,
    pub adb: bool,
}

#[derive(Debug, Clone)]
pub struct Instance {
    pub index: u32,
    pub title: String,
    pub running: bool,
}

/// Instance index for an adb serial (same numbering as LDPlayer).
pub fn index_for_serial(serial: &str) -> Option<u32> {
    if let Some(p) = serial.strip_prefix("emulator-") {
        let p: u32 = p.parse().ok()?;
        return (p >= 5554 && p % 2 == 0).then(|| (p - 5554) / 2);
    }
    let p: u32 = serial.strip_prefix("127.0.0.1:")?.parse().ok()?;
    (p >= 5555 && p % 2 == 1).then(|| (p - 5555) / 2)
}

/// adb lists a local port both ways: as emulator-(5554+2N) when it finds it by itself, or as
/// 127.0.0.1:(5555+2N) after `adb connect`.
pub fn serials_for_index(index: u32) -> [String; 2] {
    [format!("127.0.0.1:{}", 5555 + 2 * index), format!("emulator-{}", 5554 + 2 * index)]
}

fn container(index: u32) -> String {
    format!("{CONTAINER_PREFIX}{index}")
}

/// What every container is started with (from config.json).
#[derive(Clone, Debug)]
struct Settings {
    root: PathBuf,
    image: String,
    width: u32,
    height: u32,
    dpi: u32,
    fps: u32,
}

impl Settings {
    fn dir(&self, index: u32) -> PathBuf {
        self.root.join(index.to_string())
    }

    fn title(&self, index: u32) -> String {
        std::fs::read_to_string(self.dir(index).join("meta.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("title").and_then(|t| t.as_str()).map(str::to_string))
            .unwrap_or_else(|| format!("redroid-{index}"))
    }

    fn set_title(&self, index: u32, title: &str) -> Result<()> {
        let dir = self.dir(index);
        std::fs::create_dir_all(&dir).with_context(|| format!("tạo {}", dir.display()))?;
        std::fs::write(dir.join("meta.json"), serde_json::json!({ "title": title }).to_string()).context("ghi meta.json")
    }

    /// Indexes that have a folder, sorted.
    fn indexes(&self) -> Vec<u32> {
        let mut out: Vec<u32> = std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.path().join("meta.json").exists())
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect();
        out.sort_unstable();
        out
    }

    async fn running(&self) -> Result<HashSet<u32>> {
        let out = run(Path::new("docker"), &["ps", "--filter", &format!("name=^{CONTAINER_PREFIX}"), "--format", "{{.Names}}"], Duration::from_secs(15)).await?;
        Ok(out.lines().filter_map(|l| l.trim().strip_prefix(CONTAINER_PREFIX)?.parse().ok()).collect())
    }
}

/// Runs the instance commands manage.rs issues in ldconsole's vocabulary
/// (`launch --index N`, `add --name X`, `copy --name X --from N`, ...).
#[derive(Clone)]
pub struct Console(Settings);

fn opt<'a>(args: &'a [&str], name: &str) -> Result<&'a str> {
    args.iter().position(|a| *a == name).and_then(|i| args.get(i + 1)).copied().ok_or_else(|| anyhow!("thiếu {name}"))
}

impl Console {
    pub async fn run(&self, args: &[&str], timeout: Duration) -> Result<String> {
        let s = &self.0;
        let command = *args.first().ok_or_else(|| anyhow!("thiếu lệnh"))?;
        let docker = Path::new("docker");
        let index = || -> Result<u32> { opt(args, "--index")?.parse().context("index không hợp lệ") };
        tracing::info!("redroid {}", args.join(" "));
        match command {
            "launch" => {
                let index = index()?;
                if s.running().await?.contains(&index) {
                    return Ok(String::new());
                }
                let name = container(index);
                // A stopped container of that name (crash, `docker stop`) would block `docker run`.
                let _ = run(docker, &["rm", "-f", &name], Duration::from_secs(30)).await;
                let dir = s.dir(index);
                for sub in ["data", "ipc"] {
                    std::fs::create_dir_all(dir.join(sub)).with_context(|| format!("tạo {}", dir.join(sub).display()))?;
                }
                let run_args: Vec<String> = vec![
                    "run".into(),
                    "-itd".into(),
                    "--name".into(),
                    name,
                    "--privileged".into(),
                    "--restart".into(),
                    "unless-stopped".into(),
                    "-v".into(),
                    format!("{}:/data", dir.join("data").display()),
                    "-v".into(),
                    format!("{}:/ipc", dir.join("ipc").display()),
                    "-p".into(),
                    format!("127.0.0.1:{}:5555", 5555 + 2 * index),
                    s.image.clone(),
                    "androidboot.redroid_gpu_mode=guest".into(),
                    format!("androidboot.redroid_width={}", s.width),
                    format!("androidboot.redroid_height={}", s.height),
                    format!("androidboot.redroid_dpi={}", s.dpi),
                    format!("androidboot.redroid_fps={}", s.fps),
                    // Raw frames on /ipc/hwcomposer.sock (costs nothing until something connects).
                    "androidboot.use_redroid_stream=1".into(),
                ];
                let refs: Vec<&str> = run_args.iter().map(String::as_str).collect();
                run(docker, &refs, timeout.max(Duration::from_secs(120))).await?;
                Ok(String::new())
            }
            "quit" => {
                let index = index()?;
                let _ = run(Path::new("adb"), &["disconnect", &serials_for_index(index)[0]], Duration::from_secs(10)).await;
                run(docker, &["rm", "-f", &container(index)], timeout.max(Duration::from_secs(60))).await?;
                Ok(String::new())
            }
            "reboot" => {
                let index = index()?;
                let _ = run(Path::new("adb"), &["disconnect", &serials_for_index(index)[0]], Duration::from_secs(10)).await;
                run(docker, &["restart", "-t", "5", &container(index)], timeout.max(Duration::from_secs(60))).await?;
                Ok(String::new())
            }
            "add" | "copy" => {
                let title = opt(args, "--name")?;
                let used = s.indexes();
                let new = (0..MAX_INSTANCES).find(|i| !used.contains(i)).ok_or_else(|| anyhow!("đã đủ {MAX_INSTANCES} máy"))?;
                let dir = s.dir(new);
                std::fs::create_dir_all(dir.join("ipc")).with_context(|| format!("tạo {}", dir.display()))?;
                if command == "copy" {
                    let from: u32 = opt(args, "--from")?.parse().context("máy nguồn không hợp lệ")?;
                    if s.running().await?.contains(&from) {
                        let _ = std::fs::remove_dir_all(&dir);
                        bail!("hãy tắt máy #{from} trước khi nhân bản (dữ liệu đang được ghi)");
                    }
                    let src = s.dir(from).join("data");
                    if src.exists() {
                        // cp -a keeps Android's owners, modes and SELinux labels.
                        let r = run(Path::new("cp"), &["-a", &src.to_string_lossy(), &dir.join("data").to_string_lossy()], timeout).await;
                        if let Err(e) = r {
                            let _ = std::fs::remove_dir_all(&dir);
                            return Err(e);
                        }
                    }
                }
                std::fs::create_dir_all(dir.join("data")).with_context(|| format!("tạo {}", dir.display()))?;
                s.set_title(new, title)?;
                Ok(new.to_string())
            }
            "rename" => {
                s.set_title(index()?, opt(args, "--title")?)?;
                Ok(String::new())
            }
            "remove" => {
                let index = index()?;
                let _ = run(docker, &["rm", "-f", &container(index)], Duration::from_secs(60)).await;
                let dir = s.dir(index);
                tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&dir)).await?.context("xoá dữ liệu máy")?;
                Ok(String::new())
            }
            other => bail!("lệnh \"{other}\" chỉ có trên LDPlayer (máy này chạy redroid)"),
        }
    }
}

pub struct LdEnv {
    settings: Settings,
}

impl LdEnv {
    /// `_configured` is the LDPlayer folder on Windows; redroid reads its own keys from config.json.
    pub fn new(_configured: &str) -> Self {
        let cfg = Config::load();
        let settings = Settings {
            root: PathBuf::from(cfg.redroid_dir.trim()),
            image: cfg.redroid_image.trim().to_string(),
            width: cfg.redroid_width,
            height: cfg.redroid_height,
            dpi: cfg.redroid_dpi,
            fps: cfg.redroid_fps,
        };
        tracing::info!("redroid: image {}, {}x{} {} dpi {} fps, data in {}", settings.image, settings.width, settings.height, settings.dpi, settings.fps, settings.root.display());
        if let Err(e) = std::fs::create_dir_all(&settings.root) {
            tracing::warn!("redroid: cannot create {}: {e}", settings.root.display());
        }
        Self { settings }
    }

    /// There is no LDPlayer folder here (callers use it only for LDPlayer's own config files).
    pub async fn dir(&self) -> Option<PathBuf> {
        None
    }

    pub async fn adb(&self) -> PathBuf {
        PathBuf::from("adb")
    }

    pub async fn console(&self) -> Result<Console> {
        Ok(Console(self.settings.clone()))
    }

    pub async fn instances(&self) -> Result<Vec<Instance>> {
        let running = self.settings.running().await?;
        Ok(self.settings.indexes().into_iter().map(|index| Instance { index, title: self.settings.title(index), running: running.contains(&index) }).collect())
    }

    /// No window to capture: viewers get scrcpy video.
    pub async fn windows_for_serial(&self, _serial: &str) -> Option<(isize, isize)> {
        None
    }

    /// Android display size (`wm size`, an override wins), e.g. (540, 960).
    pub async fn display_size(&self, serial: &str) -> Option<(u32, u32)> {
        let out = run(&self.adb().await, &["-s", serial, "shell", "wm", "size"], Duration::from_secs(10)).await.ok()?;
        let line = out.lines().filter(|l| l.contains("size:")).last()?;
        let (w, h) = line.rsplit(':').next()?.trim().split_once('x')?;
        Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
    }

    async fn raw_adb_devices(&self) -> Result<Vec<(String, String)>> {
        let out = run(&self.adb().await, &["devices"], Duration::from_secs(20)).await?;
        Ok(out
            .lines()
            .skip(1)
            .filter_map(|l| {
                let mut p = l.split_whitespace();
                Some((p.next()?.to_string(), p.next()?.to_string()))
            })
            .collect())
    }

    /// adb devices, after connecting to any running container adb does not know yet (a container's
    /// adb port is a TCP port: nothing announces it).
    pub async fn adb_devices(&self) -> Result<Vec<(String, String)>> {
        let devices = self.raw_adb_devices().await?;
        let running = self.settings.running().await.unwrap_or_default();
        let missing: Vec<u32> = running
            .into_iter()
            .filter(|i| !serials_for_index(*i).iter().any(|s| devices.iter().any(|(d, st)| d == s && st == "device")))
            .collect();
        if missing.is_empty() {
            return Ok(devices);
        }
        for index in missing {
            let serial = &serials_for_index(index)[0];
            // An "offline" entry left from before a restart never recovers by itself.
            let _ = run(&self.adb().await, &["disconnect", serial], Duration::from_secs(5)).await;
            let _ = run(&self.adb().await, &["connect", serial], Duration::from_secs(5)).await;
        }
        self.raw_adb_devices().await
    }

    /// One entry per instance (running or not) plus any other adb device.
    pub async fn list_devices(&self) -> Vec<DeviceInfo> {
        let (instances, adb) = tokio::join!(self.instances(), self.adb_devices());
        let instances = instances.unwrap_or_else(|e| {
            tracing::warn!("docker: {e:#}");
            vec![]
        });
        let adb = adb.unwrap_or_else(|e| {
            tracing::warn!("adb devices: {e:#}");
            vec![]
        });
        let ready: HashSet<&str> = adb.iter().filter(|(_, s)| s == "device").map(|(d, _)| d.as_str()).collect();
        let mut claimed = HashSet::new();
        let mut devices: Vec<DeviceInfo> = instances
            .iter()
            .map(|inst| {
                let candidates = serials_for_index(inst.index);
                let serial = candidates.iter().find(|s| ready.contains(s.as_str())).cloned();
                claimed.extend(candidates);
                DeviceInfo { adb: serial.is_some(), id: serial, name: inst.title.clone(), index: Some(inst.index), running: inst.running }
            })
            .collect();
        for (serial, state) in &adb {
            if claimed.contains(serial) {
                continue;
            }
            let ok = state == "device";
            devices.push(DeviceInfo { id: ok.then(|| serial.clone()), name: serial.clone(), index: None, running: true, adb: ok });
        }
        devices
    }
}
