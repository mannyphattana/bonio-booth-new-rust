//! Print Setups: the photo printer's own settings, saved once per kind of sheet.
//!
//! Ported from the v2 app (hardware/print_setup.rs).
//!
//! Until now a booth needed a second printer queue ("DS-RX1 (CUT)") whose driver defaults cut
//! the 4x6 sheet in two. Instead, staff open the driver's real Printing Preferences window from
//! the admin menu (right-click menu → Print setup), choose the cut setting there (it lives in
//! the driver's private part of DEVMODE, which no public field reaches) and press OK; the whole
//! DEVMODE is kept and every print of that kind uses it. A "full" setup is for 4x6 / 6x4
//! sheets, a "cut" setup for 2x6 / 6x2 strips. Works for any printer brand, because the
//! driver's own window writes its own private bytes.
//!
//! A DNP DS-RX1 driver needs none of this for the cut: the app sets it in the driver's own
//! block (dnp_devmode.rs) on every print, setup or not. There a setup only keeps the driver's
//! other settings (colour, sharpness, finish).
//!
//! Without a setup (and not a DS-RX1) printing falls back to the "(CUT)" queue as before; see
//! printer.rs `win32_gdi_print`.
//!
//! Kept in C:\boniobooth\printer-setup.json (next to the app's Frames and Recovery folders, so
//! it survives reinstalls and updates), per printer name. A setup made with another driver
//! version (another DEVMODE size) is ignored, so a driver update asks for a new setup rather
//! than sending the driver bytes it does not understand.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use base64::Engine;
use serde::{Deserialize, Serialize};

const SETUP_FILE: &str = r"C:\boniobooth\printer-setup.json";

/// "cut" for strips (printed two to a 4x6 sheet and cut), "full" for whole sheets.
pub fn kind_for(frame_type: &str) -> &'static str {
    if frame_type == "2x6" || frame_type == "6x2" {
        "cut"
    } else {
        "full"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    /// The whole DEVMODE (public fields and the driver's private part), base64.
    devmode: String,
    saved_at: u64,
}

/// printer name → kind → setup
type Setups = HashMap<String, HashMap<String, Saved>>;

/// One reader / writer of the file at a time.
static FILE: Mutex<()> = Mutex::new(());

fn path() -> PathBuf {
    PathBuf::from(SETUP_FILE)
}

fn load() -> Setups {
    std::fs::read(path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn store(setups: &Setups) -> Result<(), String> {
    let p = path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension("json.part");
    std::fs::write(&tmp, serde_json::to_vec_pretty(setups).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

fn decode(saved: &Saved) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(&saved.devmode).ok()
}

/// The saved DEVMODE for this printer and kind of sheet, if staff made one.
pub fn saved_devmode(printer: &str, kind: &str) -> Option<Vec<u8>> {
    let _guard = FILE.lock().ok()?;
    decode(load().get(printer)?.get(kind)?)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn save_devmode(printer: &str, kind: &str, devmode: &[u8]) -> Result<(), String> {
    let _guard = FILE.lock().map_err(|e| e.to_string())?;
    let mut setups = load();
    let saved_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    setups.entry(printer.to_string()).or_default().insert(
        kind.to_string(),
        Saved { devmode: base64::engine::general_purpose::STANDARD.encode(devmode), saved_at },
    );
    store(&setups)
}

fn check_kind(kind: &str) -> Result<(), String> {
    if kind == "full" || kind == "cut" {
        Ok(())
    } else {
        Err(format!("unknown setup kind {kind}"))
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupStatus {
    /// Unix seconds the setup was saved, per kind; absent when there is none.
    pub full: Option<u64>,
    pub cut: Option<u64>,
    /// The saved setup no longer fits the installed driver (driver updated): it is ignored
    /// when printing until staff set it up again.
    pub full_outdated: bool,
    pub cut_outdated: bool,
    /// The driver takes the cut from the app (a DS-RX1), so no setup is needed for it.
    pub auto_cut: bool,
}

#[tauri::command]
pub async fn printer_setup_status(printer_name: String) -> Result<SetupStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(target_os = "windows")]
        let driver = crate::printer::win32_default_devmode(&printer_name);
        #[cfg(not(target_os = "windows"))]
        let driver: Option<Vec<u8>> = None;
        #[cfg(target_os = "windows")]
        let driver_name = crate::printer::win32_driver_name(&printer_name);
        #[cfg(not(target_os = "windows"))]
        let driver_name: Option<String> = None;
        let auto_cut = crate::printer::auto_cut_supported(driver_name.as_deref(), driver.as_deref());

        let _guard = FILE.lock();
        let setups = load();
        let of = |kind: &str| setups.get(&printer_name).and_then(|k| k.get(kind));
        let outdated = |kind: &str| match (of(kind).and_then(decode), &driver) {
            (Some(saved), Some(now)) => saved.len() != now.len(),
            _ => false,
        };
        SetupStatus {
            full: of("full").map(|s| s.saved_at),
            cut: of("cut").map(|s| s.saved_at),
            full_outdated: outdated("full"),
            cut_outdated: outdated("cut"),
            auto_cut,
        }
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn printer_setup_clear(printer_name: String, kind: String) -> Result<(), String> {
    check_kind(&kind)?;
    let _guard = FILE.lock().map_err(|e| e.to_string())?;
    let mut setups = load();
    if let Some(kinds) = setups.get_mut(&printer_name) {
        kinds.remove(&kind);
        if kinds.is_empty() {
            setups.remove(&printer_name);
        }
    }
    store(&setups)?;
    log::info!("[PrintSetup] cleared the '{kind}' setup for '{printer_name}'");
    Ok(())
}

/// Opens the printer's own Printing Preferences window over the app, starting from the saved
/// setup (or the driver's defaults on 4x6 paper). OK saves what it shows: true. Cancel: false.
#[tauri::command]
pub async fn printer_setup_open(app: tauri::AppHandle, printer_name: String, kind: String) -> Result<bool, String> {
    check_kind(&kind)?;
    if printer_name.trim().is_empty() {
        return Err("no printer selected".into());
    }
    #[cfg(target_os = "windows")]
    {
        use tauri::Manager;
        // The kiosk window owns the dialog: an owned window always stays above its owner, so
        // the driver's window opens in front of the fullscreen app (and the app is disabled
        // while it is open, like any modal dialog).
        let window = app.get_webview_window("main");
        let owner = window
            .as_ref()
            .and_then(|w| w.hwnd().ok())
            .map(|h| h.0 as isize)
            .unwrap_or(0);
        if owner == 0 {
            log::warn!("[PrintSetup] no main window handle; the dialog opens without an owner");
        }
        log::info!("[PrintSetup] opening Printing Preferences of '{printer_name}' for the '{kind}' setup");
        let printer = printer_name.clone();
        let setup_kind = kind.clone();
        let result = tauri::async_runtime::spawn_blocking(move || {
            let start = saved_devmode(&printer, &setup_kind);
            crate::printer::prompt_devmode(&printer, owner, start.as_deref())
                .and_then(|chosen| match chosen {
                    Some(devmode) => save_devmode(&printer, &setup_kind, &devmode).map(|_| true),
                    None => Ok(false),
                })
        })
        .await
        .map_err(|e| e.to_string())?;
        if let Some(w) = window {
            let _ = w.set_focus();
        }
        match &result {
            Ok(true) => log::info!("[PrintSetup] saved the '{kind}' setup for '{printer_name}'"),
            Ok(false) => log::info!("[PrintSetup] '{kind}' setup for '{printer_name}' cancelled"),
            Err(e) => log::error!("[PrintSetup] '{kind}' setup for '{printer_name}' failed: {e}"),
        }
        result
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (app, printer_name);
        Err("printer setup needs Windows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_are_cut_and_sheets_are_full() {
        assert_eq!(kind_for("2x6"), "cut");
        assert_eq!(kind_for("6x2"), "cut");
        assert_eq!(kind_for("4x6"), "full");
        assert_eq!(kind_for("6x4"), "full");
    }

    #[test]
    fn only_two_kinds() {
        assert!(check_kind("full").is_ok());
        assert!(check_kind("cut").is_ok());
        assert!(check_kind("../x").is_err());
    }
}
