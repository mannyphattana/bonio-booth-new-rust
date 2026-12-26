import { MemoryRouter as Router, Routes, Route, useLocation, useNavigate } from "react-router-dom";
import { useState, useEffect, useCallback, useMemo, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { logError } from "./utils/logger";
import { listen } from "@tauri-apps/api/event";
import Home from "./pages/Home";
import PaymentSelection from "./pages/PaymentSelection";
import PaymentMethod from "./pages/PaymentMethod";
import CouponEntry from "./pages/CouponEntry";
import PaymentQR from "./pages/PaymentQR";
import FrameSelection from "./pages/FrameSelection";
import PrepareShooting from "./pages/PrepareShooting";
import MainShooting from "./pages/MainShooting";
import SlotSelection from "./pages/SlotSelection";
import ApplyFilter from "./pages/ApplyFilter";
import PhotoResult from "./pages/PhotoResult";
import MachineVerify from "./pages/MachineVerify";
import Maintenance from "./pages/Maintenance";
import TermsAndServices from "./pages/TermsAndServices";
import GetHelp from "./pages/GetHelp";
import OutOfPaper from "./pages/OutOfPaper";
import RequestImage from "./pages/RequestImage";
import CameraConfigModal from "./components/CameraConfigModal";
import PrinterConfigModal from "./components/PrinterConfigModal";
import ShutdownOverlay from "./components/ShutdownOverlay";
import { useSSE } from "./hooks/useSSE";
import { useShutdown } from "./hooks/useShutdown";
import { useDeviceCheck } from "./hooks/useDeviceCheck";
import { useAutoUpdate } from "./hooks/useAutoUpdate";
import { useTimerShutdown } from "./hooks/useTimerShutdown";
import { REFETCH_INTERVAL } from "./config/appConfig";
import { initSession, sendSessionLog } from "./utils/sessionManager";
import { runStartupRecovery, endSession } from "./utils/sessionRecovery";
import { appLogger } from "./utils/appLogger";
import { retryPendingUploads } from "./utils/retryUploadManager";
import { preloadFrameImages, useLocalImage } from "./utils/localImage";
import { toFrameList } from "./utils/frames";
import "./App.css";

export interface ThemeData {
  background: string;
  backgroundSecond: string;
  primaryColor: string;
  fontColor: string;
  textButtonColor: string;
}

export interface MachineData {
  _id: string;
  machineName: string;
  cameraCountdown: number;
  prices: Array<{ quantity: number; price: number; _id: string }>;
  frames: string[];
  theme: ThemeData;
  paperLevel: number;
  isMaintenanceMode: boolean;
  isKsherEnabled?: boolean;
  /** Show the Print again button on the result page. Absent on older backends = shown. */
  isPrintAgainEnabled?: boolean;
  /**
   * Payment Options this booth offers, from the backend init response. Absent when the
   * backend predates Payment Options — see config/paymentOptions.ts for the fallback.
   */
  enabledPaymentOptions?: string[];
  [key: string]: any;
}

export interface FrameSlot {
  x: number;
  y: number;
  width: number;
  height: number;
  radius: number;
  zIndex: number;
  rotate?: number; 
}

export interface FrameData {
  _id: string;
  name: string;
  code: string;
  imageUrl: string;
  imageSize?: string; 
  orientation?: "portrait" | "landscape";
  previewUrl?: string;
  grid: {
    width: number;
    height: number;
    slots: FrameSlot[];
  };
  [key: string]: any;
}

export interface Capture {
  photo: string;
  photoPreview?: string;
  video: string;
  videoPath?: string;
}

/** ส่ง pathname ไปให้ parent */
function RouteSync({
  onRouteChange,
}: {
  onRouteChange: (pathname: string) => void;
}) {
  const location = useLocation();
  useEffect(() => {
    onRouteChange(location.pathname);
  }, [location.pathname, onRouteChange]);
  return null;
}

/**
 * กู้ session ที่จ่ายเงินแล้วแต่โปรแกรมค้าง/เครื่องดับ — เช็คครั้งเดียวตอนเปิดโปรแกรม
 * แล้วพากลับไปหน้าที่ทำต่อได้ (ดู utils/sessionRecovery.ts)
 * หลังจากนั้นทุกครั้งที่กลับหน้า Home = session จบ → ลบ checkpoint
 */
function SessionRecoveryGate({ onChecked }: { onChecked: () => void }) {
  const navigate = useNavigate();
  const location = useLocation();
  const checkedRef = useRef(false);

  useEffect(() => {
    let alive = true;
    runStartupRecovery().then((target) => {
      checkedRef.current = true;
      if (alive && target) {
        appLogger.warn("[App]", `Resuming paid session at ${target.route}`);
        navigate(target.route, { state: target.state, replace: true });
      }
      onChecked();
    });
    return () => {
      alive = false;
    };
  }, []);

  useEffect(() => {
    if (checkedRef.current && location.pathname === "/") {
      void endSession("returned home");
    }
  }, [location.pathname]);

  return null;
}

function App() {
  const [machineData, setMachineData] = useState<MachineData | null>(null);
  const [themeData, setThemeData] = useState<ThemeData | null>(null);
  // wallpaper ใช้ไฟล์ในเครื่อง (C:\boniobooth\Frames) แทนการดึงจาก CDN ทุกครั้ง
  const localBackground = useLocalImage(themeData?.background);
  const localBackgroundSecond = useLocalImage(themeData?.backgroundSecond);
  const displayTheme = useMemo(
    () =>
      themeData && {
        ...themeData,
        background: localBackground,
        backgroundSecond: localBackgroundSecond,
      },
    [themeData, localBackground, localBackgroundSecond],
  );
  const [isVerified, setIsVerified] = useState(false);
  const [showMaintenance, setShowMaintenance] = useState(false);
  const [maintenanceFromBackend, setMaintenanceFromBackend] = useState(false);
  const [maintenanceConfig, setMaintenanceConfig] = useState<
    "camera" | "printer" | "network" | "paper" | null
  >(null);
  const [lineUrl, setLineUrl] = useState<string>("");
  
  const maintenanceFromBackendRef = useRef(false); // Ref เพื่อให้ callback ที่มี deps:[] อ่านค่าล่าสุดได้

  const [isOnHomePage, setIsOnHomePage] = useState(true);
  const isOnHomePageRef = useRef(true); // 🚨 Ref สำหรับใช้เช็คสถานะแบบเรียลไทม์ ป้องกันค่าไม่อัปเดต
  const [onCustomerStep, setOnCustomerStep] = useState(false); // หน้าที่ลูกค้าทำรายการอยู่
  const [pendingPaperOut, setPendingPaperOut] = useState(false);

  const initRetryTimerRef = useRef<ReturnType<typeof setInterval> | null>(null);
  // ยังไม่ได้เช็ค session ค้าง → ห้าม auto-update ติดตั้ง (จะปิดโปรแกรมทับตอนกำลังพาลูกค้ากลับไปทำต่อ)
  const [recoveryChecked, setRecoveryChecked] = useState(false);
  const handleRecoveryChecked = useCallback(() => setRecoveryChecked(true), []);

  // Watchdog: บอก Rust ว่าหน้าจอยังทำงานทุก 5 วินาที — เงียบเกิน 60 วินาที supervisor เปิดแอปใหม่
  useEffect(() => {
    const beat = () => void invoke("ui_heartbeat").catch(() => {});
    beat();
    const id = window.setInterval(beat, 5000);
    return () => window.clearInterval(id);
  }, []);

  // แอปเพิ่งถูก supervisor เปิดใหม่ (crash / ค้าง / ปิดหน้าต่าง): ส่งเข้า error log ของ backend
  // หลังยืนยันตู้แล้ว เพราะ log ต้องรู้ว่าเป็นตู้ไหน
  useEffect(() => {
    if (!isVerified) return;
    invoke<{ reason: string; exitCode: number | null; restarts: number } | null>("supervisor_last_exit")
      .then((last) => {
        if (!last) return;
        logError(
          "app_restarted",
          `App restarted by the supervisor after ${last.reason} (exit code ${last.exitCode ?? "none"}, restart #${last.restarts})`,
          undefined,
          last.reason === "closed" ? "warning" : "error",
        );
      })
      .catch(() => {});
  }, [isVerified]);

  // หน้าต่างถูกย่อหรือถูกบังแล้ว Rust ดึงกลับมา: เก็บไว้ใน error log ว่าเกิดบ่อยแค่ไหน อะไรบัง
  useEffect(() => {
    const unlisten = listen<string>("window-restored", ({ payload }) => {
      logError("window_restored", payload, undefined, "warning");
    });
    return () => {
      unlisten.then((fn) => fn());
    };
  }, []);

  // หน้าต่างหลุดจากจอระหว่างลูกค้าทำรายการ → Rust ดึงกลับทันที ไม่รอให้เครื่องว่าง
  // ตอน maintenance หรือยังไม่ยืนยันตู้ พนักงานอาจกำลังใช้ Windows อยู่ จึงไม่นับ
  const customerSession = isVerified && onCustomerStep && !showMaintenance;
  useEffect(() => {
    invoke("set_customer_session", { active: customerSession }).catch(() => {});
  }, [customerSession]);

  const handleRouteChange = useCallback((path: string) => {
    const isHome = path === "/";
    setIsOnHomePage(isHome);
    isOnHomePageRef.current = isHome;
    setOnCustomerStep(!isHome && path !== "/out-of-paper");
  }, []);

  useEffect(() => {
    const savedCameraType = localStorage.getItem("cameraType");
    if (savedCameraType) {
      invoke("set_camera_type", { cameraType: savedCameraType }).catch(() => {});
    }

    // เริ่ม session tracking (crash recovery + new session)
    initSession().catch((e) => {
      appLogger.warn("[App]", `initSession failed: ${e}`);
    });

    // ฟัง shutdown-starting event → ส่ง session log ก่อน timer/OS shutdown
    const unlistenShutdown = listen("shutdown-starting", async () => {
      appLogger.info("[App]", "shutdown-starting received — sending session log (timer/auto)");
      await sendSessionLog("timer");
    });

    return () => {
      unlistenShutdown.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    const savedMachineId = localStorage.getItem("machineId");
    if (savedMachineId) {
      initMachine(savedMachineId);
    }
  }, []);

  const initMachine = useCallback(
    async (machineId: string) => {
      try {
        await invoke("set_machine_config", {
          machineId,
          machinePort: localStorage.getItem("machinePort") || "44444",
        });
        const verifyResult: any = await invoke("verify_machine", { machineId });
        if (verifyResult.success) {
          const initResult: any = await invoke("init_machine");
          if (initResult.success && initResult.data?.machine) {
            setMachineData(initResult.data.machine);
            setThemeData(
              initResult.data.theme || initResult.data.machine.theme,
            );
            setIsVerified(true);

            // ดึงรายการกรอบไว้ตั้งแต่ยังไม่มีลูกค้า — Rust เก็บรายการ + รูปทุกกรอบลงเครื่อง
            // หน้าเลือกกรอบจะได้ใช้จากเครื่องได้เลย ไม่ต้องรอเน็ตตอนลูกค้าจ่ายเงินแล้ว
            invoke("get_cached_frames")
              .then((cached) => preloadFrameImages(toFrameList(cached)))
              .catch((e) => appLogger.warn("[App]", `preload frame images failed: ${e}`));
            invoke("get_frames").catch((e) =>
              appLogger.warn("[App]", `warm frame cache failed: ${e}`),
            );

            if (maintenanceConfig === "network") {
              setMaintenanceConfig(null);
              setShowMaintenance(false);
            }

            if (initResult.data.machine?.lineUrl) {
              setLineUrl(initResult.data.machine.lineUrl);
            }

            const backendMaintenance = !!initResult.data.machine?.isMaintenanceMode;
            const paperLevel = initResult.data.paperLevel ?? initResult.data.machine?.paperLevel ?? -1;

            if (backendMaintenance) {
              setShowMaintenance(true);
              setMaintenanceFromBackend(true);
              setMaintenanceConfig(null);
            } else if (paperLevel === 0) {
              // 🚨 ถ้ากระดาษเหลือ 0 ให้เช็คว่าอยู่หน้า Home ไหม
              if (isOnHomePageRef.current) {
                setShowMaintenance(true);
                setMaintenanceFromBackend(false);
                setMaintenanceConfig("paper");
              } else {
                setPendingPaperOut(true); // ฝากคิวไว้ก่อน ค่อยไปโชว์ตอนถึงหน้า Home
              }
            } else if (!backendMaintenance && paperLevel > 0 && maintenanceConfig === "paper") {
                setShowMaintenance(false);
                setMaintenanceConfig(null);
            }
          } else {
            throw new Error("init_machine returned unsuccessful response");
          }
        } else {
          throw new Error("verify_machine failed");
        }
      } catch (err) {
        appLogger.error("[App]", `initMachine error: ${err}`);
        setShowMaintenance(true);
        setMaintenanceConfig("network");
        setMaintenanceFromBackend(false);
      }
    },
    [maintenanceConfig],
  );

  useEffect(() => {
    if (maintenanceConfig === "network") {
      const savedMachineId = localStorage.getItem("machineId");
      if (savedMachineId) {
        initRetryTimerRef.current = setInterval(() => {
          initMachine(savedMachineId);
        }, REFETCH_INTERVAL.SYSTEM_MAINTENANCE * 1000);
      }
    } else {
      if (initRetryTimerRef.current) {
        clearInterval(initRetryTimerRef.current);
        initRetryTimerRef.current = null;
      }
    }

    return () => {
      if (initRetryTimerRef.current) {
        clearInterval(initRetryTimerRef.current);
        initRetryTimerRef.current = null;
      }
    };
  }, [maintenanceConfig, initMachine]);

  const handleMaintenanceMode = useCallback((enabled: boolean) => {
    setShowMaintenance(enabled);
    setMaintenanceFromBackend(enabled);
    maintenanceFromBackendRef.current = enabled;
    if (enabled) setMaintenanceConfig(null); 
  }, []);

  const handleConfigUpdated = useCallback(
    (configType: string) => {
      appLogger.info("[App]", `Config updated via SSE: ${configType}`);
      const savedMachineId = localStorage.getItem("machineId");
      if (savedMachineId) {
        initMachine(savedMachineId);
      }
    },
    [initMachine],
  );

  /**
   * รับ SSE event "request-live-log" จาก dashboard
   * ส่ง log snapshot กลับไปยัง backend เฉพาะเมื่ออยู่หน้า Home เท่านั้น
   * (ไม่ส่งระหว่าง session ถ่ายรูปหรือ payment เพื่อไม่รบกวน UX)
   */
  const handleRequestLiveLog = useCallback(async () => {
    if (!isOnHomePageRef.current) {
      appLogger.warn("[App]", "request-live-log ignored: not on home page (machine busy)");
      return;
    }

    appLogger.info("[App]", "request-live-log received — collecting and sending live log snapshot");

    const entries = appLogger.getEntries();
    const summary = appLogger.buildSummary();

    try {
      await invoke("send_live_log", { entries, summary });
      appLogger.info("[App]", "Live log snapshot sent successfully");
    } catch (e) {
      appLogger.error("[App]", `Failed to send live log: ${e}`);
    }
  }, []);

  /**
   * dashboard สั่งอัปโหลดไฟล์ของ transaction เดิมซ้ำ (จากไฟล์ที่ยังอยู่บนดิสก์เครื่องนี้)
   *
   * ทำได้แม้ไม่ได้อยู่หน้า home เพราะเป็นคำสั่งที่คนกดเองและกำลังรอดูผลอยู่
   * ต่างจาก request-live-log ที่เป็นการดึงข้อมูลเฉยๆ
   */
  const handleRequestReupload = useCallback(async (transactionId: string) => {
    appLogger.info("[App]", `request-reupload received — transactionId: ${transactionId}`);
    try {
      const { reuploadTransactionFromDisk } = await import(
        "./utils/retryUploadManager"
      );
      const result = await reuploadTransactionFromDisk(transactionId);
      appLogger.info(
        "[App]",
        `re-upload result for ${transactionId}: success=${result.success} files=${result.files} — ${result.message}`,
      );
    } catch (e) {
      appLogger.error("[App]", `reuploadTransactionFromDisk failed: ${e}`);
    }
  }, []);

  const { destroy: destroySSE } = useSSE({
    machineId: machineData?._id || "",
    enabled: isVerified && !!machineData?._id,
    onMaintenanceMode: handleMaintenanceMode,
    onConfigUpdated: handleConfigUpdated,
    onRequestLiveLog: handleRequestLiveLog,
    onRequestReupload: handleRequestReupload,
  });

  const { state: shutdownState, notifyActivity: notifyShutdownActivity } =
    useShutdown({
      enabled: isVerified,
    });

  const handleMaintenanceNeeded = useCallback(() => {
    setShowMaintenance(true);
  }, []);

  useDeviceCheck({
    enabled: isVerified,
    sendStartupReport: true,
    onMaintenanceNeeded: handleMaintenanceNeeded,
  });

  useAutoUpdate({ enabled: true, isOnHomePage: isOnHomePage && recoveryChecked });

  // Background retry สำหรับ pending uploads ที่ค้างไว้
  // เริ่มหลัง machine verified แล้ว 30 วินาที จากนั้น retry ทุก 10 นาที
  //
  // ยิงเฉพาะตอนตู้อยู่หน้า home (ไม่มีลูกค้าใช้งาน) — วิดีโอย้อนหลังไฟล์ละสิบกว่า MB
  // ถ้าไปยิงตอนลูกค้ากำลังถ่าย/รอ QR จะแย่งแบนด์วิดท์กับ upload ของรอบปัจจุบัน
  // ถึงรอบแล้วตู้ไม่ว่างก็ข้ามไปรอบถัดไป (อีก 10 นาที) — ไม่ได้ยกเลิก แค่เลื่อน
  useEffect(() => {
    if (!isVerified) return;

    appLogger.info("[App]", "Scheduling background retry for pending uploads");

    const runRetryWhenIdle = (label: string) => {
      if (!isOnHomePageRef.current) {
        appLogger.info(
          "[App]",
          `Skipping ${label} pending upload retry — booth is mid-session, will try next cycle`,
        );
        return;
      }
      appLogger.info("[App]", `Running ${label} pending upload retry`);
      retryPendingUploads().catch((e) => {
        appLogger.warn("[App]", `retryPendingUploads (${label}) failed: ${e}`);
      });
    };

    const initialTimer = setTimeout(() => runRetryWhenIdle("initial"), 30_000);
    const periodicInterval = setInterval(
      () => runRetryWhenIdle("periodic"),
      10 * 60 * 1000,
    ); // ทุก 10 นาที

    return () => {
      clearTimeout(initialTimer);
      clearInterval(periodicInterval);
    };
  }, [isVerified]);

  const handleMachineDataRefreshed = useCallback(
    (data: any) => {
      if (data.machine) {
        setMachineData(data.machine);
        if (data.theme) setThemeData(data.theme);
        if (data.machine?.lineUrl) setLineUrl(data.machine.lineUrl);

        const newMaintenanceMode = !!data.machine?.isMaintenanceMode;
        const newPaperLevel = data.paperLevel ?? data.machine?.paperLevel ?? -1;

        if (newMaintenanceMode) {
          setShowMaintenance(true);
          setMaintenanceFromBackend(true);
          maintenanceFromBackendRef.current = true;
          setMaintenanceConfig(null);
        } else {
          // 🔧 FIX: ถ้า backend ปิด maintenance แล้ว และเปิดอยู่จาก backend ให้ปิด overlay
          if (maintenanceFromBackendRef.current) {
            setShowMaintenance(false);
            setMaintenanceFromBackend(false);
            maintenanceFromBackendRef.current = false;
            setMaintenanceConfig(null);
          }
        }
        if (!newMaintenanceMode && newPaperLevel === 0) {
          // 🚨 กันเหนียว: เช็คว่าอยู่หน้าแรกจริงๆ ไหม
          if (isOnHomePageRef.current) {
            setShowMaintenance(true);
            setMaintenanceFromBackend(false);
            setMaintenanceConfig("paper");
          } else {
            setPendingPaperOut(true);
          }
        }
      }
    },
    [],
  );

  // 🚨 [พระเอกของงานนี้] ทำงานทันทีที่พอลูกค้ากลับมาถึงหน้า Home 
  useEffect(() => {
    if (isOnHomePage) {
      // 1. ถ้าระบบฝากคิวเอาไว้ว่ากระดาษหมด ให้เด้งทันที
      if (pendingPaperOut) {
        setShowMaintenance(true);
        setMaintenanceFromBackend(false);
        setMaintenanceConfig("paper");
        setPendingPaperOut(false);
      }

      // 2. ดึงข้อมูลตู้จากหลังบ้านมาเช็คอีกรอบกันเหนียว ทันทีที่แตะหน้า Home! (ข้ามการรอ 30 วินาที)
      const savedMachineId = localStorage.getItem("machineId");
      if (savedMachineId && isVerified) {
         invoke("init_machine").then((res: any) => {
             if (res.success && res.data) {
                 const pLevel = res.data.paperLevel ?? res.data.machine?.paperLevel ?? -1;
                 if (pLevel === 0) {
                     setShowMaintenance(true);
                     setMaintenanceFromBackend(false);
                     setMaintenanceConfig("paper");
                 }
             }
         }).catch(() => {});
      }
    }
  }, [isOnHomePage, pendingPaperOut, isVerified]);

  const handleConnectionLost = useCallback(() => {
    setShowMaintenance(true);
    setMaintenanceConfig("network");
    setMaintenanceFromBackend(false);
  }, []);

  useTimerShutdown({
    enabled: isVerified,
    isOnHomePage,
    onMachineDataRefreshed: handleMachineDataRefreshed,
    onConnectionLost: handleConnectionLost,
  });

  const handleMaintenanceResolved = useCallback(() => {
    setShowMaintenance(false);
    setMaintenanceFromBackend(false);
    setMaintenanceConfig(null);
    setPendingPaperOut(false);
  }, []);

  const handleFormatReset = () => {
    setMachineData(null);
    setThemeData(null);
    setIsVerified(false);
    setShowMaintenance(false);
    setPendingPaperOut(false);
  };

  if (!isVerified) {
    return (
      <MachineVerify
        onVerified={(data) => {
          setMachineData(data.machine);
          setThemeData(data.theme || data.machine?.theme);
          setIsVerified(true);
          localStorage.setItem("machineId", data.machine._id);
        }}
      />
    );
  }

  return (
    <Router>
      <RouteSync onRouteChange={handleRouteChange} />
      <SessionRecoveryGate onChecked={handleRecoveryChecked} />
      {/* Shutdown countdown overlay */}
      <ShutdownOverlay
        state={shutdownState}
        onActivity={notifyShutdownActivity}
      />

      {/* Maintenance overlay - blocks all usage when devices disconnected */}
      {showMaintenance && (
        <>
          {maintenanceConfig === "camera" ? (
            <CameraConfigModal
              open={true}
              onClose={() => setMaintenanceConfig(null)}
            />
          ) : maintenanceConfig === "printer" ? (
            <PrinterConfigModal
              open={true}
              onClose={() => setMaintenanceConfig(null)}
            />
          ) : maintenanceConfig === "paper" ? (
            <OutOfPaper
              theme={displayTheme!}
              lineUrl={lineUrl || ""}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
              isOverlay
              onPaperRefilled={handleMaintenanceResolved}
            />
          ) : (
            <Maintenance
              onResolved={handleMaintenanceResolved}
              lineUrl={lineUrl}
              backgroundSecond={displayTheme?.backgroundSecond}
              isNetworkError={maintenanceConfig === "network"}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
              isMaintenanceFromBackend={maintenanceFromBackend}
            />
          )}
        </>
      )}

      <Routes>
        <Route
          path="/"
          element={
            <Home
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/terms-and-services"
          element={
            <TermsAndServices
              theme={displayTheme!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/get-help"
          element={
            <GetHelp
              theme={displayTheme!}
              lineUrl={lineUrl || ""}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />

        <Route
          path="/payment-selection"
          element={
            <PaymentSelection
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/payment-method"
          element={
            <PaymentMethod
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/coupon-entry"
          element={
            <CouponEntry
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/payment-qr"
          element={
            <PaymentQR
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/frame-selection"
          element={
            <FrameSelection
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/prepare-shooting"
          element={
            <PrepareShooting
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/main-shooting"
          element={
            <MainShooting
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/slot-selection"
          element={
            <SlotSelection
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/apply-filter"
          element={
            <ApplyFilter
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/photo-result"
          element={
            <PhotoResult
              theme={displayTheme!}
              machineData={machineData!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/out-of-paper"
          element={
            <OutOfPaper
              theme={displayTheme!}
              lineUrl={lineUrl || ""}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
        <Route
          path="/request-image"
          element={
            <RequestImage
              theme={displayTheme!}
              onFormatReset={handleFormatReset}
              onBeforeClose={destroySSE}
            />
          }
        />
      </Routes>
    </Router>
  );
}

export default App;