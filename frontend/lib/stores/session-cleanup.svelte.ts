import { invoke } from "@tauri-apps/api/core";
import { errMsg, t } from "../i18n/index.svelte.ts";
import { createSessionCleanupRegistry, type PendingSessionCleanup } from "../terminal/session-cleanup.ts";
import { toast } from "./toast.svelte.ts";

const STATUS_INTERVAL_MS = 5000;
const STATUS_BATCH_SIZE = 256;
let pending = $state<PendingSessionCleanup[]>([]);
let observers = 0;
let statusTimer: ReturnType<typeof setTimeout> | null = null;
let statusPending = false;
let statusGeneration = 0;
const registry = createSessionCleanupRegistry((failure) => {
  pending = registry.pending();
  scheduleStatusCheck();
  if (failure) toast.error(t("session.cleanup_failed", { label: failure.label, error: errMsg(failure.error) }));
});

/** Each webview owns its cleanup ledger for the lifetime of its session owner. */
export const sessionCleanupScope = registry.forScope;

export function failedSessionCleanups() {
  return pending.flatMap((item) => item.status.kind === "failed"
    ? [{ sessionId: item.sessionId, label: item.label, error: item.status.error }]
    : []);
}

function clearStatusTimer(): void {
  if (statusTimer !== null) clearTimeout(statusTimer);
  statusTimer = null;
}

function scheduleStatusCheck(): void {
  if (!observers || failedSessionCleanups().length === 0) {
    clearStatusTimer();
    return;
  }
  if (statusPending || statusTimer !== null) return;
  statusTimer = setTimeout(() => {
    statusTimer = null;
    void checkClosedSessions();
  }, STATUS_INTERVAL_MS);
}

async function checkClosedSessions(): Promise<void> {
  const sessionIds = failedSessionCleanups().map(item => item.sessionId);
  if (!observers || sessionIds.length === 0) return;
  const generation = statusGeneration;
  statusPending = true;
  try {
    for (let offset = 0; offset < sessionIds.length; offset += STATUS_BATCH_SIZE) {
      if (!observers || generation !== statusGeneration) break;
      const batch = sessionIds.slice(offset, offset + STATUS_BATCH_SIZE);
      try {
        // Query the owner's registry only. Reissuing close here would change retry
        // timing and could send additional remote requests while cleanup is pending.
        const closed = await invoke<string[]>("session_cleanup_status", { sessionIds: batch });
        if (observers && generation === statusGeneration) {
          const requested = new Set(batch);
          registry.confirmClosed(closed.filter(id => requested.has(id)));
        }
      } catch (error) {
        // A failed batch must not prevent later sessions from being checked.
        console.warn("[session-cleanup] status check failed:", error);
      }
    }
  } finally {
    statusPending = false;
    scheduleStatusCheck();
  }
}

/** Each window checks only its own sessions until the backend confirms closure. */
export function observeSessionCleanupStatus(): () => void {
  observers += 1;
  scheduleStatusCheck();
  let stopped = false;
  return () => {
    if (stopped) return;
    stopped = true;
    observers -= 1;
    if (!observers) {
      statusGeneration += 1;
      clearStatusTimer();
    }
  };
}

export async function retrySessionCleanup(sessionId: string): Promise<void> {
  try {
    await registry.retry(sessionId);
  } catch {
    // The registry already reported the failure and retained it for retry.
  }
}
