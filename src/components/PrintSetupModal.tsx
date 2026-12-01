import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { appLogger } from "../utils/appLogger";

/** Matches struct SetupStatus in src-tauri/src/print_setup.rs */
export interface PrintSetupStatus {
  /** Unix seconds the setup was saved; null = none */
  full: number | null;
  cut: number | null;
  /** Saved with another driver version — ignored when printing until set up again */
  fullOutdated: boolean;
  cutOutdated: boolean;
  /** DNP DS-RX1: the app sets the cut itself on every print */
  autoCut: boolean;
}

export type PrintSetupKind = "full" | "cut";

const KINDS: { kind: PrintSetupKind; label: string; cut: string; none: string }[] = [
  {
    kind: "full",
    label: "เต็มแผ่น / Full sheet (4x6)",
    cut: "การตัด: ปิด (Disable)",
    none: "ยังไม่ได้ตั้ง — ใช้ค่าเริ่มต้นของเครื่องพิมพ์",
  },
  {
    kind: "cut",
    label: "ตัดครึ่ง / Cut (2x6)",
    cut: "การตัด: เปิด (Enable / 2inch cut)",
    none: "ยังไม่ได้ตั้ง — ใช้เครื่องพิมพ์ (CUT) ถ้ามี",
  },
];

export const emptyPrintSetupStatus: PrintSetupStatus = {
  full: null,
  cut: null,
  fullOutdated: false,
  cutOutdated: false,
  autoCut: false,
};

export function loadPrintSetupStatus(printerName: string): Promise<PrintSetupStatus> {
  return invoke<PrintSetupStatus>("printer_setup_status", { printerName });
}

/** One line for the admin menu row: which setups this printer has. */
export function printSetupSummary(status: PrintSetupStatus | null): string {
  if (!status) return "เปิด Printing Preferences ของเครื่องพิมพ์ แล้วจำค่าไว้";
  const mark = (saved: number | null, outdated: boolean) =>
    saved === null ? "—" : outdated ? "⚠️ ตั้งใหม่" : "✓";
  const parts = `เต็มแผ่น ${mark(status.full, status.fullOutdated)} · ตัดครึ่ง ${mark(status.cut, status.cutOutdated)}`;
  return status.autoCut ? `DS-RX1 ตัดให้อัตโนมัติ · ${parts}` : parts;
}

const when = (s: number) =>
  new Date(s * 1000).toLocaleString("th-TH", {
    day: "numeric",
    month: "short",
    year: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });

interface Props {
  open: boolean;
  onClose: () => void;
}

/**
 * Print setup (ตั้งค่าการพิมพ์): opens the printer driver's own Printing Preferences window,
 * and the app keeps what staff choose there per kind of sheet (src-tauri/src/print_setup.rs).
 * Replaces the second "(CUT)" printer queue; without a setup that queue is still used.
 */
export default function PrintSetupModal({ open, onClose }: Props) {
  const [printerName, setPrinterName] = useState("");
  const [status, setStatus] = useState<PrintSetupStatus | null>(null);
  const [busy, setBusy] = useState<PrintSetupKind | null>(null);
  const [confirmClear, setConfirmClear] = useState<PrintSetupKind | null>(null);
  const [message, setMessage] = useState("");

  const load = useCallback((name: string) => {
    if (!name) {
      setStatus(emptyPrintSetupStatus);
      return;
    }
    setStatus(null);
    loadPrintSetupStatus(name)
      .then(setStatus)
      .catch((e) => {
        appLogger.error("[PrintSetup]", `printer_setup_status error: ${e}`);
        setStatus(emptyPrintSetupStatus);
      });
  }, []);

  useEffect(() => {
    if (!open) return;
    const name = localStorage.getItem("selectedPrinter") || "";
    setPrinterName(name);
    setBusy(null);
    setConfirmClear(null);
    setMessage("");
    load(name);
  }, [open, load]);

  const setUp = async (kind: PrintSetupKind, label: string) => {
    if (!printerName || busy) return;
    setBusy(kind);
    setConfirmClear(null);
    setMessage("");
    appLogger.info("[PrintSetup]", `open Printing Preferences: printer='${printerName}' kind=${kind}`);
    try {
      const saved = await invoke<boolean>("printer_setup_open", { printerName, kind });
      appLogger.info("[PrintSetup]", `${kind} setup ${saved ? "saved" : "cancelled"}`);
      setMessage(
        saved
          ? `✅ บันทึกค่า "${label}" แล้ว — ลองพิมพ์ทดสอบใน Paper Position Config`
          : "ยกเลิก — ค่าเดิมยังใช้อยู่",
      );
    } catch (e) {
      appLogger.error("[PrintSetup]", `printer_setup_open error: ${e}`);
      setMessage(`❌ เปิดหน้าตั้งค่าเครื่องพิมพ์ไม่ได้: ${String(e).slice(0, 160)}`);
    }
    setBusy(null);
    load(printerName);
  };

  const clear = async (kind: PrintSetupKind) => {
    setConfirmClear(null);
    try {
      await invoke("printer_setup_clear", { printerName, kind });
      appLogger.info("[PrintSetup]", `${kind} setup cleared for '${printerName}'`);
      setMessage("ล้างค่าแล้ว");
    } catch (e) {
      appLogger.error("[PrintSetup]", `printer_setup_clear error: ${e}`);
      setMessage(`❌ ล้างค่าไม่สำเร็จ: ${String(e).slice(0, 160)}`);
    }
    load(printerName);
  };

  if (!open) return null;

  return (
    <div
      className="context-menu-overlay"
      onClick={(e) => {
        e.stopPropagation();
        if (!busy) onClose();
      }}
    >
      <div
        className="context-menu"
        onClick={(e) => e.stopPropagation()}
        style={{ width: 560, maxWidth: "calc(100vw - 32px)", maxHeight: "calc(100vh - 48px)", overflowY: "auto" }}
      >
        <h3 style={{ margin: "0 0 8px" }}>🖨️ ตั้งค่าการพิมพ์ / Print setup</h3>
        <p style={{ fontSize: 12, opacity: 0.7, textAlign: "center", marginBottom: 12 }}>
          เครื่องพิมพ์: {printerName || "ยังไม่ได้เลือก — เลือกใน Printer Config ก่อน"}
        </p>

        {status?.autoCut ? (
          <div style={{ fontSize: 12, lineHeight: 1.6, background: "#16213e", borderRadius: 10, padding: 12, marginBottom: 8 }}>
            เครื่องพิมพ์ DNP DS-RX1: แอปตั้งการตัดให้เองทุกครั้งที่พิมพ์ ไม่ต้องตั้งค่าตรงนี้
            และไม่ต้องใช้เครื่องพิมพ์ (CUT) แล้ว
            <br />
            ใช้ปุ่มด้านล่างเฉพาะเมื่ออยากปรับสี ความคม หรือผิวเคลือบของเครื่องพิมพ์
          </div>
        ) : (
          <div style={{ fontSize: 12, lineHeight: 1.6, background: "#16213e", borderRadius: 10, padding: 12, marginBottom: 8 }}>
            ไม่ต้องสร้างเครื่องพิมพ์ (CUT) แยกแล้ว — แอปจำค่าจากหน้าตั้งค่าของเครื่องพิมพ์ไว้ให้ แยกตามแบบภาพ:
            <br />
            1. กดแบบที่ต้องการ หน้าต่าง Printing Preferences ของเครื่องพิมพ์จะเปิดขึ้น
            <br />
            2. กระดาษให้เป็น 4x6 (ตั้งไว้ให้แล้ว)
            <br />
            3. หาตัวเลือกการตัด (เช่น Cut / 2inch cut) แล้วเลือกตามที่บอกในแต่ละแบบ
            <br />
            4. กด OK แล้วลองพิมพ์ทดสอบขนาดนั้น
          </div>
        )}

        {KINDS.map(({ kind, label, cut, none }) => {
          const saved = status ? status[kind] : null;
          const outdated = status ? (kind === "full" ? status.fullOutdated : status.cutOutdated) : false;
          return (
            <div key={kind}>
              <button
                className="context-menu-item context-menu-config-item"
                disabled={!printerName || !status || busy !== null}
                onClick={() => setUp(kind, label)}
                style={!printerName || !status || (busy !== null && busy !== kind) ? { opacity: 0.5 } : undefined}
              >
                <span style={{ fontSize: 24 }}>{kind === "cut" ? "✂️" : "🖼️"}</span>
                <div style={{ flex: 1, textAlign: "left" }}>
                  <div style={{ fontWeight: 600 }}>{label}</div>
                  <div style={{ fontSize: 11, opacity: 0.6, marginTop: 2 }}>
                    {cut}
                    {status?.autoCut && " · แอปตั้งให้เอง"}
                  </div>
                  <div style={{ fontSize: 11, marginTop: 4 }}>
                    {status === null ? (
                      <span style={{ opacity: 0.6 }}>กำลังโหลด...</span>
                    ) : busy === kind ? (
                      <span style={{ color: "#ffa502" }}>
                        หน้าต่างตั้งค่าเครื่องพิมพ์เปิดอยู่ — ถ้าไม่เห็นให้ดูที่แถบงานด้านล่าง
                      </span>
                    ) : saved !== null && outdated ? (
                      <span style={{ color: "#ffa502" }}>
                        ⚠️ ไดรเวอร์เปลี่ยน ค่าที่บันทึก ({when(saved)}) ไม่ถูกใช้ — กดเพื่อตั้งใหม่
                      </span>
                    ) : saved !== null ? (
                      <span style={{ color: "#7bd67b" }}>✓ บันทึกแล้ว {when(saved)}</span>
                    ) : status.autoCut ? (
                      <span style={{ opacity: 0.6 }}>ไม่ต้องตั้ง</span>
                    ) : (
                      <span style={{ color: kind === "cut" ? "#e58f8f" : undefined, opacity: kind === "cut" ? 1 : 0.6 }}>
                        {none}
                      </span>
                    )}
                  </div>
                </div>
                <span style={{ opacity: 0.4, fontSize: 18 }}>›</span>
              </button>

              {saved !== null && busy === null && (
                confirmClear === kind ? (
                  <div className="context-menu-confirm-box" style={{ marginTop: 0 }}>
                    <p style={{ fontSize: 12, marginBottom: 8, textAlign: "left" }}>
                      ล้างค่า "{label}"? จะกลับไปใช้ค่าเริ่มต้น / เครื่องพิมพ์ (CUT)
                    </p>
                    <div style={{ display: "flex", gap: 8 }}>
                      <button className="context-menu-confirm-cancel" onClick={() => setConfirmClear(null)}>
                        ยกเลิก
                      </button>
                      <button className="context-menu-confirm-ok" onClick={() => clear(kind)}>
                        ล้างค่า
                      </button>
                    </div>
                  </div>
                ) : (
                  <div style={{ display: "flex", justifyContent: "flex-end", marginTop: -4, marginBottom: 4 }}>
                    <button
                      onClick={() => setConfirmClear(kind)}
                      style={{
                        fontSize: 12,
                        padding: "6px 14px",
                        borderRadius: 8,
                        border: "1px solid #555",
                        background: "transparent",
                        color: "#ccc",
                        cursor: "pointer",
                      }}
                    >
                      🗑️ ล้างค่า / Clear
                    </button>
                  </div>
                )
              )}
            </div>
          );
        })}

        {message && (
          <div style={{ fontSize: 12, marginTop: 8, whiteSpace: "pre-wrap", textAlign: "center" }}>{message}</div>
        )}

        <button
          className="context-menu-item"
          style={{ marginTop: 12, justifyContent: "center", background: "#333", opacity: busy ? 0.5 : 1 }}
          disabled={busy !== null}
          onClick={onClose}
        >
          ‹ กลับ / Back
        </button>
      </div>
    </div>
  );
}
