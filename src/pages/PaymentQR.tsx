import { useState, useEffect, useCallback, useRef } from "react";
import { appLogger } from "../utils/appLogger";
import { checkpoint } from "../utils/sessionRecovery";
import { useNavigate, useLocation } from "react-router-dom";
import { invoke } from "@tauri-apps/api/core";
import type { ThemeData, MachineData } from "../App";
import { useContextMenu } from "../hooks/useContextMenu";
import ContextMenu from "../components/ContextMenu";
import {
  PAYMENT_OPTION_COPY,
  toPaymentOption,
  type PaymentOption,
} from "../config/paymentOptions";
import PaymentQrImage from "../components/PaymentQrImage";
import { usePaymentPush } from "../hooks/usePaymentPush";

const CTX = "[PaymentQR]";

/**
 * Bigger than any image Ksher sends (300–357px), so the code is upscaled rather than
 * resampled down — see components/PaymentQrImage. Do not go below that to make room:
 * 380px is what leaves space for the reference, the accepted cards and both buttons on a
 * 720x1280 screen while keeping the code scannable.
 */
const QR_DISPLAY_SIZE = 380;

interface Props {
  theme: ThemeData;
  machineData: MachineData;
  onFormatReset: () => void;
  onBeforeClose?: () => void;
}

// Fallback only: the backend pushes payment-updated over SSE the moment Ksher confirms
// (usePaymentPush), and that triggers a check straight away.
const POLL_INTERVAL = 5000; // 5 seconds

/**
 * How long the screen waits, in seconds.
 *
 * 30s longer than the QR's own 5-minute expiry (PAYMENT_EXPIRE_MINUTES on the backend)
 * so a customer who pays in the last moment still gets one or two polls before the booth
 * gives up. The screen must never outlast the QR by much in the other direction: a code
 * that stays payable after the booth resets takes money for a session that is gone.
 */
const PAYMENT_WINDOW_SECONDS = 330; // 5:30

export default function PaymentQR({ theme, onFormatReset, onBeforeClose }: Props) {
  const navigate = useNavigate();
  const location = useLocation();
  const state = (location.state as any) || {};
  const [qrCodeUrl, setQrCodeUrl] = useState<string>("");
  const [status, setStatus] = useState<string>("CREATING");
  const [referenceId, setReferenceId] = useState<string>("");
  const [paymentTransactionId, setPaymentTransactionId] = useState<string>("");
  const [timeLeft, setTimeLeft] = useState(PAYMENT_WINDOW_SECONDS);
  const [error, setError] = useState("");
  const [isCancelModalOpen, setIsCancelModalOpen] = useState(false);
  const [isChangingMethod, setIsChangingMethod] = useState(false);
  const pollRef = useRef<ReturnType<typeof setInterval> | null>(null);
  const timerRef = useRef<ReturnType<typeof setInterval> | null>(null);
  const isCheckingRef = useRef(false); // Guard against concurrent status checks
  const closedRef = useRef(false); // An order is closed once, whichever exit gets there first
  const { showContextMenu, setShowContextMenu, handleContextMenu, handleTouchStart } = useContextMenu();

  // Which rail this QR settles. Coupon flow doesn't set one — the backend then defaults
  // to PromptPay, which is what the coupon flow has always used.
  // Anything the payment screen offers can land here. Collapsing the value to one of two
  // rails, as this did, quietly charged an Alipay customer through PromptPay instead.
  const paymentOption: PaymentOption = toPaymentOption(state.paymentOption) ?? "promptpay";
  const isCreditCard = paymentOption === "qr_credit_card";
  const copy = PAYMENT_OPTION_COPY[paymentOption];

  const createPayment = useCallback(async () => {
    // If payment was already created (e.g. from coupon flow), reuse it
    if (state.referenceId && state.qrcode) {
      appLogger.info(CTX, "💳 [PaymentQR] Reusing existing payment from state");
      setQrCodeUrl(state.qrcode);
      setReferenceId(state.referenceId);
      setPaymentTransactionId(state.transactionId || "");
      setStatus("PENDING");
      void checkpoint("payment_pending", state, {}, "QR shown (reused from coupon)");
      return;
    }

    try {
      const result: any = await invoke("create_payment", {
        amount: state.totalPrice || 0,
        numberPhoto: state.quantity || 1,
        couponCodeId: state.couponCodeId || null,
        paymentOption,
      });

      if (result.success && result.data) {
        setQrCodeUrl(result.data.qr_code || "");
        setReferenceId(result.data.reference_id || "");
        setPaymentTransactionId(result.data.transactionId || "");
        setStatus("PENDING");
        // เผื่อโปรแกรมค้างระหว่างรอ QR แล้วลูกค้าจ่ายไปแล้ว — เปิดใหม่จะเช็คสถานะ order นี้ให้
        void checkpoint(
          "payment_pending",
          {
            ...state,
            paymentOption,
            referenceId: result.data.reference_id || "",
            transactionId: result.data.transactionId || "",
          },
          {},
          "QR created",
        );
      } else {
        setError("ไม่สามารถสร้าง QR Code ได้");
        setStatus("ERROR");
      }
    } catch (err: any) {
      setError(err?.toString() || "Payment creation failed");
      setStatus("ERROR");
    }
  }, [state.totalPrice, state.quantity]);

  const checkStatus = useCallback(async () => {
    if (!referenceId || status !== "PENDING") return;
    // Prevent concurrent requests — skip if previous check is still in-flight
    if (isCheckingRef.current) return;
    isCheckingRef.current = true;

    try {
      const result: any = await invoke("check_payment_status", {
        mchOrderNo: referenceId,
      });

      if (result.success && result.data) {
        const paymentStatus = result.data.status || result.data.trade_state;

        if (paymentStatus === "SUCCESS" || paymentStatus === "success") {
          setStatus("SUCCESS");

          // Extract transactionId from status check response (may be in nested data)
          const statusTransactionId =
            result.data.transactionId ||
            result.data.data?.transactionId ||
            result.data.transaction_id ||
            "";

          // Clear polling
          if (pollRef.current) clearInterval(pollRef.current);
          if (timerRef.current) clearInterval(timerRef.current);

          const paidState = {
            ...state,
            paymentMethod: "qrcode",
            transactionId:
              statusTransactionId || paymentTransactionId || referenceId,
            referenceId,
          };
          appLogger.info(
            CTX,
            `Payment SUCCESS — referenceId=${referenceId} transactionId=${paidState.transactionId} amount=${state.totalPrice} qty=${state.quantity} option=${paymentOption}`,
          );
          // จ่ายแล้ว — บันทึกลงดิสก์ทันที ไม่รอ 2 วินาที (โปรแกรมค้างช่วงนี้ เปิดใหม่ก็ไปหน้าเลือกกรอบต่อ)
          void checkpoint("paid", paidState, {}, "payment success");

          // Navigate after 2 seconds
          setTimeout(() => {
            navigate("/frame-selection", { state: paidState });
          }, 2000);
        }
        // Per Ksher docs:
        // PAYERROR/CLOSED = definitive failure → stop polling, show error
        // NOTPAY/PENDING/USERPAYING/NOTSURE/FAIL = still processing → keep polling
        if (paymentStatus === "PAYERROR" || paymentStatus === "CLOSED") {
          setStatus("FAILED");
          setError(
            paymentStatus === "CLOSED"
              ? "QR Code หมดอายุ กรุณาลองใหม่อีกครั้ง"
              : "การชำระเงินไม่สำเร็จ กรุณาลองใหม่อีกครั้ง"
          );
          if (pollRef.current) clearInterval(pollRef.current);
          if (timerRef.current) clearInterval(timerRef.current);
        }
      }
    } catch (err) {
      appLogger.error(CTX, "Payment check error:", err);
    } finally {
      isCheckingRef.current = false;
    }
  }, [referenceId, paymentTransactionId, status, navigate, state]);

  usePaymentPush(status === "PENDING" ? referenceId : "", () => void checkStatus());

  useEffect(() => {
    createPayment();
    return () => {
      if (pollRef.current) clearInterval(pollRef.current);
      if (timerRef.current) clearInterval(timerRef.current);
    };
  }, []);

  useEffect(() => {
    if (status === "PENDING" && referenceId) {
      pollRef.current = setInterval(checkStatus, POLL_INTERVAL);
      timerRef.current = setInterval(() => {
        setTimeLeft((prev) => (prev <= 1 ? 0 : prev - 1));
      }, 1000);
    }

    return () => {
      if (pollRef.current) clearInterval(pollRef.current);
      if (timerRef.current) clearInterval(timerRef.current);
    };
  }, [status, referenceId, checkStatus]);

  // Handle TIMEOUT: clear intervals and auto-navigate home after 3s
  useEffect(() => {
    if (timeLeft === 0 && status === "PENDING") {
      setStatus("TIMEOUT");
      if (pollRef.current) clearInterval(pollRef.current);
      if (timerRef.current) clearInterval(timerRef.current);
    }
  }, [timeLeft, status]);

  useEffect(() => {
    if (status === "TIMEOUT") {
      const t = setTimeout(() => navigate("/"), 3000);
      return () => clearTimeout(t);
    }
  }, [status, navigate]);

  /**
   * Close the order this screen is showing, so the code cannot be paid after the customer
   * has walked away.
   *
   * This is the only thing standing between an abandoned QR and a payment for a session
   * that no longer exists: Ksher's own `expire_time` cannot be used, because a PromptPay
   * code created with it is read by bank apps and then refused at the payment step. Best
   * effort by design — Ksher refuses to close an order that is already paid, which is the
   * outcome we want.
   */
  const abandonOrder = useCallback(
    async (reason: string) => {
      if (!referenceId || closedRef.current) return;
      closedRef.current = true;
      try {
        await invoke("close_payment", { mchOrderNo: referenceId });
        appLogger.info(CTX, `Closed unpaid order ${referenceId} (${reason})`);
      } catch (err) {
        appLogger.error(CTX, `close_payment failed (${reason}):`, err);
      }
    },
    [referenceId],
  );

  // Timing out is the commonest way a QR is abandoned: the customer walks off and the
  // screen returns home by itself.
  useEffect(() => {
    if (status === "TIMEOUT") {
      void abandonOrder("timeout");
    }
  }, [status, abandonOrder]);

  const handleCancelClick = () => {
    setIsCancelModalOpen(true);
  };

  /**
   * Give up on this QR and go pick a different Payment Option.
   *
   * Confirm the customer has not just paid before leaving — they may press this at the
   * exact moment the payment lands, and sending them back to pay again would charge them
   * twice. Then close the order so the abandoned QR cannot be paid afterwards.
   */
  const handleChangeMethodClick = useCallback(async () => {
    if (isChangingMethod) return;
    setIsChangingMethod(true);

    try {
      const result: any = await invoke("check_payment_status", { mchOrderNo: referenceId });
      const paymentStatus = result?.data?.status || result?.data?.trade_state;

      if (paymentStatus === "SUCCESS" || paymentStatus === "success") {
        appLogger.info(CTX, "Payment landed while changing method — continuing, not going back");
        setIsChangingMethod(false);
        checkStatus();
        return;
      }
    } catch (err) {
      // A failed check tells us nothing either way. Close the order below anyway: an
      // unpaid order that gets closed is the safe outcome, and a paid one cannot close.
      appLogger.error(CTX, "Status check before changing method failed:", err);
    }

    await abandonOrder("changed method");

    if (pollRef.current) clearInterval(pollRef.current);
    if (timerRef.current) clearInterval(timerRef.current);

    const { paymentOption: _discarded, ...stateWithoutOption } = state;
    navigate("/payment-selection", { state: stateWithoutOption });
  }, [isChangingMethod, referenceId, checkStatus, navigate, state]);

  const handleConfirmCancel = () => {
    setIsCancelModalOpen(false);
    if (pollRef.current) clearInterval(pollRef.current);
    if (timerRef.current) clearInterval(timerRef.current);
    void abandonOrder("cancelled");
    navigate("/payment-selection", { state });
  };

  const formatTime = (seconds: number) => {
    const m = Math.floor(seconds / 60);
    const s = seconds % 60;
    return `${m}:${s.toString().padStart(2, "0")}`;
  };

  return (
    <div
      className="page-container"
      style={{
        backgroundImage: `url(${theme.backgroundSecond})`,
      }}
      onContextMenu={handleContextMenu}
      onTouchStart={handleTouchStart}
    >
      <div className="page-content payment-qr-content" style={{ color: theme.fontColor }}>
        {/* Title — the rail's name, then what to do with it in English and in Thai */}
        <div style={{ textAlign: "center" }}>
          <h1 className="payment-page-title" style={{ color: theme.fontColor }}>
            {copy.name}
          </h1>
          <p className="payment-page-instruction">{copy.scan}</p>
          <p className="payment-page-instruction-thai">{copy.scanThai}</p>
        </div>

        {/* QR Code Display */}
        <div>
          {status === "CREATING" && (
            <div
              style={{
                position: "relative",
                width: 280,
                height: 280,
                display: "flex",
                justifyContent: "center",
                alignItems: "center",
              }}
            >
              <div
                className="payment-spinner-ring"
                style={{
                  position: "absolute",
                  width: "100%",
                  height: "100%",
                  border: "4px solid transparent",
                  borderTopColor: theme.primaryColor,
                  borderRadius: "50%",
                  animationDelay: "0s",
                }}
              />
              <div
                className="payment-spinner-ring"
                style={{
                  position: "absolute",
                  width: "80%",
                  height: "80%",
                  border: "4px solid transparent",
                  borderTopColor: theme.primaryColor,
                  borderRadius: "50%",
                  animationDelay: "-0.4s",
                  animationDuration: "1s",
                }}
              />
              <div
                className="payment-spinner-ring"
                style={{
                  position: "absolute",
                  width: "60%",
                  height: "60%",
                  border: "4px solid transparent",
                  borderTopColor: theme.primaryColor,
                  borderRadius: "50%",
                  animationDelay: "-0.8s",
                  animationDuration: "0.8s",
                }}
              />
            </div>
          )}

          {error && status === "ERROR" && (
            <div
              style={{
                textAlign: "center",
                padding: 20,
                color: theme.textButtonColor,
                background: theme.primaryColor,
                borderRadius: 8,
                border: "2px solid white",
                width: 280,
                height: 280,
                display: "flex",
                flexDirection: "column",
                alignItems: "center",
                justifyContent: "center",
              }}
            >
              <p
                style={{
                  margin: "0 0 15px 0",
                  fontSize: "1.1rem",
                  fontWeight: 500,
                }}
              >
                {error}
              </p>
              <button
                onClick={() => {
                  setError("");
                  setStatus("CREATING");
                }}
                style={{
                  padding: "10px 20px",
                  color: theme.textButtonColor,
                  background: theme.primaryColor,
                  border: "none",
                  borderRadius: 5,
                  cursor: "pointer",
                  fontSize: "1.5rem",
                  fontWeight: 500,
                }}
              >
                Retry
              </button>
            </div>
          )}

          {status === "SUCCESS" && (
            <div
              style={{
                display: "flex",
                flexDirection: "column",
                alignItems: "center",
                justifyContent: "center",
                gap: 16,
                width: 240,
                height: 240,
                padding: 20,
              }}
            >
              <svg width="120" height="120" viewBox="0 0 24 24" fill="none">
                <circle cx="12" cy="12" r="10" fill="#2ecc71" />
                <path
                  d="M8 12l3 3 5-5"
                  stroke="white"
                  strokeWidth="2.5"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                />
              </svg>
              <p style={{ color: "#2ecc71", fontSize: 20, fontWeight: 600 }}>
                ชำระเงินสำเร็จ!
              </p>
            </div>
          )}

          {status !== "CREATING" &&
            status !== "ERROR" &&
            status !== "SUCCESS" &&
            qrCodeUrl && (
              <div
                style={{
                  padding: 16,
                  background: "white",
                  borderRadius: 12,
                  boxShadow: "0 4px 12px rgba(0,0,0,0.1)",
                  filter: status === "TIMEOUT" ? "blur(8px)" : "none",
                  transition: "filter 0.5s ease-in-out",
                }}
              >
                <PaymentQrImage src={qrCodeUrl} size={QR_DISPLAY_SIZE} />
              </div>
            )}
        </div>

        {/* Price, and the order's reference — what a customer quotes if the payment
            goes through but the booth does not move on */}
        <div style={{ textAlign: "center" }}>
          <div className="payment-qr-price">
            <span className="payment-qr-price-value">{state.totalPrice || 0}</span>
            <span className="payment-qr-price-unit">THB</span>
          </div>
          {referenceId && (
            <p className="payment-qr-ref">
              Ref. No. <span className="payment-qr-ref-value">{referenceId}</span>
            </p>
          )}
        </div>

        {/* Only some cards and apps read these codes, so name them where the customer is
            standing with their phone out, not just back on the selection screen. */}
        {copy.accepts && status !== "SUCCESS" && (
          <div style={{ textAlign: "center" }}>
            <p className="payment-qr-accepts">{copy.accepts.en}</p>
            <p className="payment-qr-accepts-thai">{copy.accepts.th}</p>
          </div>
        )}

        {/* Timer circle */}
        {status !== "SUCCESS" && (
          <div
            style={{
              display: "flex",
              flexDirection: "column",
              alignItems: "center",
              gap: 12,
            }}
          >
            <div
              style={{
                width: 100,
                height: 100,
                border: `3px solid ${theme.primaryColor}`,
                borderRadius: "50%",
                display: "flex",
                alignItems: "center",
                justifyContent: "center",
                background: "white",
              }}
            >
              <span
                style={{
                  fontSize: "1.5rem",
                  fontWeight: 600,
                  color: theme.primaryColor,
                }}
              >
                {status === "TIMEOUT" ? "Timeout" : formatTime(timeLeft)}
              </span>
            </div>
            <div style={{ textAlign: "center" }}>
              <p className="payment-page-subtitle" style={{ fontWeight: 600 }}>
                Please complete your payment within the time limit
              </p>
              <p className="payment-page-instruction-thai" style={{ marginTop: 2 }}>
                กรุณาชำระเงินภายในเวลาที่กำหนด
              </p>
            </div>
          </div>
        )}

        <div className="payment-qr-actions">
          {/* Escape hatch — a customer whose bank app cannot read a QR Credit Card gets no
              error from the app, it simply fails to scan. Without a way back they wait out
              the whole timer and leave without paying. */}
          {isCreditCard && status === "PENDING" && (
            <button
              onClick={handleChangeMethodClick}
              disabled={isChangingMethod}
              className="payment-qr-action"
              style={{
                color: theme.primaryColor,
                border: `2px solid ${theme.primaryColor}`,
                cursor: isChangingMethod ? "default" : "pointer",
                opacity: isChangingMethod ? 0.6 : 1,
              }}
            >
              {isChangingMethod ? (
                <span className="payment-qr-action-label">Checking... · กำลังตรวจสอบ...</span>
              ) : (
                <>
                  <span className="payment-qr-action-label">Can't scan? Change payment method</span>
                  <span className="payment-qr-action-thai">สแกนไม่ได้? เปลี่ยนวิธีจ่าย</span>
                </>
              )}
            </button>
          )}

          {/* Cancel button */}
          {status !== "SUCCESS" && (
            <button
              onClick={handleCancelClick}
              className="payment-qr-action"
              style={{
                color: theme.primaryColor,
                border: `2px solid ${theme.primaryColor}`,
              }}
            >
              <span className="payment-qr-action-label">Cancel Payment</span>
              <span className="payment-qr-action-thai">ยกเลิกการชำระเงิน</span>
            </button>
          )}
        </div>

        {status === "TIMEOUT" && (
          <div style={{ textAlign: "center" }}>
            <p style={{ color: "#e94560", fontSize: 18, marginBottom: 12 }}>
              หมดเวลาการชำระเงิน
            </p>
            <button
              className="primary-button"
              onClick={() => navigate("/")}
              style={{
                background: theme.primaryColor,
                color: theme.textButtonColor,
              }}
            >
              กลับหน้าหลัก
            </button>
          </div>
        )}
      </div>

      {/* Cancel Confirmation Modal */}
      {isCancelModalOpen && (
        <div
          style={{
            position: "fixed",
            top: 0,
            left: 0,
            right: 0,
            bottom: 0,
            background: "rgba(0,0,0,0.5)",
            display: "flex",
            alignItems: "center",
            justifyContent: "center",
            zIndex: 1000,
          }}
          onClick={() => setIsCancelModalOpen(false)}
        >
          <div
            onClick={(e) => e.stopPropagation()}
            style={{
              background: "white",
              borderRadius: 20,
              padding: 40,
              maxWidth: 500,
              width: "90%",
              textAlign: "center",
              boxShadow: "0 10px 40px rgba(0,0,0,0.3)",
            }}
          >
            <p
              style={{
                margin: 0,
                fontSize: "1.5rem",
                fontWeight: 600,
                color: "#333",
              }}
            >
              ต้องการยกเลิกการชำระเงิน?
            </p>
            <p
              style={{ margin: "8px 0 24px", fontSize: "1rem", color: "#666" }}
            >
              Are you sure you want to cancel the payment?
            </p>
            <div style={{ display: "flex", gap: 16, justifyContent: "center" }}>
              <button
                onClick={() => setIsCancelModalOpen(false)}
                style={{
                  padding: "14px 40px",
                  borderRadius: 12,
                  fontSize: "1.2rem",
                  fontWeight: 600,
                  cursor: "pointer",
                  border: "none",
                  background: "#f3f4f6",
                  color: "#4b5563",
                }}
              >
                Cancel
              </button>
              <button
                onClick={handleConfirmCancel}
                style={{
                  padding: "14px 40px",
                  borderRadius: 12,
                  fontSize: "1.2rem",
                  fontWeight: 600,
                  cursor: "pointer",
                  border: "none",
                  background: "#e74c3c",
                  color: "#fff",
                }}
              >
                Confirm
              </button>
            </div>
          </div>
        </div>
      )}

      <style>{`
        .payment-spinner-ring {
          animation: paymentSpin 1.2s cubic-bezier(0.5, 0, 0.5, 1) infinite;
        }
        @keyframes paymentSpin {
          0% { transform: rotate(0deg); }
          100% { transform: rotate(360deg); }
        }
      `}</style>
      <ContextMenu
        open={showContextMenu}
        onClose={() => setShowContextMenu(false)}
        onFormatReset={onFormatReset}
        onBeforeClose={onBeforeClose}
      />
    </div>
  );
}

