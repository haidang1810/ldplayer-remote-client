// Closes LDPlayer's own ad windows. LDPlayer opens browser-based popups next to its instances (the
// "broad screen" side banner, full-screen ads at start, promo/guide popups). They are separate
// Windows windows, so the web viewer, which only drives Android, cannot click them away; someone had
// to walk to the PC. Every 2 s we look at the visible top-level windows that belong to an
// LDPlayer process (same PID as an LDPlayerMainFrame) and close the ad ones:
//   - class LDLDBroadScreenWndIE, or
//   - any window that embeds a browser (Internet Explorer_Server / WebView2's Chrome_WidgetWin_*)
// LDPlayer's tool windows (settings, key mapping, recorder, …) are never touched. Other unknown
// LDPlayer windows are only logged (once per class) so new ad types can be recognised later.
use std::collections::HashSet;
use std::time::Duration;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetClassNameW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, ShowWindow, SW_HIDE,
    WM_CLOSE,
};

use crate::config::Shared;
use std::sync::Arc;

const MAIN_FRAME: &str = "LDPlayerMainFrame";
const AD_CLASSES: &[&str] = &["LDLDBroadScreenWndIE"];
/// LDPlayer windows a person at the PC opens on purpose.
const TOOL_CLASSES: &[&str] = &[
    "LDPlayerSettingFrame", "LDPlayerMappingCandidatesFrame", "LDPlayerMappingGroupsFrame", "LDPlayerMotionMappingFrame", "LDMappingConfigFrame",
    "LDMappingMacrosFrame", "LDOperationRecorderWindow", "LDOperationRecorderMergeWindow", "LDOperationSynchronizerWindow", "LDOperaRecordEmportFrame",
    "LDVideoRecordWindow", "LDSharedFolderWindow", "LDLocationWindow", "LDToolFrame", "LDAppSmallToolFrame", "LDAppSmallToolSoundFrame", "LDMunuSingleWnd",
    "LDYunImportKeyboardFrame", "LDYunShareKeyboardFrame", "LDAutoPluginSetupFrame", "LDNetWorkBrageInstallFrame", "LDAiWallpaperFrame", "LDPlayerKBTipFrame",
    "LDPlayerMsgFrame", "#32770", "Internet Explorer_Hidden",
];

struct Win {
    hwnd: HWND,
    pid: u32,
    class: String,
    title: String,
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn title_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe extern "system" fn collect_top(hwnd: HWND, out: LPARAM) -> BOOL {
    let list = unsafe { &mut *(out.0 as *mut Vec<Win>) };
    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        list.push(Win { hwnd, pid, class: class_of(hwnd), title: title_of(hwnd) });
    }
    true.into()
}

unsafe extern "system" fn find_browser(hwnd: HWND, found: LPARAM) -> BOOL {
    let class = class_of(hwnd);
    if class == "Internet Explorer_Server" || class.starts_with("Chrome_WidgetWin") {
        unsafe { *(found.0 as *mut bool) = true };
        return false.into();
    }
    true.into()
}

fn embeds_browser(hwnd: HWND) -> bool {
    let mut found = false;
    unsafe {
        let _ = EnumChildWindows(Some(hwnd), Some(find_browser), LPARAM(&mut found as *mut bool as isize));
    }
    found
}

fn size_of(hwnd: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    (r.right - r.left, r.bottom - r.top)
}

/// One pass; returns what it closed.
fn sweep(logged: &mut HashSet<String>, closing: &mut HashSet<isize>) -> Vec<String> {
    let mut wins: Vec<Win> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect_top), LPARAM(&mut wins as *mut Vec<Win> as isize));
    }
    let ld_pids: HashSet<u32> = wins.iter().filter(|w| w.class == MAIN_FRAME).map(|w| w.pid).collect();
    let mut closed = Vec::new();
    let mut still = HashSet::new();
    for w in wins.iter().filter(|w| ld_pids.contains(&w.pid) && w.class != MAIN_FRAME) {
        if TOOL_CLASSES.contains(&w.class.as_str()) {
            continue;
        }
        let ad = AD_CLASSES.contains(&w.class.as_str()) || embeds_browser(w.hwnd);
        if !ad {
            if logged.insert(w.class.clone()) {
                let (cw, ch) = size_of(w.hwnd);
                tracing::info!("popups: LDPlayer window left open: class {} '{}' {cw}x{ch}", w.class, w.title);
            }
            continue;
        }
        let key = w.hwnd.0 as isize;
        unsafe {
            if closing.contains(&key) {
                // Ignored WM_CLOSE last time: hide it instead.
                let _ = ShowWindow(w.hwnd, SW_HIDE);
            } else {
                let _ = PostMessageW(Some(w.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        still.insert(key);
        let (cw, ch) = size_of(w.hwnd);
        closed.push(format!("{} '{}' {cw}x{ch}", w.class, w.title));
    }
    *closing = still;
    closed
}

/// Background thread; follows the `close_ld_popups` setting live.
pub fn spawn(shared: Arc<Shared>) {
    std::thread::spawn(move || {
        let mut logged = HashSet::new();
        let mut closing = HashSet::new();
        loop {
            std::thread::sleep(Duration::from_secs(2));
            if !shared.config().close_ld_popups {
                continue;
            }
            for what in sweep(&mut logged, &mut closing) {
                tracing::info!("popups: closed LDPlayer ad window {what}");
            }
        }
    });
}
