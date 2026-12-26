//! ให้หน้าต่างแอปอยู่หน้าจอเสมอ
//!
//! แอปยังรันและต่อ SSE อยู่แม้หน้าต่างถูกย่อหรือถูกบัง (เช่น ปัดจอ 3 นิ้วของ Windows 11 ซึ่งย่อทุก
//! หน้าต่าง) หน้าตู้จึงเห็นแต่ Desktop โดยที่ backend ยังเห็นว่าออนไลน์ มีสองทางที่หน้าต่างกลับมา:
//!
//! 1. [`start`] เช็คทุกวินาที ถ้าหน้าต่างหายจากจอนานพอก็ดึงกลับ ([`should_restore`])
//! 2. กดเปิดโปรแกรมซ้ำ: process ใหม่เรียก [`ask_running_app_to_show`] แล้วจบ ตัวที่รันอยู่ดึง
//!    หน้าต่างขึ้นมาทันที
//!
//! แอดมินยังใช้ Windows ได้โดยไม่ต้องปิดแอป: ที่หน้าแรก ถ้ามีโปรแกรมอื่นเปิดอยู่จะรอจนไม่มีใครแตะ
//! เครื่อง 2 นาที ระหว่างที่ลูกค้าทำรายการจะดึงกลับทันที เพราะเวลาของลูกค้าเดินอยู่

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// ลูกค้ากำลังทำรายการ (ไม่ได้อยู่หน้าแรก)
static IN_SESSION: AtomicBool = AtomicBool::new(false);

/// ระหว่างลูกค้าทำรายการ: หายไปนานเท่านี้ก็ดึงกลับ
const SESSION_AFTER: Duration = Duration::from_secs(3);
/// หน้าแรก เห็นแต่ Desktop: ไม่มีใครแตะเครื่องนานเท่านี้
const DESKTOP_IDLE: Duration = Duration::from_secs(10);
/// หน้าแรก มีโปรแกรมอื่นอยู่ข้างหน้า: อาจเป็นแอดมินกำลังทำงาน
const OTHER_APP_IDLE: Duration = Duration::from_secs(120);

/// หน้าจอ: ลูกค้าเริ่ม / จบรายการ
#[tauri::command]
pub fn set_customer_session(active: bool) {
    IN_SESSION.store(active, Ordering::Relaxed);
}

/// หน้าต่างที่อยู่ข้างหน้าแทนแอป
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InFront {
    /// Desktop, taskbar, Start, Task View
    Shell,
    OtherApp,
}

/// `hidden_for`: หน้าต่างหายจากจอมานานเท่าไหร่, `idle`: ไม่มีใครแตะจอ/เมาส์/คีย์บอร์ดมานานเท่าไหร่
fn should_restore(in_session: bool, in_front: InFront, hidden_for: Duration, idle: Duration) -> bool {
    if in_session {
        return hidden_for >= SESSION_AFTER;
    }
    let wait = match in_front {
        InFront::Shell => DESKTOP_IDLE,
        InFront::OtherApp => OTHER_APP_IDLE,
    };
    hidden_for >= wait && idle >= wait
}

/// ดึงกลับแล้วแต่ยังถูกบัง (หน้าต่างอื่นตั้ง always on top ไว้): ลองใหม่ห่างขึ้นเรื่อยๆ
fn retry_after(attempts: u32) -> Duration {
    Duration::from_secs(u64::from(attempts.min(6)) * 10)
}

/// class ของหน้าต่างที่เป็นส่วนของ Windows เอง ไม่ใช่โปรแกรมที่มีคนเปิดใช้
/// (โฟลเดอร์ใน Explorer คือ `CabinetWClass`, Settings คือ `ApplicationFrameWindow` จึงไม่นับ)
fn is_shell_class(class: &str) -> bool {
    matches!(
        class,
        "" | "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "XamlExplorerHostIslandWindow"
            | "MultitaskingViewFrame"
            | "ForegroundStaging"
    )
}

#[cfg(target_os = "windows")]
pub use win::{ask_running_app_to_show, start};

#[cfg(not(target_os = "windows"))]
pub fn ask_running_app_to_show() -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn start(_window: tauri::WebviewWindow, _keep_in_front: bool) {}

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use std::time::Instant;
    use tauri::Emitter;
    use windows::core::{w, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, POINT, RECT, WAIT_OBJECT_0};
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::System::Threading::{
        CreateEventW, OpenEventW, OpenProcess, QueryFullProcessImageNameW, SetEvent, WaitForSingleObject,
        EVENT_MODIFY_STATE, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, IsWindowEnabled, LASTINPUTINFO};
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowRect,
        GetWindowThreadProcessId, IsIconic, WindowFromPoint, ASFW_ANY, GA_ROOT,
    };

    /// process ที่เปิดซ้ำส่งสัญญาณนี้ให้แอปที่รันอยู่
    const SHOW_EVENT: PCWSTR = w!("Local\\BonioBoothShow");
    const TICK_MS: u32 = 1000;

    /// บอกแอปที่รันอยู่ให้ดึงหน้าต่างขึ้นมา — false: ยังไม่มีแอปรอรับ (กำลังเริ่ม หรือ supervisor
    /// กำลังจะเปิดใหม่)
    pub fn ask_running_app_to_show() -> bool {
        unsafe {
            let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, SHOW_EVENT) else { return false };
            // process นี้เพิ่งถูกผู้ใช้เปิด จึงมีสิทธิ์เปลี่ยนหน้าต่างที่อยู่หน้าสุด: ยกสิทธิ์ให้แอป
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let sent = SetEvent(event).is_ok();
            let _ = CloseHandle(event);
            sent
        }
    }

    /// เรียกครั้งเดียวใน setup. `keep_in_front`: ดึงหน้าต่างกลับเองด้วย (แอปเต็มจอที่ติดตั้งบนตู้)
    pub fn start(window: tauri::WebviewWindow, keep_in_front: bool) {
        let hwnd = match window.hwnd() {
            Ok(hwnd) => hwnd.0 as isize,
            Err(e) => {
                log::warn!("[window] no window handle, not watching the window: {e}");
                return;
            }
        };
        let event = match unsafe { CreateEventW(None, false, false, SHOW_EVENT) } {
            Ok(event) => Some(event.0 as isize),
            Err(e) => {
                log::warn!("[window] opening the app again will not show this window: {e}");
                None
            }
        };
        std::thread::spawn(move || watch(window, hwnd, event, keep_in_front));
    }

    /// ช่วงที่หน้าต่างหายจากจอ
    struct Hidden {
        since: Instant,
        how: String,
        attempts: u32,
        last_attempt: Instant,
    }

    fn watch(window: tauri::WebviewWindow, hwnd: isize, event: Option<isize>, keep_in_front: bool) {
        let main = HWND(hwnd as _);
        let mut hidden: Option<Hidden> = None;
        loop {
            if wait(event) {
                log::info!("[window] the app was opened again: showing the window");
                bring_to_front(&window);
                continue;
            }
            // หน้าต่างลูกของแอปเปิดอยู่ (ตั้งค่าเครื่องพิมพ์, เลือกไฟล์): ปล่อยไว้
            if !keep_in_front || !unsafe { IsWindowEnabled(main) }.as_bool() {
                continue;
            }
            let Some(state) = hidden_state(main) else {
                if let Some(h) = hidden.take() {
                    log::info!("[window] back on screen after {}s ({})", h.since.elapsed().as_secs(), h.how);
                }
                continue;
            };
            let (class, process) = foreground();
            let h = hidden.get_or_insert_with(|| {
                let how = format!("{state}; in front: {process} [{class}]");
                log::warn!("[window] not on screen: {how}");
                Hidden { since: Instant::now(), how, attempts: 0, last_attempt: Instant::now() }
            });
            let in_session = IN_SESSION.load(Ordering::Relaxed);
            let in_front = if is_shell_class(&class) { InFront::Shell } else { InFront::OtherApp };
            if !should_restore(in_session, in_front, h.since.elapsed(), idle_for())
                || (h.attempts > 0 && h.last_attempt.elapsed() < retry_after(h.attempts))
            {
                continue;
            }
            h.attempts += 1;
            h.last_attempt = Instant::now();
            log::warn!("[window] bringing the window back (attempt {}, customer session: {in_session})", h.attempts);
            bring_to_front(&window);
            // ครั้งแรกของแต่ละช่วงเท่านั้น: หน้าจอส่งเข้า error log ของ backend
            if h.attempts == 1 {
                let detail = format!(
                    "Booth window was not on screen for {}s ({}), customer session: {in_session}",
                    h.since.elapsed().as_secs(),
                    h.how
                );
                let _ = window.emit("window-restored", detail);
            }
        }
    }

    /// รอหนึ่ง tick — true ถ้ามีคนกดเปิดแอปซ้ำ
    fn wait(event: Option<isize>) -> bool {
        match event {
            Some(event) => unsafe { WaitForSingleObject(HANDLE(event as _), TICK_MS) == WAIT_OBJECT_0 },
            None => {
                std::thread::sleep(Duration::from_millis(u64::from(TICK_MS)));
                false
            }
        }
    }

    fn bring_to_front(window: &tauri::WebviewWindow) {
        let _ = window.unminimize();
        // Windows ไม่ให้ process ที่ไม่ได้อยู่หน้าสุดแย่งโฟกัส แต่ always on top ชั่วครู่ยกหน้าต่าง
        // ขึ้นเหนือหน้าต่างอื่นได้เสมอ
        let _ = window.set_always_on_top(true);
        let _ = window.set_always_on_top(false);
        let _ = window.set_focus();
    }

    /// `None`: แอปอยู่บนจอ. สุ่มดู 5x5 จุดบนพื้นที่ของแอปว่าเป็นหน้าต่างของแอปไหม ถูกบังตั้งแต่
    /// หนึ่งในสี่ถือว่าหาย (taskbar หรือ notification เล็กๆ ไม่นับ)
    fn hidden_state(main: HWND) -> Option<&'static str> {
        const GRID: i32 = 5;
        unsafe {
            if IsIconic(main).as_bool() {
                return Some("minimized");
            }
            let mut r = RECT::default();
            GetWindowRect(main, &mut r).ok()?;
            let (mut seen, mut covered) = (0, 0);
            for i in 0..GRID * GRID {
                let at = |from: i32, to: i32, n: i32| from + (to - from) * (2 * n + 1) / (2 * GRID);
                let top = WindowFromPoint(POINT { x: at(r.left, r.right, i % GRID), y: at(r.top, r.bottom, i / GRID) });
                // นอกจอ (จอหลุด / เปลี่ยนความละเอียด)
                if top.is_invalid() {
                    continue;
                }
                seen += 1;
                let root = GetAncestor(top, GA_ROOT);
                if root != main && process_id(root) != std::process::id() {
                    covered += 1;
                }
            }
            (covered > 0 && covered * 4 >= seen).then_some("covered")
        }
    }

    fn process_id(hwnd: HWND) -> u32 {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        pid
    }

    /// (class, ชื่อ exe) ของหน้าต่างที่อยู่หน้าสุด — ไม่เก็บชื่อหน้าต่าง เพราะอาจมีข้อมูลส่วนตัว
    fn foreground() -> (String, String) {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_invalid() {
                return (String::new(), "nothing".into());
            }
            let mut buf = [0u16; 256];
            let n = GetClassNameW(hwnd, &mut buf).max(0) as usize;
            (String::from_utf16_lossy(&buf[..n]), exe_name(process_id(hwnd)).unwrap_or_else(|| "unknown".into()))
        }
    }

    fn exe_name(pid: u32) -> Option<String> {
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let named = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
            let _ = CloseHandle(process);
            named.ok()?;
            String::from_utf16_lossy(&buf[..len as usize]).rsplit('\\').next().map(str::to_string)
        }
    }

    /// นานเท่าไหร่แล้วที่ไม่มีใครแตะจอ เมาส์ หรือคีย์บอร์ด (รวมถึงผ่าน AnyDesk)
    fn idle_for() -> Duration {
        let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        unsafe {
            if !GetLastInputInfo(&mut info).as_bool() {
                return Duration::ZERO;
            }
            // tick วนกลับเป็น 0 ทุก 49.7 วัน
            Duration::from_millis(u64::from(GetTickCount().wrapping_sub(info.dwTime)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn customer_session_comes_back_at_once() {
        assert!(!should_restore(true, InFront::Shell, s(2), s(0)));
        // ลูกค้ายังจิ้ม Desktop อยู่ก็ดึงกลับ
        assert!(should_restore(true, InFront::Shell, s(3), s(0)));
        assert!(should_restore(true, InFront::OtherApp, s(3), s(0)));
    }

    #[test]
    fn home_waits_until_nobody_uses_the_machine() {
        assert!(!should_restore(false, InFront::Shell, s(60), s(9)));
        assert!(!should_restore(false, InFront::Shell, s(1), s(600)));
        assert!(should_restore(false, InFront::Shell, s(10), s(10)));
        // แอดมินเปิดโปรแกรมอื่นอยู่
        assert!(!should_restore(false, InFront::OtherApp, s(3600), s(119)));
        assert!(should_restore(false, InFront::OtherApp, s(120), s(120)));
    }

    #[test]
    fn retries_slow_down() {
        assert_eq!(retry_after(1), s(10));
        assert_eq!(retry_after(6), s(60));
        assert_eq!(retry_after(100), s(60));
    }

    #[test]
    fn windows_own_surfaces_are_not_apps() {
        assert!(is_shell_class("Progman"));
        assert!(is_shell_class("WorkerW"));
        assert!(!is_shell_class("CabinetWClass"));
        assert!(!is_shell_class("ApplicationFrameWindow"));
    }
}
