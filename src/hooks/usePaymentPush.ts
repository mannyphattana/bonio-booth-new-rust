import { useEffect, useRef } from "react";
import { listen } from "@tauri-apps/api/event";
import { appLogger } from "../utils/appLogger";

const CTX = "[usePaymentPush]";

interface PaymentUpdatedEvent {
  type: string;
  data?: { mchOrderNo?: string; status?: string };
}

/**
 * Calls `onPush` as soon as the backend says the QR order `mchOrderNo` was paid.
 *
 * The backend sends `payment-updated` over SSE when Ksher's webhook confirms a payment
 * (bonio-booth-backend PaymentKsherService.notifyMachinePaid). `onPush` should run the
 * screen's normal status check, so the status API stays the only thing that decides a
 * payment went through. The screen keeps polling too: the push can be lost or late.
 */
export function usePaymentPush(mchOrderNo: string, onPush: () => void) {
  const onPushRef = useRef(onPush);
  onPushRef.current = onPush;

  useEffect(() => {
    if (!mchOrderNo) return;
    let unlisten: (() => void) | undefined;
    let cancelled = false;

    listen<PaymentUpdatedEvent>("sse-event", (event) => {
      if (event.payload?.type !== "payment-updated") return;
      if (event.payload.data?.mchOrderNo !== mchOrderNo) return;
      appLogger.info(CTX, `payment-updated pushed for ${mchOrderNo} — checking status now`);
      onPushRef.current();
    }).then((fn) => {
      if (cancelled) fn();
      else unlisten = fn;
    });

    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [mchOrderNo]);
}
