// LDPlayer management commands sent by the relay on behalf of the web page or an AI agent (MCP):
// create / copy / launch / quit / rename / remove instances, screenshots, installed apps, APK
// installs, raw adb / ldconsole commands and small file transfers.
//
// Requests: `{ type: "cmd", reqId, action, ... }` → `{ type: "result", reqId, ok: true, ... }` or
// `{ type: "result", reqId, error }`. APK installs have no reqId: the relay polls nothing, we push
// `{ type: "job", job, state, progress?, message? }` updates instead.
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::config::Config;
use crate::hub::Hub;
use crate::ldplayer::{self, LdEnv};
use crate::util::{no_window, uri_encode};

/// Long ldconsole jobs (copying a big instance) keep running; the web page is told it is pending.
const REPLY_WITHIN: Duration = Duration::from_secs(40);
const THUMB_LONG_SIDE: u32 = 540;
/// Raw adb output kept for the caller; more is read and dropped so the child never blocks.
const ADB_STDOUT_CAP: usize = 256 * 1024;
const ADB_BINARY_CAP: usize = 8 << 20;
const ADB_STDERR_CAP: usize = 32 * 1024;
const ADB_MAX_TIMEOUT: u64 = 600;
/// Pushed / pulled files travel inside one JSON message (base64).
const FILE_MAX_BYTES: usize = 8 << 20;

/// adb subcommands refused for remote callers: they read or write files on this PC, or disturb
/// the adb server every other feature relies on. Files go through push/pull and APK jobs instead.
const ADB_BLOCKED: &[&str] = &[
    "push", "pull", "sync", "install", "install-multiple", "install-multi-package", "sideload", "backup", "restore",
    "kill-server", "start-server", "server", "nodaemon", "connect", "disconnect", "pair", "forward", "reverse", "keygen", "mdns",
];
/// ldconsole subcommands that take paths on this PC.
const CONSOLE_BLOCKED: &[&str] = &["backup", "restore", "backupapp", "restoreapp", "pull", "push", "installapp"];

pub fn handle(msg: Value, cfg: Config, hub: Arc<Hub>, out: mpsc::UnboundedSender<Message>) {
    let send = move |v: Value| {
        let _ = out.send(Message::Text(v.to_string().into()));
    };
    let action = msg.get("action").and_then(Value::as_str).unwrap_or_default().to_string();
    if action == "install-apk" {
        tokio::spawn(install_apk(msg, cfg, hub, send));
        return;
    }
    let req_id = msg.get("reqId").cloned().unwrap_or(Value::Null);
    tokio::spawn(async move {
        let started = Instant::now();
        let reply = match run(&action, &msg, &hub.ld).await {
            Ok(mut v) => {
                v["ok"] = json!(true);
                v
            }
            Err(e) => {
                tracing::warn!("command {action}: {e:#}");
                json!({ "error": friendly(&e) })
            }
        };
        if action != "screenshot" {
            tracing::info!("command {action} {} ({} ms)", short(&msg), started.elapsed().as_millis());
        }
        let mut reply = reply;
        reply["type"] = json!("result");
        reply["reqId"] = req_id;
        send(reply);
    });
}

fn short(msg: &Value) -> String {
    let mut parts = Vec::new();
    for k in ["index", "serial", "from", "name", "package", "args", "remote"] {
        if let Some(v) = msg.get(k) {
            parts.push(format!("{k}={v}"));
        }
    }
    parts.join(" ")
}

fn friendly(e: &anyhow::Error) -> String {
    let s = format!("{e:#}");
    s.chars().take(300).collect()
}

fn index_of(msg: &Value) -> Result<u32> {
    msg.get("index").and_then(Value::as_u64).map(|i| i as u32).ok_or_else(|| anyhow!("thiếu index"))
}

fn str_of<'a>(msg: &'a Value, key: &str) -> Result<&'a str> {
    msg.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()).ok_or_else(|| anyhow!("thiếu {key}"))
}

fn package_of(msg: &Value) -> Result<&str> {
    let p = str_of(msg, "package")?;
    if !p.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_') {
        bail!("tên gói không hợp lệ");
    }
    Ok(p)
}

async fn run(action: &str, msg: &Value, ld: &LdEnv) -> Result<Value> {
    match action {
        "create" | "copy" => create(action, msg, ld).await,
        "launch" | "quit" | "reboot" => {
            let index = index_of(msg)?;
            let inst = instance(ld, index).await?;
            if action == "launch" && !inst.running {
                enable_adb(ld, index).await;
            }
            console(ld, &[action, "--index", &index.to_string()], Duration::from_secs(30)).await?;
            Ok(json!({}))
        }
        "rename" => {
            let index = index_of(msg)?;
            instance(ld, index).await?;
            console(ld, &["rename", "--index", &index.to_string(), "--title", str_of(msg, "name")?], Duration::from_secs(20)).await?;
            Ok(json!({}))
        }
        "remove" => {
            let index = index_of(msg)?;
            let inst = instance(ld, index).await?;
            if inst.running {
                console(ld, &["quit", "--index", &index.to_string()], Duration::from_secs(30)).await?;
                wait_until(Duration::from_secs(30), || async { instance(ld, index).await.is_ok_and(|i| !i.running) }).await;
            }
            // ldconsole reports the instance stopped before its VM has exited, and a remove issued
            // too early leaves an empty "LDPlayer-N" entry behind: check and retry.
            for attempt in 0..6 {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                console(ld, &["remove", "--index", &index.to_string()], Duration::from_secs(60)).await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;
                if instance(ld, index).await.is_err() {
                    return Ok(json!({}));
                }
            }
            bail!("LDPlayer chưa xoá được máy #{index}, thử lại sau")
        }
        "screenshot" => {
            let serial = target(ld, msg).await?.ok_or_else(|| anyhow!("thiếu index hoặc serial"))?;
            let size = msg.get("size").and_then(Value::as_u64).map_or(THUMB_LONG_SIDE, |s| s.clamp(160, 2560) as u32);
            let jpeg = screenshot(ld, &serial, size).await?;
            Ok(json!({ "mime": "image/jpeg", "data": base64::engine::general_purpose::STANDARD.encode(jpeg) }))
        }
        "apps" => {
            let serial = serial(ld, index_of(msg)?).await?;
            let out = adb(ld, &serial, &["shell", "pm", "list", "packages", "-3"], Duration::from_secs(20)).await?;
            let mut apps: Vec<&str> = out.lines().filter_map(|l| l.trim().strip_prefix("package:")).collect();
            apps.sort_unstable();
            Ok(json!({ "apps": apps.iter().map(|p| json!({ "package": p, "label": "" })).collect::<Vec<_>>() }))
        }
        "app-launch" => {
            let index = index_of(msg)?;
            let package = package_of(msg)?;
            let serial = serial(ld, index).await?;
            // `monkey` is missing on newer LDPlayer images: resolve the launcher activity instead.
            let resolved = adb(ld, &serial, &["shell", "cmd", "package", "resolve-activity", "--brief", "-c", "android.intent.category.LAUNCHER", package], Duration::from_secs(20)).await.unwrap_or_default();
            match resolved.lines().map(str::trim).rfind(|l| l.contains('/')) {
                Some(component) => {
                    let out = adb(ld, &serial, &["shell", "am", "start", "-n", component], Duration::from_secs(20)).await?;
                    if out.contains("Error") {
                        bail!("{}", out.trim());
                    }
                }
                None => {
                    console(ld, &["runapp", "--index", &index.to_string(), "--packagename", package], Duration::from_secs(20)).await?;
                }
            }
            Ok(json!({}))
        }
        "app-stop" => {
            let serial = serial(ld, index_of(msg)?).await?;
            adb(ld, &serial, &["shell", "am", "force-stop", package_of(msg)?], Duration::from_secs(20)).await?;
            Ok(json!({}))
        }
        "app-uninstall" => {
            let serial = serial(ld, index_of(msg)?).await?;
            let out = adb(ld, &serial, &["uninstall", package_of(msg)?], Duration::from_secs(60)).await?;
            if !out.contains("Success") {
                bail!("gỡ thất bại: {}", out.trim());
            }
            Ok(json!({}))
        }
        "adb" => adb_command(msg, ld).await,
        "log" => read_log(msg).await,
        "ldconsole" => {
            let args = string_args(msg)?;
            if let Some(first) = args.first().filter(|a| CONSOLE_BLOCKED.contains(&a.as_str())) {
                bail!("ldconsole {first} bị chặn (dùng đường dẫn trên PC)");
            }
            if args.iter().any(|a| a.starts_with("--file") || a == "--local") {
                bail!("tham số đường dẫn trên PC bị chặn");
            }
            let timeout = Duration::from_secs(msg.get("timeout").and_then(Value::as_u64).unwrap_or(60).clamp(1, ADB_MAX_TIMEOUT));
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = console(ld, &refs, timeout).await?;
            Ok(json!({ "stdout": out }))
        }
        "push" => {
            let serial = target(ld, msg).await?.ok_or_else(|| anyhow!("thiếu index hoặc serial"))?;
            let remote = str_of(msg, "remote")?;
            let data = base64::engine::general_purpose::STANDARD.decode(str_of(msg, "data")?.as_bytes()).context("data không phải base64")?;
            if data.len() > FILE_MAX_BYTES {
                bail!("file quá lớn (tối đa {} MB)", FILE_MAX_BYTES >> 20);
            }
            let tmp = std::env::temp_dir().join(format!("ldremote-push-{}", rand::random::<u64>()));
            tokio::fs::write(&tmp, &data).await.context("ghi file tạm")?;
            let r = capture(&ld.adb().await, &["-s".into(), serial, "push".into(), tmp.to_string_lossy().into_owned(), remote.to_string()], Duration::from_secs(300), ADB_STDOUT_CAP).await;
            let _ = tokio::fs::remove_file(&tmp).await;
            let r = r?;
            if r.code != Some(0) {
                bail!("adb push: {}", String::from_utf8_lossy(&r.stderr).trim());
            }
            Ok(json!({ "bytes": data.len(), "stdout": String::from_utf8_lossy(&r.stdout).trim() }))
        }
        "pull" => {
            let serial = target(ld, msg).await?.ok_or_else(|| anyhow!("thiếu index hoặc serial"))?;
            let remote = str_of(msg, "remote")?;
            // exec-out always exits 0, so a missing file would come back as cat's error text: check first.
            let q = sh_quote(remote);
            let check = capture(
                &ld.adb().await,
                &["-s".into(), serial.clone(), "shell".into(), format!("if [ -f {q} ]; then stat -c %s {q}; else echo 'không có file này (hoặc là thư mục)' >&2; exit 1; fi")],
                Duration::from_secs(20),
                ADB_STDOUT_CAP,
            )
            .await?;
            if check.code != Some(0) {
                bail!("{}", String::from_utf8_lossy(if check.stderr.is_empty() { &check.stdout } else { &check.stderr }).trim());
            }
            let size: usize = String::from_utf8_lossy(&check.stdout).trim().parse().unwrap_or(0);
            if size > FILE_MAX_BYTES {
                bail!("file {size} bytes, lớn hơn {} MB", FILE_MAX_BYTES >> 20);
            }
            // One argument: adb escapes each argument separately, which would keep our quotes literal.
            let r = capture(&ld.adb().await, &["-s".into(), serial, "exec-out".into(), format!("cat {q}")], Duration::from_secs(120), FILE_MAX_BYTES).await?;
            if r.truncated {
                bail!("file lớn hơn {} MB", FILE_MAX_BYTES >> 20);
            }
            if r.code != Some(0) {
                bail!("{}", String::from_utf8_lossy(if r.stderr.is_empty() { &r.stdout } else { &r.stderr }).trim());
            }
            Ok(json!({ "bytes": r.stdout.len(), "data": base64::engine::general_purpose::STANDARD.encode(&r.stdout) }))
        }
        _ => bail!("agent chưa hỗ trợ lệnh \"{action}\" (hãy cập nhật ldremote.exe)"),
    }
}

/// Runs ldconsole from the LDPlayer folder. Its exit code is not a status (`add` returns the new
/// index), so callers check the outcome themselves; the output is returned and logged.
async fn console(ld: &LdEnv, args: &[&str], timeout: Duration) -> Result<String> {
    let dir = ld.dir().await.ok_or_else(|| anyhow!("không tìm thấy thư mục LDPlayer"))?;
    console_in(&dir, args, timeout).await
}

async fn console_in(dir: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut cmd = Command::new(dir.join("ldconsole.exe"));
    cmd.args(args).current_dir(dir).kill_on_drop(true);
    no_window(&mut cmd);
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| anyhow!("ldconsole {} quá thời gian", args.first().unwrap_or(&"")))?
        .context("chạy ldconsole")?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    tracing::info!("ldconsole {}: exit {:?} {}", args.join(" "), out.status.code(), text.chars().take(200).collect::<String>());
    Ok(text)
}

async fn adb(ld: &LdEnv, serial: &str, args: &[&str], timeout: Duration) -> Result<String> {
    let mut full = vec!["-s", serial];
    full.extend_from_slice(args);
    ldplayer::run(&ld.adb().await, &full, timeout).await
}

/// The agent's own log (for remote diagnosis): the last \`lines\` lines of the newest file, or of
/// \`file\` (one of the listed daily files), keeping only lines containing \`grep\` if given.
async fn read_log(msg: &Value) -> Result<Value> {
    let dir = crate::util::local_dir().join("logs");
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .context("đọc thư mục log")?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with("agent") && n.ends_with(".log"))
        .collect();
    files.sort_unstable_by(|a, b| b.cmp(a)); // agent.YYYY-MM-DD.log: newest first
    let name = match msg.get("file").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(f) if files.iter().any(|n| n == f) => f.to_string(),
        Some(f) => bail!("không có file log \"{f}\""),
        None => files.first().cloned().ok_or_else(|| anyhow!("chưa có file log"))?,
    };
    let lines = msg.get("lines").and_then(Value::as_u64).unwrap_or(200).clamp(1, 5000) as usize;
    let grep = msg.get("grep").and_then(Value::as_str).map(str::to_lowercase).filter(|g| !g.is_empty());
    let text = tokio::fs::read(dir.join(&name)).await.context("đọc file log")?;
    let text = String::from_utf8_lossy(&text);
    let matching: Vec<&str> = text.lines().filter(|l| grep.as_ref().is_none_or(|g| l.to_lowercase().contains(g))).collect();
    let total = matching.len();
    let mut out = matching[total.saturating_sub(lines)..].join("\n");
    let mut truncated = total > lines;
    if out.len() > ADB_STDOUT_CAP {
        let cut = out.len() - ADB_STDOUT_CAP;
        let start = (cut..out.len()).find(|&i| out.is_char_boundary(i)).unwrap_or(out.len());
        out = out[start..].to_string();
        truncated = true;
    }
    Ok(json!({ "file": name, "files": files, "matching_lines": total, "truncated": truncated, "text": out }))
}

/// Single-quotes a path for the device shell (adb joins shell arguments with spaces).
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn string_args(msg: &Value) -> Result<Vec<String>> {
    let args: Vec<String> = msg
        .get("args")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("thiếu args"))?
        .iter()
        .map(|v| v.as_str().map(str::to_string).ok_or_else(|| anyhow!("args phải là chuỗi")))
        .collect::<Result<_>>()?;
    if args.is_empty() {
        bail!("args trống");
    }
    Ok(args)
}

/// The adb serial a command is for: an LDPlayer instance (`index`) or any adb device on this PC
/// (`serial`). None when neither is given (global commands such as `devices`).
async fn target(ld: &LdEnv, msg: &Value) -> Result<Option<String>> {
    if let Some(i) = msg.get("index").and_then(Value::as_u64) {
        return Ok(Some(serial(ld, i as u32).await?));
    }
    if let Some(s) = msg.get("serial").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let devices = ld.adb_devices().await?;
        if !devices.iter().any(|(d, _)| d == s) {
            bail!("không có thiết bị adb \"{s}\" trên PC này");
        }
        return Ok(Some(s.to_string()));
    }
    Ok(None)
}

/// Any adb command against one device: `{ args: ["shell", "ls"], index | serial, timeout?, binary? }`.
async fn adb_command(msg: &Value, ld: &LdEnv) -> Result<Value> {
    let args = string_args(msg)?;
    let first = args[0].as_str();
    if first.starts_with('-') {
        bail!("không dùng tuỳ chọn toàn cục của adb (thiết bị chọn bằng index/serial)");
    }
    if ADB_BLOCKED.contains(&first) {
        bail!("adb {first} bị chặn: dùng push_file / pull_file / install_apk thay thế");
    }
    let timeout = Duration::from_secs(msg.get("timeout").and_then(Value::as_u64).unwrap_or(30).clamp(1, ADB_MAX_TIMEOUT));
    let binary = msg.get("binary").and_then(Value::as_bool).unwrap_or(false);
    let mut full = Vec::new();
    if let Some(serial) = target(ld, msg).await? {
        full.extend(["-s".to_string(), serial]);
    }
    full.extend(args);
    let r = capture(&ld.adb().await, &full, timeout, if binary { ADB_BINARY_CAP } else { ADB_STDOUT_CAP }).await?;
    let mut v = json!({
        "exit_code": r.code,
        "stderr": String::from_utf8_lossy(&r.stderr),
        "timed_out": r.timed_out,
        "truncated": r.truncated,
    });
    if binary {
        v["stdout_base64"] = json!(base64::engine::general_purpose::STANDARD.encode(&r.stdout));
    } else {
        v["stdout"] = json!(String::from_utf8_lossy(&r.stdout));
    }
    Ok(v)
}

struct Captured {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
    truncated: bool,
}

/// Keeps the first `cap` bytes and drains the rest.
async fn read_capped(mut r: impl AsyncRead + Unpin, cap: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    let mut truncated = false;
    while let Ok(n) = r.read(&mut buf).await {
        if n == 0 {
            break;
        }
        let room = cap.saturating_sub(kept.len());
        kept.extend_from_slice(&buf[..n.min(room)]);
        truncated |= n > room;
    }
    (kept, truncated)
}

/// Runs a program, killing it at `timeout` but keeping what it printed until then (`logcat`,
/// `top`, … never exit on their own).
async fn capture(exe: &Path, args: &[String], timeout: Duration, cap: usize) -> Result<Captured> {
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    no_window(&mut cmd);
    let mut child = cmd.spawn().with_context(|| format!("chạy {}", exe.display()))?;
    let out = tokio::spawn(read_capped(child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?, cap));
    let err = tokio::spawn(read_capped(child.stderr.take().ok_or_else(|| anyhow!("no stderr"))?, ADB_STDERR_CAP));
    let (code, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => (status?.code(), false),
        Err(_) => {
            let _ = child.kill().await;
            (None, true)
        }
    };
    let (stdout, truncated) = out.await?;
    let (stderr, _) = err.await?;
    Ok(Captured { code, stdout, stderr, timed_out, truncated })
}

async fn instance(ld: &LdEnv, index: u32) -> Result<ldplayer::Instance> {
    ld.instances().await?.into_iter().find(|i| i.index == index).ok_or_else(|| anyhow!("không có máy #{index}"))
}

/// adb serial of a running instance.
async fn serial(ld: &LdEnv, index: u32) -> Result<String> {
    let devices = ld.adb_devices().await?;
    ldplayer::serials_for_index(index)
        .into_iter()
        .find(|s| devices.iter().any(|(d, st)| d == s && st == "device"))
        .ok_or_else(|| anyhow!("máy #{index} chưa chạy hoặc chưa bật ADB"))
}

async fn wait_until<F, Fut>(limit: Duration, mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let start = Instant::now();
    while start.elapsed() < limit {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    false
}

async fn create(action: &str, msg: &Value, ld: &LdEnv) -> Result<Value> {
    let name = str_of(msg, "name")?.to_string();
    let before: Vec<u32> = ld.instances().await?.iter().map(|i| i.index).collect();
    let command = if action == "copy" { "copy" } else { "add" };
    let mut args = vec![command.to_string(), "--name".into(), name.clone()];
    if action == "copy" {
        let from = msg.get("from").and_then(Value::as_u64).ok_or_else(|| anyhow!("thiếu máy nguồn"))?;
        instance(ld, from as u32).await?;
        args.extend(["--from".into(), from.to_string()]);
    }
    let dir = ld.dir().await.ok_or_else(|| anyhow!("không tìm thấy thư mục LDPlayer"))?;
    // Copying a large instance can take minutes: let it finish in the background if need be.
    let task = tokio::spawn(async move {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        console_in(&dir, &refs, Duration::from_secs(1800)).await
    });
    match tokio::time::timeout(REPLY_WITHIN, task).await {
        Ok(joined) => {
            joined.map_err(|e| anyhow!("{e}"))??;
            let new = ld.instances().await?.into_iter().find(|i| !before.contains(&i.index)).map(|i| i.index);
            let Some(new) = new else { bail!("LDPlayer không tạo được máy mới") };
            enable_adb(ld, new).await;
            Ok(json!({ "index": new }))
        }
        Err(_) => Ok(json!({ "pending": true })),
    }
}

/// Turns on "ADB debugging (local)" in a stopped instance's config: new instances have it off, and
/// without adb the web page can neither show nor control them. Takes effect at the next launch.
async fn enable_adb(ld: &LdEnv, index: u32) {
    let Some(dir) = ld.dir().await else { return };
    let path = dir.join("vms").join("config").join(format!("leidian{index}.config"));
    let Ok(text) = tokio::fs::read_to_string(&path).await else { return };
    const KEY: &str = "\"basicSettings.adbDebug\"";
    let updated = match text.find(KEY) {
        Some(at) => {
            let rest = &text[at + KEY.len()..];
            let value: String = rest.chars().skip_while(|c| *c == ':' || c.is_whitespace()).take_while(|c| c.is_ascii_digit()).collect();
            if value != "0" {
                return; // already on (1 = local, 2 = remote)
            }
            let start = at + KEY.len() + rest.find('0').unwrap_or(0);
            format!("{}1{}", &text[..start], &text[start + 1..])
        }
        None => match text.find('{') {
            Some(brace) => format!("{}{{
    {KEY}: 1,{}", &text[..brace], &text[brace + 1..]),
            None => return,
        },
    };
    match tokio::fs::write(&path, updated).await {
        Ok(()) => tracing::info!("enabled ADB debugging for instance #{index}"),
        Err(e) => tracing::warn!("enable ADB for #{index}: {e}"),
    }
}

// ---------------------------------------------------------------- screenshots

async fn adb_bytes(ld: &LdEnv, serial: &str, args: &[&str], timeout: Duration) -> Result<Vec<u8>> {
    let mut cmd = Command::new(ld.adb().await);
    cmd.arg("-s").arg(serial).args(args).kill_on_drop(true);
    no_window(&mut cmd);
    let out = tokio::time::timeout(timeout, cmd.output()).await.map_err(|_| anyhow!("adb timed out"))??;
    if !out.status.success() {
        bail!("adb: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

/// Raw `screencap` (no PNG encoding on the Android side), scaled down to a JPEG whose long side
/// is at most `long_side`.
async fn screenshot(ld: &LdEnv, serial: &str, long_side: u32) -> Result<Vec<u8>> {
    let raw = adb_bytes(ld, serial, &["exec-out", "screencap"], Duration::from_secs(10)).await?;
    tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        if raw.len() < 12 {
            bail!("screencap trả về rỗng");
        }
        let w = u32::from_le_bytes(raw[0..4].try_into()?);
        let h = u32::from_le_bytes(raw[4..8].try_into()?);
        let pixels = (w as usize) * (h as usize) * 4;
        if w == 0 || h == 0 || raw.len() < pixels + 12 {
            bail!("screencap không đọc được ({w}x{h}, {} bytes)", raw.len());
        }
        // Header is 12 bytes (Android ≤ 8) or 16 (with a colour space field).
        let header = raw.len() - pixels;
        let img = image::RgbaImage::from_raw(w, h, raw[header..].to_vec()).ok_or_else(|| anyhow!("bad image"))?;
        let scale = (long_side as f64 / w.max(h) as f64).min(1.0);
        let (tw, th) = (((w as f64 * scale) as u32).max(1), ((h as f64 * scale) as u32).max(1));
        let small = image::imageops::thumbnail(&img, tw, th);
        let rgb = image::DynamicImage::ImageRgba8(small).to_rgb8();
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, if long_side > THUMB_LONG_SIDE { 85 } else { 75 }).encode_image(&rgb)?;
        Ok(jpeg)
    })
    .await?
}

// ---------------------------------------------------------------- APK install

async fn install_apk(msg: Value, cfg: Config, hub: Arc<Hub>, send: impl Fn(Value) + Send + Sync + 'static) {
    let Some(job) = msg.get("job").and_then(Value::as_str).map(str::to_string) else { return };
    let report = |state: &str, progress: Option<f64>, message: &str| {
        send(json!({ "type": "job", "job": job, "state": state, "progress": progress, "message": message }));
    };
    let file = std::env::temp_dir().join(format!("ldremote-{job}.apk"));
    let result = install_inner(&msg, &cfg, &hub.ld, &job, &file, &report).await;
    let _ = tokio::fs::remove_file(&file).await;
    match result {
        Ok(()) => {
            let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("?");
            tracing::info!("apk {name} installed");
            report("done", Some(1.0), "");
        }
        Err(e) => {
            tracing::warn!("apk install: {e:#}");
            report("error", None, &friendly(&e));
        }
    }
}

async fn install_inner(msg: &Value, cfg: &Config, ld: &LdEnv, job: &str, file: &Path, report: &impl Fn(&str, Option<f64>, &str)) -> Result<()> {
    let index = index_of(msg)?;
    let size = msg.get("size").and_then(Value::as_u64).unwrap_or(0);
    let name = msg.get("name").and_then(Value::as_str).unwrap_or("app.apk");
    if !name.to_ascii_lowercase().ends_with(".apk") {
        bail!("chỉ cài được file .apk");
    }
    instance(ld, index).await?;

    // Download from the relay over a WebSocket (same TLS stack and API key as the control link).
    report("downloading", Some(0.0), "");
    let mut ws = crate::relay::connect(cfg, &format!("/agent/file?job={}", uri_encode(job))).await.context("tải file từ server")?;
    let mut out = tokio::fs::File::create(file).await.context("tạo file tạm")?;
    let mut got: u64 = 0;
    let mut last = Instant::now();
    while let Some(m) = tokio::time::timeout(Duration::from_secs(60), ws.next()).await.map_err(|_| anyhow!("tải file quá lâu không có dữ liệu"))? {
        match m.context("tải file từ server")? {
            Message::Binary(b) => {
                out.write_all(&b).await?;
                got += b.len() as u64;
                if last.elapsed() > Duration::from_millis(500) && size > 0 {
                    report("downloading", Some(got as f64 / size as f64), "");
                    last = Instant::now();
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    out.flush().await?;
    drop(out);
    if size > 0 && got != size {
        bail!("file tải về không đủ ({got}/{size} bytes)");
    }

    // Start the instance if needed and wait for Android to boot.
    let serial = match serial(ld, index).await {
        Ok(s) => s,
        Err(_) => {
            report("installing", None, "đang bật máy ảo");
            if !instance(ld, index).await?.running {
                enable_adb(ld, index).await;
            }
            console(ld, &["launch", "--index", &index.to_string()], Duration::from_secs(30)).await?;
            let start = Instant::now();
            loop {
                if let Ok(s) = serial(ld, index).await {
                    if adb(ld, &s, &["shell", "getprop", "sys.boot_completed"], Duration::from_secs(10)).await.is_ok_and(|o| o.trim() == "1") {
                        break s;
                    }
                }
                if start.elapsed() > Duration::from_secs(180) {
                    bail!("máy ảo không khởi động kịp");
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    };

    report("installing", None, "");
    let path: PathBuf = file.to_path_buf();
    let out = adb(ld, &serial, &["install", "-r", &path.to_string_lossy()], Duration::from_secs(600)).await?;
    if !out.contains("Success") {
        bail!("{}", out.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("cài đặt thất bại").trim());
    }
    Ok(())
}
