use log::error;
use serde::{Deserialize, Serialize};
use std::process::Command;
use tauri::Manager;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Raw FFI declarations for Win32 print functions not available in the windows crate
#[cfg(target_os = "windows")]
mod print_ffi {
    /// DOCINFOW structure for StartDocW
    #[repr(C)]
    pub struct DOCINFOW {
        pub cb_size: i32,
        pub doc_name: *const u16,
        pub output: *const u16,
        pub datatype: *const u16,
        pub fw_type: u32,
    }

    #[link(name = "gdi32")]
    extern "system" {
        pub fn StartDocW(hdc: isize, lpdi: *const DOCINFOW) -> i32;
        pub fn EndDoc(hdc: isize) -> i32;
        pub fn StartPage(hdc: isize) -> i32;
        pub fn EndPage(hdc: isize) -> i32;
    }

    #[link(name = "winspool")]
    extern "system" {
        pub fn DeviceCapabilitiesW(
            p_device: *const u16,
            p_port: *const u16,
            fw_capability: u16,
            p_output: *mut u16,
            p_dev_mode: *const u8,
        ) -> i32;
    }

    pub const DC_PAPERNAMES: u16 = 16;
    pub const DC_PAPERS: u16 = 2;
}

/// Helper: convert Rust string to null-terminated wide string (UTF-16)
#[cfg(target_os = "windows")]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Query available paper sizes from a printer driver using Win32 DeviceCapabilities API.
/// Returns Vec of (paper_id, paper_name) tuples.
#[cfg(target_os = "windows")]
fn win32_get_paper_sizes(printer_name: &str) -> Result<Vec<(i16, String)>, String> {
    use print_ffi::*;

    let wide_name = to_wide(printer_name);

    unsafe {
        // Get count of paper sizes
        let count = DeviceCapabilitiesW(
            wide_name.as_ptr(),
            std::ptr::null(),
            DC_PAPERNAMES,
            std::ptr::null_mut(),
            std::ptr::null(),
        );

        if count <= 0 {
            return Ok(vec![]);
        }

        let count = count as usize;

        // Get paper names (each name is 64 wide chars)
        let mut names_buf = vec![0u16; count * 64];
        DeviceCapabilitiesW(
            wide_name.as_ptr(),
            std::ptr::null(),
            DC_PAPERNAMES,
            names_buf.as_mut_ptr(),
            std::ptr::null(),
        );

        // Get paper IDs (array of WORD = u16)
        let mut ids_buf = vec![0u16; count];
        DeviceCapabilitiesW(
            wide_name.as_ptr(),
            std::ptr::null(),
            DC_PAPERS,
            ids_buf.as_mut_ptr(),
            std::ptr::null(),
        );

        let mut result = Vec::new();
        for i in 0..count {
            let name_slice = &names_buf[i * 64..(i + 1) * 64];
            let end = name_slice.iter().position(|&c| c == 0).unwrap_or(64);
            let name = String::from_utf16_lossy(&name_slice[..end]);
            result.push((ids_buf[i] as i16, name));
        }

        Ok(result)
    }
}

/// Check if a printer with the given name exists by trying to open it.
#[cfg(target_os = "windows")]
fn win32_printer_exists(printer_name: &str) -> bool {
    use windows::Win32::Graphics::Printing::{OpenPrinterW, ClosePrinter};
    use windows::Win32::Foundation::HANDLE;
    use windows::core::PCWSTR;

    let wide_name = to_wide(printer_name);
    unsafe {
        let mut handle = HANDLE::default();
        let ok = OpenPrinterW(
            PCWSTR(wide_name.as_ptr()),
            &mut handle,
            None,
        ).is_ok();
        if ok {
            let _ = ClosePrinter(handle);
        }
        ok
    }
}

/// The name of the driver Windows uses for this printer queue (e.g. "DS-RX1"), whatever the
/// queue itself is called.
#[cfg(target_os = "windows")]
pub fn win32_driver_name(printer_name: &str) -> Option<String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Printing::{ClosePrinter, GetPrinterW, OpenPrinterW};
    use windows::core::PCWSTR;

    let wide_name = to_wide(printer_name);
    unsafe {
        let mut handle = HANDLE::default();
        OpenPrinterW(PCWSTR(wide_name.as_ptr()), &mut handle, None).ok()?;
        let mut needed = 0u32;
        let _ = GetPrinterW(handle, 2, None, &mut needed);
        let mut buf = vec![0u8; needed as usize];
        let ok = needed > 0 && GetPrinterW(handle, 2, Some(&mut buf), &mut needed).is_ok();
        let _ = ClosePrinter(handle);
        if !ok {
            return None;
        }
        // PRINTER_INFO_2W starts with pServerName, pPrinterName, pShareName, pPortName,
        // pDriverName: five wide-string pointers (the struct itself needs crate features this
        // app does not enable).
        let fields = buf.as_ptr() as *const *const u16;
        let driver = *fields.add(4);
        if driver.is_null() {
            return None;
        }
        PCWSTR(driver).to_string().ok()
    }
}

/// Whether the app may set the 2-inch cut in this printer's driver block itself.
///
/// Only for the DNP DS-RX1 driver, the one its block layout (dnp_devmode.rs) was read from.
/// That driver is built on Citizen's CSJ libraries, as other DNP / Citizen photo printers'
/// (the QW410 among them) may be, so a block that merely looks the same is not enough: the cut
/// could sit elsewhere in it. Every other printer cuts through a Print Setup or a "(CUT)" queue.
pub fn auto_cut_supported(driver_name: Option<&str>, devmode: Option<&[u8]>) -> bool {
    let is_ds_rx1 = driver_name.is_some_and(|d| d.to_uppercase().contains("DS-RX1"));
    is_ds_rx1 && devmode.is_some_and(|dm| crate::dnp_devmode::cut(dm).is_some())
}

/// The printer driver's default DEVMODE (public and private parts), as a print would start from.
#[cfg(target_os = "windows")]
pub fn win32_default_devmode(printer_name: &str) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{HANDLE, HWND};
    use windows::Win32::Graphics::Gdi::DEVMODEW;
    use windows::Win32::Graphics::Printing::{ClosePrinter, DocumentPropertiesW, OpenPrinterW};
    use windows::core::PCWSTR;

    let wide_name = to_wide(printer_name);
    unsafe {
        let mut handle = HANDLE::default();
        OpenPrinterW(PCWSTR(wide_name.as_ptr()), &mut handle, None).ok()?;
        let size = DocumentPropertiesW(HWND::default(), handle, PCWSTR(wide_name.as_ptr()), None, None, 0);
        let mut buf = vec![0u8; size.max(0) as usize];
        let res = if size > 0 {
            DocumentPropertiesW(
                HWND::default(), handle, PCWSTR(wide_name.as_ptr()),
                Some(buf.as_mut_ptr() as *mut DEVMODEW), None, 2, // DM_OUT_BUFFER
            )
        } else {
            -1
        };
        let _ = ClosePrinter(handle);
        (res >= 0).then_some(buf)
    }
}

/// v1's original way to cut: a second printer queue "{name} (CUT)" whose driver defaults cut
/// the sheet. For strips, switch to it when it exists; for whole sheets, step back from a
/// "(CUT)" queue to the base one. Used only when there is no Print Setup and the driver is not
/// a DS-RX1 — exactly what every print did before Print Setups.
#[cfg(target_os = "windows")]
fn legacy_cut_queue(printer_name: &str, needs_cut: bool) -> String {
    if needs_cut {
        let upper = printer_name.to_uppercase();
        if upper.contains("CUT") {
            // Already a CUT driver name
            log::info!("[Printer] Path: (CUT) queue — selected printer '{}' is already one", printer_name);
            printer_name.to_string()
        } else {
            // Try common CUT driver naming patterns seen on customer machines:
            // "DS-RX1 (CUT)", "DS-RX1 (Cut)", "DS-RX1 CUT", "DS-RX1 Cut"
            let candidates = [
                format!("{} (CUT)", printer_name),
                format!("{} (Cut)", printer_name),
                format!("{} CUT", printer_name),
                format!("{} Cut", printer_name),
            ];
            match candidates.iter().find(|c| win32_printer_exists(c)) {
                Some(cut_name) => {
                    log::info!("[Printer] Path: (CUT) queue — auto-switching to CUT driver: '{}'", cut_name);
                    cut_name.clone()
                }
                None => {
                    log::warn!(
                        "[Printer] Path: base printer — no Print Setup, not a DS-RX1 and no (CUT) queue for '{}': the strip prints uncut unless the driver's defaults cut",
                        printer_name
                    );
                    printer_name.to_string()
                }
            }
        }
    } else {
        // For no-cut: strip any CUT suffix to get base driver name
        let upper = printer_name.to_uppercase();
        let base_name = if upper.ends_with(" (CUT)") {
            printer_name[..printer_name.len() - 6].to_string()
        } else if upper.ends_with(" CUT") {
            printer_name[..printer_name.len() - 4].to_string()
        } else {
            printer_name.to_string()
        };
        if base_name != printer_name && win32_printer_exists(&base_name) {
            log::info!("[Printer] Path: base printer — using base (no-cut) driver: '{}'", base_name);
            base_name
        } else {
            log::info!("[Printer] Path: base printer '{}'", printer_name);
            printer_name.to_string()
        }
    }
}

/// The 4x6 sheet the Print Setup / DS-RX1 path prints on. "(6x4)" is the DS-RX1's real sheet;
/// its other papers ("PR (4x6)" comes first on the Windows 11 driver) are not honoured the same
/// way on every driver version.
fn pick_sheet(paper_sizes: &[(i16, String)]) -> Option<&(i16, String)> {
    paper_sizes
        .iter()
        .find(|(_, n)| n == "(6x4)")
        .or_else(|| pick_sheet_legacy(paper_sizes))
}

/// The paper v1 always picked: the first 4x6 / 6x4 that is not a cut paper, else any paper
/// that is not a cut paper.
fn pick_sheet_legacy(paper_sizes: &[(i16, String)]) -> Option<&(i16, String)> {
    paper_sizes
        .iter()
        .find(|(_, n)| {
            let lower = n.to_lowercase();
            (lower.contains("4x6") || lower.contains("6x4"))
                && !lower.contains("cut") && !lower.contains("2x6")
        })
        .or_else(|| {
            paper_sizes.iter().find(|(_, n)| {
                let lower = n.to_lowercase();
                !lower.contains("cut") && !lower.contains("2x6")
            })
        })
}

/// Puts this paper in the DEVMODE so the driver really uses it: the id, the form name (the
/// DS-RX1 driver picks its paper by name, not by id), and no stored length / width (they would
/// keep the driver on the sheet they describe, whatever was picked here).
#[cfg(target_os = "windows")]
fn set_sheet(dm: &mut windows::Win32::Graphics::Gdi::DEVMODEW, paper_id: i16, paper_name: &str) {
    use windows::Win32::Graphics::Gdi::*;
    dm.Anonymous1.Anonymous1.dmPaperSize = paper_id;
    dm.Anonymous1.Anonymous1.dmPaperLength = 0;
    dm.Anonymous1.Anonymous1.dmPaperWidth = 0;
    dm.dmFields |= DM_PAPERSIZE;
    let form: Vec<u16> = paper_name.encode_utf16().take(dm.dmFormName.len() - 1).collect();
    dm.dmFormName = [0; 32];
    dm.dmFormName[..form.len()].copy_from_slice(&form);
    dm.dmFields |= DM_FORMNAME;
    dm.dmFields = DEVMODE_FIELD_FLAGS(dm.dmFields.0 & !(DM_PAPERLENGTH.0 | DM_PAPERWIDTH.0));
}

/// Print an image using native Win32 GDI API.
/// No PowerShell, no popup windows, full control over paper size and orientation.
///
/// Where the cut (and the driver's other settings) come from, first that applies:
/// 1. a Print Setup saved from the admin menu for this printer and kind of sheet
///    (print_setup.rs) — its whole DEVMODE is used;
/// 2. a DNP DS-RX1 driver — the cut is set in the driver's own DEVMODE block (dnp_devmode.rs);
/// 3. v1's "{printer_name} (CUT)" queue for strips, if it exists;
/// 4. the selected printer as it is.
/// On a DS-RX1 the cut is set by the frame's kind on paths 1 and 2 alike; only path 1 changes the paper, orientation and fit.
#[cfg(target_os = "windows")]
fn win32_gdi_print(printer_name: &str, image_path: &str, frame_type: &str) -> Result<(), String> {
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::Graphics::Printing::{
        OpenPrinterW, ClosePrinter, DocumentPropertiesW,
    };
    use windows::Win32::Foundation::{HANDLE, HWND};
    use windows::core::PCWSTR;

    let needs_cut = frame_type == "2x6" || frame_type == "6x2";
    let is_landscape = frame_type == "6x4" || frame_type == "6x2";
    let kind = crate::print_setup::kind_for(frame_type);

    let default_dm = win32_default_devmode(printer_name);
    let setup = crate::print_setup::saved_devmode(printer_name, kind).and_then(|saved| {
        match default_dm.as_ref().map(|d| d.len()) {
            Some(len) if len == saved.len() => Some(saved),
            Some(len) => {
                log::warn!(
                    "[Printer] '{}' Print Setup ignored: made with another driver version ({} bytes, driver now {}); redo it in the admin menu",
                    kind, saved.len(), len
                );
                None
            }
            None => {
                log::warn!("[Printer] '{}' Print Setup ignored: could not read the driver's settings for '{}'", kind, printer_name);
                None
            }
        }
    });
    let driver_name = win32_driver_name(printer_name);
    let is_dnp = auto_cut_supported(driver_name.as_deref(), default_dm.as_deref());
    if !is_dnp && default_dm.as_deref().is_some_and(|dm| crate::dnp_devmode::cut(dm).is_some()) {
        log::warn!(
            "[Printer] '{}' (driver '{}') has a DNP-style settings block but is not a DS-RX1: the app leaves its cut alone",
            printer_name, driver_name.as_deref().unwrap_or("?")
        );
    }
    // Path 1 also prints on the whole 6x4 sheet whatever the stored preferences hold (ported
    // from v2 c17d151): staff opted in by saving a setup, and check the result as they do.
    // Paths 2-4 keep v1's paper pick, orientation and page fit, so the Paper Position every
    // DS-RX1 booth was calibrated with still lines up; a DS-RX1 only gets its cut flag set.
    let modern = setup.is_some();

    let actual_printer = if setup.is_some() {
        log::info!("[Printer] Path: saved '{}' Print Setup for '{}'", kind, printer_name);
        printer_name.to_string()
    } else if is_dnp {
        log::info!(
            "[Printer] Path: DS-RX1 driver on '{}' — 2-inch cut {} in its DEVMODE",
            printer_name, if needs_cut { "on" } else { "off" }
        );
        printer_name.to_string()
    } else {
        legacy_cut_queue(printer_name, needs_cut)
    };

    log::info!("[Printer] Actual printer for job: '{}'", actual_printer);

    let img = image::open(image_path)
        .map_err(|e| format!("Failed to open image for printing: {}", e))?;

    let wide_name = to_wide(&actual_printer);
    let wide_winspool = to_wide("WINSPOOL");

    unsafe {
        // 1. Open printer
        let mut printer_handle = HANDLE::default();
        OpenPrinterW(
            PCWSTR(wide_name.as_ptr()),
            &mut printer_handle,
            None,
        ).map_err(|e| format!("OpenPrinter failed: {}", e))?;

        // 2. Get DEVMODE buffer size
        let dm_size = DocumentPropertiesW(
            HWND::default(),
            printer_handle,
            PCWSTR(wide_name.as_ptr()),
            None,
            None,
            0,
        );

        if dm_size < 0 {
            let _ = ClosePrinter(printer_handle);
            return Err("DocumentProperties: failed to get DEVMODE size".into());
        }

        // 3. Get current DEVMODE
        let mut dm_buf = vec![0u8; dm_size as usize];

        let res = DocumentPropertiesW(
            HWND::default(),
            printer_handle,
            PCWSTR(wide_name.as_ptr()),
            Some(dm_buf.as_mut_ptr() as *mut DEVMODEW),
            None,
            2, // DM_OUT_BUFFER
        );

        if res < 0 {
            let _ = ClosePrinter(printer_handle);
            return Err("DocumentProperties: failed to get DEVMODE".into());
        }

        // The saved setup replaces the defaults whole; the paper, scale, resolution and
        // orientation are still set below.
        if let Some(saved) = &setup {
            if saved.len() == dm_buf.len() {
                dm_buf.copy_from_slice(saved);
            } else {
                log::warn!("[Printer] Print Setup no longer fits the driver's DEVMODE; using the driver's defaults");
            }
        }

        // 4. Find and set paper size
        let paper_sizes = win32_get_paper_sizes(&actual_printer)?;
        log::info!("[Printer] frame_type=\"{}\" needs_cut={} is_landscape={}", frame_type, needs_cut, is_landscape);
        log::info!("[Printer] Available paper sizes for '{}' ({} found):", actual_printer, paper_sizes.len());
        for (id, name) in &paper_sizes {
            log::info!("[Printer]   id={} name=\"{}\"", id, name);
        }

        // Always select 4x6 (or 6x4) paper size — even for cut frames.
        // The cut (Print Setup, DS-RX1 block or CUT driver) splits the full 4x6 sheet.
        let selected = if modern { pick_sheet(&paper_sizes) } else { pick_sheet_legacy(&paper_sizes) };
        let dnp_devmode_in_use = modern && crate::dnp_devmode::cut(&dm_buf).is_some();

        {
            let dm = &mut *(dm_buf.as_mut_ptr() as *mut DEVMODEW);
            match selected {
                Some((paper_id, paper_name)) if modern => {
                    set_sheet(dm, *paper_id, paper_name);
                    log::info!("[Printer] Selected paper: \"{}\" (id={})", paper_name, paper_id);
                }
                Some((paper_id, paper_name)) => {
                    dm.Anonymous1.Anonymous1.dmPaperSize = *paper_id;
                    dm.dmFields |= DM_PAPERSIZE;
                    log::info!("[Printer] Selected paper: \"{}\" (id={})", paper_name, paper_id);
                }
                None => {
                    log::warn!("[Printer] No matching paper for frame_type={}, using driver default", frame_type);
                }
            }

            if modern {
                dm.Anonymous1.Anonymous1.dmScale = 100;
                dm.dmFields |= DM_SCALE;
                if dnp_devmode_in_use {
                    // Printing Preferences may hold 600 dpi; the pictures are made for 300.
                    dm.Anonymous1.Anonymous1.dmPrintQuality = 300;
                    dm.dmYResolution = 300;
                    dm.dmFields |= DM_PRINTQUALITY | DM_YRESOLUTION;
                }
            }
        }

        // 5. A device context. Path 1 (saved setup): the sheet must have the picture's shape —
        // portrait first, landscape when the driver's page comes out the other way round.
        // Paths 2-4: the orientation follows the frame type, as before.
        let picture = (img.width(), img.height());
        let orientations: &[i16] = if modern {
            &[1, 2]
        } else if is_landscape {
            &[2]
        } else {
            &[1]
        };
        let mut made = None;
        for &orientation in orientations {
            let mut input = dm_buf.clone();
            let in_dm = input.as_mut_ptr() as *mut DEVMODEW;
            (*in_dm).Anonymous1.Anonymous1.dmOrientation = orientation;
            (*in_dm).dmFields |= DM_ORIENTATION;
            let mut merged = vec![0u8; input.len()];
            let res = DocumentPropertiesW(
                HWND::default(),
                printer_handle,
                PCWSTR(wide_name.as_ptr()),
                Some(merged.as_mut_ptr() as *mut DEVMODEW),
                Some(in_dm as *const _),
                10, // DM_IN_BUFFER(8) | DM_OUT_BUFFER(2)
            );
            if res < 0 {
                log::warn!("[Printer] DocumentProperties merge failed; using the DEVMODE as built");
                merged = input;
            }

            // After the driver's merge, so nothing resets it: a DS-RX1 cuts by this frame's
            // kind, whatever a Print Setup was saved with (paths 1 and 2; a no-op elsewhere).
            if is_dnp && crate::dnp_devmode::set_cut(&mut merged, needs_cut) {
                log::info!("[Printer] DS-RX1 2-inch cut: {}", if needs_cut { "on" } else { "off" });
            }

            let hdc = CreateDCW(
                PCWSTR(wide_winspool.as_ptr()),
                PCWSTR(wide_name.as_ptr()),
                PCWSTR::null(),
                Some(merged.as_ptr() as *const DEVMODEW),
            );
            if hdc.is_invalid() {
                continue;
            }
            let sheet = (GetDeviceCaps(hdc, PHYSICALWIDTH), GetDeviceCaps(hdc, PHYSICALHEIGHT));
            log::info!("[Printer] Orientation {}: sheet {}x{}", orientation, sheet.0, sheet.1);
            if let Some((old, _)) = made.replace((hdc, merged)) {
                let _ = DeleteDC(old);
            }
            if sheet_fits(sheet, picture) {
                break;
            }
        }
        let _ = ClosePrinter(printer_handle);
        // The DEVMODE stays alive until the DC is gone.
        let Some((hdc, _devmode)) = made else {
            return Err("CreateDC failed".into());
        };

        // 6. The printable page, the whole sheet and where the page sits on the sheet
        let page = (GetDeviceCaps(hdc, HORZRES), GetDeviceCaps(hdc, VERTRES));
        let sheet = (GetDeviceCaps(hdc, PHYSICALWIDTH), GetDeviceCaps(hdc, PHYSICALHEIGHT));
        let offset = (GetDeviceCaps(hdc, PHYSICALOFFSETX), GetDeviceCaps(hdc, PHYSICALOFFSETY));
        log::info!("[Printer] Page: {}x{} device units, sheet {}x{}, page at ({},{})",
            page.0, page.1, sheet.0, sheet.1, offset.0, offset.1);
        if modern {
            if page != sheet {
                log::warn!("[Printer] The printable page is smaller than the sheet (Border on in Printing Preferences?): the picture's edges are cut off");
            }
            if !sheet_fits(sheet, picture) {
                log::warn!("[Printer] No orientation gives a sheet the picture's shape; it prints smaller");
            }
        }

        // 7. Convert the image to BGRA bottom-up (Windows bitmap format)
        let rgba = img.to_rgba8();
        let (img_w, img_h) = (rgba.width(), rgba.height());
        let raw = rgba.as_raw();
        let stride = (img_w * 4) as usize;
        let mut bgra = vec![0u8; stride * img_h as usize];
        for y in 0..img_h as usize {
            let src_row = y * stride;
            let dst_row = (img_h as usize - 1 - y) * stride;
            for x in 0..img_w as usize {
                let si = src_row + x * 4;
                let di = dst_row + x * 4;
                bgra[di]     = raw[si + 2]; // B
                bgra[di + 1] = raw[si + 1]; // G
                bgra[di + 2] = raw[si];     // R
                bgra[di + 3] = raw[si + 3]; // A
            }
        }

        // 8. Print
        let doc_name = to_wide("Bonio Booth Print");
        let doc_info = print_ffi::DOCINFOW {
            cb_size: std::mem::size_of::<print_ffi::DOCINFOW>() as i32,
            doc_name: doc_name.as_ptr(),
            output: std::ptr::null(),
            datatype: std::ptr::null(),
            fw_type: 0,
        };

        // Extract raw isize handle for FFI calls
        // HDC -> isize (repr(transparent))
        let raw_hdc: isize = std::mem::transmute_copy(&hdc);

        if print_ffi::StartDocW(raw_hdc, &doc_info) <= 0 {
            let _ = DeleteDC(hdc);
            return Err("StartDoc failed".into());
        }

        if print_ffi::StartPage(raw_hdc) <= 0 {
            print_ffi::EndDoc(raw_hdc);
            let _ = DeleteDC(hdc);
            return Err("StartPage failed".into());
        }

        SetStretchBltMode(hdc, HALFTONE);

        // Fit image preserving aspect ratio, centered: on the whole sheet for path 1
        // (so Border does not shrink it), on the printable page for paths 2-4 (as before).
        let (dst_x, dst_y, dst_w, dst_h) = if modern {
            place_on_sheet(sheet, offset, (img_w, img_h))
        } else {
            place_on_sheet(page, (0, 0), (img_w, img_h))
        };
        log::info!(
            "[Printer] Scale mode (needs_cut={}, fit to {}): image {}x{}, draw at ({},{}) size {}x{}",
            needs_cut, if modern { "sheet" } else { "page" }, img_w, img_h, dst_x, dst_y, dst_w, dst_h
        );

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: img_w as i32,
                biHeight: img_h as i32,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD::default()],
        };

        StretchDIBits(
            hdc,
            dst_x, dst_y, dst_w, dst_h,
            0, 0, img_w as i32, img_h as i32,
            Some(bgra.as_ptr() as *const _),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );

        print_ffi::EndPage(raw_hdc);
        print_ffi::EndDoc(raw_hdc);
        let _ = DeleteDC(hdc);

        log::info!("[Printer] Print job sent successfully via Win32 GDI");
        Ok(())
    }
}

/// Whether a sheet has the picture's shape (both landscape, or both not).
fn sheet_fits(sheet: (i32, i32), picture: (u32, u32)) -> bool {
    (sheet.0 > sheet.1) == (picture.0 > picture.1)
}

/// Where to draw a picture, in page units, so it fills the area (aspect kept, centered).
/// `offset` is where the printable page starts on that area.
fn place_on_sheet(sheet: (i32, i32), offset: (i32, i32), picture: (u32, u32)) -> (i32, i32, i32, i32) {
    let (pw, ph) = (picture.0 as f64, picture.1 as f64);
    let scale = (sheet.0 as f64 / pw).min(sheet.1 as f64 / ph);
    let (w, h) = ((pw * scale).round() as i32, (ph * scale).round() as i32);
    ((sheet.0 - w) / 2 - offset.0, (sheet.1 - h) / 2 - offset.1, w, h)
}

/// The printer's own Printing Preferences window (the driver's dialog), owned by `owner`,
/// showing `start` when it fits this driver, else the defaults on the 4x6 sheet, portrait.
/// Some(the whole DEVMODE) on OK, None on Cancel. Blocks until the window closes.
#[cfg(target_os = "windows")]
pub fn prompt_devmode(printer_name: &str, owner: isize, start: Option<&[u8]>) -> Result<Option<Vec<u8>>, String> {
    use windows::Win32::Foundation::{HANDLE, HWND};
    use windows::Win32::Graphics::Gdi::{DEVMODEW, DM_ORIENTATION};
    use windows::Win32::Graphics::Printing::{ClosePrinter, DocumentPropertiesW, OpenPrinterW};
    use windows::core::PCWSTR;

    const DM_OUT_BUFFER: u32 = 2;
    const DM_IN_PROMPT: u32 = 4;
    const DM_IN_BUFFER: u32 = 8;
    const IDOK: i32 = 1;

    let wide_name = to_wide(printer_name);
    unsafe {
        let mut handle = HANDLE::default();
        OpenPrinterW(PCWSTR(wide_name.as_ptr()), &mut handle, None)
            .map_err(|e| format!("OpenPrinter failed: {e}"))?;
        let close = |h| { let _ = ClosePrinter(h); };

        let size = DocumentPropertiesW(HWND::default(), handle, PCWSTR(wide_name.as_ptr()), None, None, 0);
        if size <= 0 {
            close(handle);
            return Err("DocumentProperties: failed to get DEVMODE size".into());
        }
        let mut input = vec![0u8; size as usize];
        let res = DocumentPropertiesW(
            HWND::default(), handle, PCWSTR(wide_name.as_ptr()),
            Some(input.as_mut_ptr() as *mut DEVMODEW), None, DM_OUT_BUFFER,
        );
        if res < 0 {
            close(handle);
            return Err("DocumentProperties: failed to get DEVMODE".into());
        }
        match start {
            Some(saved) if saved.len() == input.len() => input.copy_from_slice(saved),
            _ => {
                // First setup: the sheet the booth prints on, so staff only change the cut.
                let papers = match win32_get_paper_sizes(printer_name) {
                    Ok(p) => p,
                    Err(e) => {
                        close(handle);
                        return Err(e);
                    }
                };
                let dm = &mut *(input.as_mut_ptr() as *mut DEVMODEW);
                if let Some((id, name)) = pick_sheet(&papers) {
                    set_sheet(dm, *id, name);
                }
                dm.Anonymous1.Anonymous1.dmOrientation = 1;
                dm.dmFields |= DM_ORIENTATION;
            }
        }

        let mut output = vec![0u8; size as usize];
        let answer = DocumentPropertiesW(
            HWND(owner as *mut _), handle, PCWSTR(wide_name.as_ptr()),
            Some(output.as_mut_ptr() as *mut DEVMODEW),
            Some(input.as_ptr() as *const DEVMODEW),
            DM_IN_PROMPT | DM_IN_BUFFER | DM_OUT_BUFFER,
        );
        close(handle);
        if answer < 0 {
            return Err("the printer's settings window could not open".into());
        }
        Ok((answer == IDOK).then_some(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sheet_shape_matches_the_picture() {
        assert!(sheet_fits((1240, 1844), (1200, 1800)));
        assert!(sheet_fits((1844, 1240), (1800, 1200)));
        assert!(!sheet_fits((1844, 1240), (1200, 1800)));
        assert!(!sheet_fits((1240, 1844), (1800, 1200)));
    }

    #[test]
    fn a_picture_fills_the_sheet() {
        assert_eq!(place_on_sheet((1240, 1844), (0, 0), (1200, 1800)), (5, 0, 1229, 1844));
    }

    #[test]
    fn a_border_does_not_shrink_the_picture() {
        // Border on: page 1724x1120 at (60,60) on a 1844x1240 sheet. Same size, moved back.
        assert_eq!(place_on_sheet((1844, 1240), (60, 60), (1800, 1200)), (-60, -55, 1844, 1229));
    }

    fn papers(names: &[&str]) -> Vec<(i16, String)> {
        names.iter().enumerate().map(|(i, n)| (i as i16 + 1, n.to_string())).collect()
    }

    #[test]
    fn the_setup_path_prefers_the_ds_rx1_sheet() {
        let p = papers(&["PR (4x6)", "PR (2x6) Cut", "(6x4)"]);
        assert_eq!(pick_sheet(&p).map(|(_, n)| n.as_str()), Some("(6x4)"));
        assert_eq!(pick_sheet_legacy(&p).map(|(_, n)| n.as_str()), Some("PR (4x6)"));
    }

    #[test]
    fn other_printers_get_the_same_paper_as_before() {
        let p = papers(&["Letter", "4x6 Cut", "4x6"]);
        assert_eq!(pick_sheet(&p), pick_sheet_legacy(&p));
        assert_eq!(pick_sheet(&p).map(|(_, n)| n.as_str()), Some("4x6"));
    }
}

/// Create a Command that hides the console window on Windows
fn hidden_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PrinterInfo {
    pub name: String,
    pub status: String,
    pub is_online: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DslrCameraInfo {
    pub name: String,
    pub device_id: String,
}

#[tauri::command]
pub async fn list_dslr_cameras() -> Result<Vec<DslrCameraInfo>, String> {
    // Use PowerShell to detect imaging devices (PTP cameras, DSLRs)
    let ps_cmd = r#"
        $devices = @()
        # Check PnP Image class devices (cameras in PTP mode)
        try {
            $imgDevices = Get-PnpDevice -Class Image -Status OK -ErrorAction SilentlyContinue
            foreach ($d in $imgDevices) {
                $devices += [PSCustomObject]@{
                    Name = $d.FriendlyName
                    DeviceId = $d.InstanceId
                }
            }
        } catch {}
        # Check WPD devices as fallback (cameras sometimes show here)
        try {
            $wpdDevices = Get-PnpDevice -Class WPD -Status OK -ErrorAction SilentlyContinue
            foreach ($d in $wpdDevices) {
                if ($d.FriendlyName -notlike '*Phone*' -and $d.FriendlyName -notlike '*MTP*') {
                    $devices += [PSCustomObject]@{
                        Name = $d.FriendlyName
                        DeviceId = $d.InstanceId
                    }
                }
            }
        } catch {}
        if ($devices.Count -eq 0) { "[]" } else { $devices | ConvertTo-Json }
    "#;

    let output = hidden_command("powershell")
        .args(&["-NoProfile", "-Command", ps_cmd])
        .output()
        .map_err(|e| format!("Failed to list DSLR cameras: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    if stdout.trim().is_empty() || stdout.trim() == "[]" {
        return Ok(vec![]);
    }

    let parsed: serde_json::Value =
        serde_json::from_str(&stdout.trim()).map_err(|e| format!("Parse error: {}", e))?;

    let devices_array = if parsed.is_array() {
        parsed.as_array().unwrap().clone()
    } else {
        vec![parsed]
    };

    let cameras: Vec<DslrCameraInfo> = devices_array
        .iter()
        .map(|d| DslrCameraInfo {
            name: d.get("Name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
            device_id: d.get("DeviceId").and_then(|n| n.as_str()).unwrap_or("").to_string(),
        })
        .filter(|c| !c.name.is_empty())
        .collect();

    Ok(cameras)
}

#[tauri::command]
pub async fn get_printers() -> Result<Vec<PrinterInfo>, String> {
    // Use Win32_Printer (WMI/CIM) instead of Get-Printer cmdlet.
    // Win32_Printer reflects physical USB disconnect much faster than Get-Printer.
    // WorkOffline from Get-Printer often stays false even after USB unplug.
    //
    // We also cross-check with Get-PnpDevice for USB printers —
    // if the USB device is physically gone, mark the printer as offline
    // regardless of what WMI reports.
    let ps_cmd = r#"
        $printers = Get-CimInstance Win32_Printer | Select-Object Name,
            @{N='PrinterStatus';E={$_.PrinterState}},
            WorkOffline
        # Get list of currently connected USB printer PnP devices
        $usbPrinters = @()
        try {
            $pnp = Get-PnpDevice -Class Printer -Status OK -ErrorAction SilentlyContinue
            foreach ($d in $pnp) { $usbPrinters += $d.FriendlyName }
        } catch {}
        # Build result: mark USB printers as offline if PnP device is gone
        $result = @()
        foreach ($p in $printers) {
            $portInfo = Get-PrinterPort -Name (Get-Printer -Name $p.Name -ErrorAction SilentlyContinue).PortName -ErrorAction SilentlyContinue
            $isUsb = $false
            if ($portInfo -and $portInfo.Description -like '*USB*') { $isUsb = $true }
            # For USB printers: cross-check with PnP device list
            $pnpConnected = $true
            if ($isUsb) {
                $pnpConnected = $usbPrinters -contains $p.Name
            }
            $result += [PSCustomObject]@{
                Name = $p.Name
                PrinterStatus = $p.PrinterStatus
                WorkOffline = $p.WorkOffline
                PnpConnected = $pnpConnected
                IsUsb = $isUsb
            }
        }
        if ($result.Count -eq 0) { "[]" } else { $result | ConvertTo-Json }
    "#;

    let output = hidden_command("powershell")
        .args(&["-NoProfile", "-Command", ps_cmd])
        .output()
        .map_err(|e| format!("Failed to get printers: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    if stdout.trim().is_empty() || stdout.trim() == "[]" {
        return Ok(vec![]);
    }

    let parsed: serde_json::Value =
        serde_json::from_str(&stdout.trim()).map_err(|e| format!("Parse error: {}", e))?;

    let printers_array = if parsed.is_array() {
        parsed.as_array().unwrap().clone()
    } else {
        vec![parsed]
    };

    let printers: Vec<PrinterInfo> = printers_array
        .iter()
        .map(|p| {
            let name = p
                .get("Name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let status_num = p
                .get("PrinterStatus")
                .and_then(|s| s.as_u64())
                .unwrap_or(0);
            let work_offline = p
                .get("WorkOffline")
                .and_then(|w| w.as_bool())
                .unwrap_or(false);
            let pnp_connected = p
                .get("PnpConnected")
                .and_then(|w| w.as_bool())
                .unwrap_or(true);
            let is_usb = p
                .get("IsUsb")
                .and_then(|w| w.as_bool())
                .unwrap_or(false);

            let status = match status_num {
                0 => "Normal".to_string(),
                1 => "Paused".to_string(),
                2 => "Error".to_string(),
                3 => "Deleting".to_string(),
                4 => "PaperJam".to_string(),
                5 => "PaperOut".to_string(),
                _ => format!("Unknown({})", status_num),
            };

            // Printer is online only if:
            // 1. Not marked as WorkOffline
            // 2. Status is Normal (0), Printing (1024), Processing (128), or Busy (10)
            //    (Win32_Printer.PrinterState values: 0=Idle, 1=Paused, 2=Error, 3=Deleting, 4=PaperJam, 5=PaperOut)
            //    Common active states: 1024 (Printing), 128 (Processing)
            // 3. For USB printers: PnP device must be physically present
            //
            // We treat 0 (Normal) and specific active states as "Online".
            // We treat Error(2), PaperJam(4), PaperOut(5) as "Offline/Error".
            let is_online = !work_offline
                && (status_num == 0 || status_num == 1024 || status_num == 128 || status_num == 10)
                && (!is_usb || pnp_connected);

            PrinterInfo {
                name,
                is_online,
                status,
            }
        })
        .collect();

    Ok(printers)
}

#[tauri::command]
pub async fn check_printer_status(printer_name: String) -> Result<PrinterInfo, String> {
    // Use same detection logic as get_printers: WMI + PnP cross-check
    let ps_cmd = format!(
        r#"
        $p = Get-CimInstance Win32_Printer -Filter "Name='{}'" | Select-Object Name, @{{N='PrinterStatus';E={{$_.PrinterState}}}}, WorkOffline
        if (-not $p) {{ Write-Output ''; exit }}
        $portInfo = Get-PrinterPort -Name (Get-Printer -Name '{}' -ErrorAction SilentlyContinue).PortName -ErrorAction SilentlyContinue
        $isUsb = $false
        if ($portInfo -and $portInfo.Description -like '*USB*') {{ $isUsb = $true }}
        $pnpConnected = $true
        if ($isUsb) {{
            $pnp = @()
            try {{ $pnp = Get-PnpDevice -Class Printer -Status OK -ErrorAction SilentlyContinue | ForEach-Object {{ $_.FriendlyName }} }} catch {{}}
            $pnpConnected = $pnp -contains $p.Name
        }}
        [PSCustomObject]@{{
            Name = $p.Name
            PrinterStatus = $p.PrinterStatus
            WorkOffline = $p.WorkOffline
            PnpConnected = $pnpConnected
            IsUsb = $isUsb
        }} | ConvertTo-Json
        "#,
        printer_name.replace('\'', "''"),
        printer_name.replace('\'', "''")
    );

    let output = hidden_command("powershell")
        .args(&["-NoProfile", "-Command", &ps_cmd])
        .output()
        .map_err(|e| format!("Failed to check printer: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    if stdout.trim().is_empty() {
        return Err(format!("Printer '{}' not found", printer_name));
    }

    let parsed: serde_json::Value =
        serde_json::from_str(&stdout.trim()).map_err(|e| format!("Parse error: {}", e))?;

    let name = parsed
        .get("Name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let status_num = parsed
        .get("PrinterStatus")
        .and_then(|s| s.as_u64())
        .unwrap_or(0);
    let work_offline = parsed
        .get("WorkOffline")
        .and_then(|w| w.as_bool())
        .unwrap_or(false);
    let pnp_connected = parsed
        .get("PnpConnected")
        .and_then(|w| w.as_bool())
        .unwrap_or(true);
    let is_usb = parsed
        .get("IsUsb")
        .and_then(|w| w.as_bool())
        .unwrap_or(false);

    let status = match status_num {
        0 => "Normal".to_string(),
        1 => "Paused".to_string(),
        2 => "Error".to_string(),
        _ => format!("Unknown({})", status_num),
    };

    Ok(PrinterInfo {
        name,
        is_online: !work_offline && status_num == 0 && (!is_usb || pnp_connected),
        status,
    })
}

#[tauri::command]
pub async fn print_photo(
    image_path: String,
    printer_name: String,
    frame_type: String,
    scale: Option<f64>,
    vertical_offset: Option<f64>,
    horizontal_offset: Option<f64>,
    _is_landscape: Option<bool>,
) -> Result<bool, String> {
    let scale_val = scale.unwrap_or(100.0);
    let vert_val = vertical_offset.unwrap_or(0.0);
    let horiz_val = horizontal_offset.unwrap_or(0.0);

    // Load original image (auto-detect format from content, not extension)
    let mut img = {
        let reader = image::ImageReader::open(&image_path)
            .map_err(|e| format!("Failed to open image file: {}", e))?
            .with_guessed_format()
            .map_err(|e| format!("Failed to guess image format: {}", e))?;
        reader.decode()
            .map_err(|e| format!("Failed to decode image: {}", e))?
    };

    // For cut frames: duplicate image onto full 4x6 paper BEFORE applying scale/offset.
    // This matches the old app's behavior where duplication happened in the frontend.
    //
    // IMPORTANT (idempotent dup): ตั้งแต่ compose_frame ฝั่ง frontend/backend เริ่ม
    // ผลิตภาพ 4x6 duplicate มาให้แล้วตั้งแต่ต้น (ดู image_processing.rs::compose_frame),
    // ที่นี่จึงต้องตรวจ ASPECT RATIO ของภาพจริงที่ decode มา แทนที่จะเชื่อ frame_type string
    // เฉยๆ — ป้องกัน double-duplicate (ภาพถูก dup ซ้ำอีกรอบตอนปริ้น).
    //   - ภาพสูงแคบ (w/h < 0.5) ยังเป็น 2x6 เดี่ยว (เช่น reprint ภาพเก่า) -> dup แนวนอน
    //   - ภาพกว้าง (w/h > 2.0) ยังเป็น 6x2 เดี่ยว -> dup แนวตั้ง
    //   - ภาพใกล้เคียง 4x6 อยู่แล้ว (ratio ~0.67, มาจาก compose_frame ที่ dup มาแล้ว) -> ข้าม
    let needs_cut_dup = frame_type == "2x6" || frame_type == "6x2";
    if needs_cut_dup {
        let w = img.width();
        let h = img.height();
        let ratio = w as f64 / h as f64;

        if ratio < 0.5 {
            // ภาพยังเป็น 2x6 เดี่ยว (สูงแคบ) -> duplicate ซ้าย-ขวา เป็น 4x6
            let canvas_w = w * 2;
            log::info!(
                "[Printer] 2x6 dup (ratio={:.3} < 0.5, single image): img {}x{}, canvas {}x{}",
                ratio, w, h, canvas_w, h
            );
            let mut canvas = image::RgbaImage::from_pixel(canvas_w, h, image::Rgba([255, 255, 255, 255]));
            image::imageops::overlay(&mut canvas, &img.to_rgba8(), 0, 0);
            image::imageops::overlay(&mut canvas, &img.to_rgba8(), w as i64, 0);
            img = image::DynamicImage::ImageRgba8(canvas);
        } else if ratio > 2.0 {
            // ภาพยังเป็น 6x2 เดี่ยว (กว้าง) -> duplicate บน-ล่าง เป็น 4x6
            let canvas_h = h * 2;
            log::info!(
                "[Printer] 6x2 dup (ratio={:.3} > 2.0, single image): img {}x{}, canvas {}x{}",
                ratio, w, h, w, canvas_h
            );
            let mut canvas = image::RgbaImage::from_pixel(w, canvas_h, image::Rgba([255, 255, 255, 255]));
            image::imageops::overlay(&mut canvas, &img.to_rgba8(), 0, 0);
            image::imageops::overlay(&mut canvas, &img.to_rgba8(), 0, h as i64);
            img = image::DynamicImage::ImageRgba8(canvas);
        } else {
            // ภาพเป็น 4x6 อยู่แล้ว (compose_frame dup มาแล้ว) -> ข้าม ไม่ dup ซ้ำ
            log::info!(
                "[Printer] skip dup (ratio={:.3}, already 4x6-like): img {}x{} — already duplicated upstream",
                ratio, w, h
            );
        }
    }

    let original_width = img.width();
    let original_height = img.height();

    // Apply scale: zoom content within fixed output dimensions
    let scale_factor = scale_val / 100.0;

    let scaled_w = (original_width as f64 * scale_factor) as u32;
    let scaled_h = (original_height as f64 * scale_factor) as u32;

    let processed: image::DynamicImage = if scale_factor < 1.0 {
        // Zoom out: shrink content, white padding
        let resized = img.resize_exact(scaled_w, scaled_h, image::imageops::FilterType::Lanczos3);

        let pad_h = ((original_width as f64 - scaled_w as f64) / 2.0) as i64;
        let pad_v = ((original_height as f64 - scaled_h as f64) / 2.0) as i64;

        let mut canvas = image::RgbaImage::from_pixel(
            original_width,
            original_height,
            image::Rgba([255, 255, 255, 255]),
        );

        let paste_x = (pad_h as f64 + horiz_val).max(0.0) as u32;
        let paste_y = (pad_v as f64 + vert_val).max(0.0) as u32;

        image::imageops::overlay(&mut canvas, &resized.to_rgba8(), paste_x as i64, paste_y as i64);
        image::DynamicImage::ImageRgba8(canvas)
    } else if scale_factor > 1.0 {
        // Zoom in: enlarge content, crop center
        let resized = img.resize_exact(scaled_w, scaled_h, image::imageops::FilterType::Lanczos3);

        let crop_x = (((scaled_w as f64 - original_width as f64) / 2.0) - horiz_val)
            .max(0.0)
            .min((scaled_w - original_width) as f64) as u32;
        let crop_y = (((scaled_h as f64 - original_height as f64) / 2.0) - vert_val)
            .max(0.0)
            .min((scaled_h - original_height) as f64) as u32;

        resized.crop_imm(crop_x, crop_y, original_width, original_height)
    } else {
        // scale = 100%, just apply offset if any
        if horiz_val.abs() > 0.1 || vert_val.abs() > 0.1 {
            let mut canvas = image::RgbaImage::from_pixel(
                original_width,
                original_height,
                image::Rgba([255, 255, 255, 255]),
            );
            image::imageops::overlay(
                &mut canvas,
                &img.to_rgba8(),
                horiz_val as i64,
                vert_val as i64,
            );
            image::DynamicImage::ImageRgba8(canvas)
        } else {
            img
        }
    };

    let final_image = processed;

    // Save final image to temp PNG
    let temp_dir = std::env::temp_dir().join("bonio-booth");
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("Failed to create temp dir: {}", e))?;
    let temp_path = temp_dir.join("print-processed.png");
    final_image
        .save(&temp_path)
        .map_err(|e| format!("Failed to save processed image: {}", e))?;

    let temp_path_str = temp_path.to_string_lossy().to_string();

    // Print using native Win32 GDI API - no PowerShell, no popup windows
    #[cfg(target_os = "windows")]
    {
        win32_gdi_print(&printer_name, &temp_path_str, &frame_type)
            .map(|_| true)
    }

    #[cfg(not(target_os = "windows"))]
    {
        let output = hidden_command("lpr")
            .args(&["-P", &printer_name, &temp_path_str])
            .output()
            .map_err(|e| format!("Print failed: {}", e))?;

        if output.status.success() {
            Ok(true)
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!("Print error: {}", stderr))
        }
    }
}

#[tauri::command]
pub async fn print_test_photo(
    app: tauri::AppHandle,
    printer_name: String,
    scale: f64,
    vertical_offset: f64,
    horizontal_offset: f64,
    frame_type: String,
) -> Result<bool, String> {
    // Find test.jpg - check multiple possible locations
    let test_image_path = {
        let mut found_path: Option<String> = None;
        let mut searched: Vec<String> = Vec::new();

        // Helper: check a path and track it
        let mut try_path = |p: std::path::PathBuf| -> bool {
            let exists = p.exists();
            searched.push(format!("{} ({})", p.to_string_lossy(), if exists { "FOUND" } else { "not found" }));
            if exists && found_path.is_none() {
                found_path = Some(p.to_string_lossy().to_string());
            }
            exists
        };

        // File name pattern: "Print test {frame_type}.png" e.g. "Print test 4x6.png"
        let test_filename = format!("Print test {}.png", frame_type);

        // 1. Resource directory (Tauri bundled)
        if let Ok(resource_dir) = app.path().resource_dir() {
            try_path(resource_dir.join(&test_filename));
        }

        // 2. Next to executable
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(exe_dir) = exe_path.parent() {
                try_path(exe_dir.join(&test_filename));
                // NSIS _up_ directory
                try_path(exe_dir.join("_up_").join(&test_filename));
                // Dev mode: walk up to project root
                let mut dir = exe_dir.to_path_buf();
                for _ in 0..5 {
                    if let Some(parent) = dir.parent() {
                        dir = parent.to_path_buf();
                        try_path(dir.join("public").join(&test_filename));
                        try_path(dir.join(&test_filename));
                    } else {
                        break;
                    }
                }
            }
        }

        // 3. CWD
        if let Ok(cwd) = std::env::current_dir() {
            try_path(cwd.join(&test_filename));
            try_path(cwd.join("public").join(&test_filename));
        }

        // Log all searched paths for debugging
        let search_log = searched.join("\n  ");
        if found_path.is_some() {
            log::info!("[Printer] test.jpg search:\n  {}", search_log);
        }

        found_path.ok_or_else(|| {
            let msg = format!("{} not found. Searched paths:\n  {}", test_filename, search_log);
            error!("[Printer] {}", msg);
            msg
        })?
    };

    let is_landscape = frame_type == "6x4" || frame_type == "6x2";

    print_photo(
        test_image_path,
        printer_name,
        frame_type,
        Some(scale),
        Some(vertical_offset),
        Some(horizontal_offset),
        Some(is_landscape),
    )
    .await
}

/// ลด paper level ที่หลังบ้าน ใช้เส้นเดียวกับ bonio-booth: POST /api/machines-public/paper-level/reduce
#[tauri::command]
pub async fn reduce_paper_level(
    state: tauri::State<'_, crate::api::AppState>,
    copies: i32,
) -> Result<crate::api::ApiResponse, String> {
    let machine_id = state.machine_id.lock().unwrap().clone();
    let machine_port = state.machine_port.lock().unwrap().clone();
    let client = &state.http_client;
    let url = format!("{}/api/machines-public/paper-level/reduce", crate::api::API_BASE_URL);

    let res = client
        .post(&url)
        .header("X-Machine-Id", &machine_id)
        .header("X-Machine-Port", &machine_port)
        .query(&[("machineId", &machine_id)])
        .json(&serde_json::json!({ "reduceBy": copies }))
        .send()
        .await
        .map_err(|e| format!("Request error: {}", e))?;

    let status = res.status();
    let body: serde_json::Value = res.json().await.map_err(|e| format!("Parse error: {}", e))?;

    Ok(crate::api::ApiResponse {
        success: status.is_success(),
        data: Some(body),
        error: if !status.is_success() {
            Some(format!("Status: {}", status))
        } else {
            None
        },
    })
}

/// Get available paper sizes for a specific printer (for debugging and UI)
#[tauri::command]
pub async fn get_printer_paper_sizes(printer_name: String) -> Result<Vec<String>, String> {
    #[cfg(target_os = "windows")]
    {
        let paper_sizes = win32_get_paper_sizes(&printer_name)?;
        Ok(paper_sizes.iter().map(|(id, name)| format!("{} (id={})", name, id)).collect())
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = printer_name;
        Ok(vec!["Paper size query not supported on this platform".to_string()])
    }
}

#[cfg(test)]
mod auto_cut_tests {
    use super::auto_cut_supported;

    /// A DEVMODE with a DS-RX1-style "TFSM" block (see dnp_devmode.rs).
    fn devmode_with_block() -> Vec<u8> {
        let public = 0xDCusize;
        let mut dm = vec![0u8; public];
        dm[0x44..0x46].copy_from_slice(&(public as u16).to_le_bytes());
        dm[0x46..0x48].copy_from_slice(&(0x7Cu16).to_le_bytes());
        let mut block = vec![0u8; 0x7C];
        block[..4].copy_from_slice(&0x7Cu32.to_le_bytes());
        block[4..8].copy_from_slice(b"TFSM");
        dm.extend(block);
        dm
    }

    #[test]
    fn only_the_ds_rx1_driver_gets_auto_cut() {
        let dm = devmode_with_block();
        assert!(auto_cut_supported(Some("DS-RX1"), Some(&dm)));
        assert!(!auto_cut_supported(Some("DNP QW410"), Some(&dm)), "a look-alike block is not enough");
        assert!(!auto_cut_supported(None, Some(&dm)));
        assert!(!auto_cut_supported(Some("DS-RX1"), Some(&[0u8; 0xDC])));
    }
}
