<script lang="ts">
    import "./confirm-card.css";
    import { onDestroy, onMount } from "svelte";
    import * as ai from "./store.svelte.ts";
    import { commandOutput } from "./format.ts";
    import { commandApprovals, isAutoApprovalAllowed } from "./command-approval.ts";
    import type { SessionInstanceRef } from "./session-identity.ts";
    import { t, errMsg } from "../i18n/index.svelte.ts";
    import { toast } from "../stores/toast.svelte.ts";
    import type { AiTargetKind, CommandProposed, CommandResult } from "./types.ts";
    import { isRawDeviceKind } from "./types.ts";

    let { tabId, instanceId, targetKind, targetSessionId, cmd, result, rejected, active } = $props<{
        tabId: string;
        instanceId: string;
        targetKind: AiTargetKind;
        targetSessionId: string | null;
        cmd: CommandProposed;
        result?: CommandResult;
        rejected?: { reason: string };
        active: boolean;
    }>();

    let askingReason = $state(false);
    let rejectReason = $state("");
    let executing = $state(false);
    let transportRunning = $state(false);
    let resultDeliveryFailed = $state(false);
    let terminating = $state(false);
    // Raw devices (serial/telnet) only: the "submit output" button (distinct
    // from terminate) is in flight.
    let submitting = $state(false);
    let eligibilityReady = $state(false);
    let autoApproveEligible = $state(false);

    const sessionRef = (): SessionInstanceRef => ({ tabId, instanceId });

    let isPending = $derived(!result && !rejected);

    function syncExecutionStatus() {
        const status = ai.commandExecutionStatus(sessionRef(), cmd.id);
        transportRunning = status === "running";
        resultDeliveryFailed = status === "delivery_failed";
        executing = status === "running" || status === "reporting" || status === "delivered";
    }

    // 自动批准只由当前可见 tab 发起。ChatPanel 现在会保活隐藏 tab；如果仍在 onMount
    // 无条件批准，后台 tab 的命令会比旧行为更早执行。active 变 true 时 effect 再检查，
    // UI 上"提议→执行"全程可见，审计 trail 与原行为不变。
    //
    // 重入防御：组件可能被销毁重建（chat list 重新 key 等）。
    // 重建实例的 executing=false，单看 executing 拦不住同一命令卡第二次 approve
    // 会被粘到 PTY 两次（rm/reboot 双执行级别的灾难）。用 store 的 per-execution registry
    // （isCommandRunning）守门：命令还在 in-flight 时拒绝再次自动批准。
    //
    // onMount 只负责恢复已在执行的卡片视觉状态。
    onMount(() => {
        const session = sessionRef();
        autoApproveEligible = commandApprovals.eligibleWhileAllowed(
            session,
            cmd.id,
            isAutoApprovalAllowed(ai.settings(), cmd.kind),
        );
        eligibilityReady = true;
        // Command already in flight when this dialog remounts after a keyed list
        // rebuild. Reflect the running state
        // so the card shows Terminate/Submit instead of a stale Approve button
        // (clicking which would be a no-op now that executeCommand guards on the
        // running map, but a dead button is confusing).
        if (isPending) {
            syncExecutionStatus();
        }
    });

    onDestroy(() => {
        // Keep guards across ordinary keyed-list remounts, but release them
        // when explicit panel/tab teardown removes the whole conversation.
        // The replacement actor cannot start until teardown finishes and gets
        // a fresh timeline, so no later component can reuse this command card.
        if (!ai.isOpen(tabId)) {
            commandApprovals.clear(sessionRef(), cmd.id);
        }
    });

    // Execution can outlive this component (for example, switch to Audit and
    // back). The registry is reactive, so a remounted card still observes a
    // later running → delivery_failed transition and exposes report-only retry.
    $effect(() => {
        if (isPending) syncExecutionStatus();
    });

    // Eligibility is snapshotted when the command arrives. A later settings
    // enable cannot authorize an old proposal; a later disable can still revoke
    // the captured permission before this hidden tab becomes active.
    $effect(() => {
        if (eligibilityReady && autoApproveEligible) {
            autoApproveEligible = commandApprovals.eligibleWhileAllowed(
                sessionRef(),
                cmd.id,
                isAutoApprovalAllowed(ai.settings(), cmd.kind),
            );
        }
    });

    // 历史卡片没有 kind 字段 → autoApproveAllowed 返回 false → 走人审，符合 fail-safe。
    $effect(() => {
        if (
            active
            && eligibilityReady
            && autoApproveEligible
            && isPending
            && !executing
            && !askingReason
            // No danger mode on raw devices: a bare serial peer (firmware / PLC /
            // bootloader) or a telnet peer (core switch, router) is too sensitive
            // to auto-paste into — and the POSIX-oriented blacklist can't catch
            // network-OS dangers (`reload`, `erase startup-config`). Always ask.
            && !isRawDeviceKind(targetKind)
            && !ai.isCommandRunning(sessionRef(), cmd.id)
            && !commandApprovals.wasAttempted(sessionRef(), cmd.id)
        ) {
            void approve();
        }
    });

    // Result/rejected ends every guard for this exact actor + command card. A later
    // actor in the same tab has another instance id and never shares this entry.
    $effect(() => {
        if (result || rejected) {
            commandApprovals.clear(sessionRef(), cmd.id);
        }
    });

    async function approve() {
        if (executing) return;
        const session = sessionRef();
        const retryingResultDelivery = resultDeliveryFailed;
        // Reserve before the first await. Manual approval counts too: if settings
        // become permissive while it runs, the reactive auto path must not fire.
        if (!retryingResultDelivery) {
            commandApprovals.markAttempted(session, cmd.id);
        }
        resultDeliveryFailed = false;
        executing = true;
        transportRunning = !retryingResultDelivery;
        try {
            const liveTargetSessionId = cmd.target_session_id ?? targetSessionId;
            if (!liveTargetSessionId) throw new Error(t("common.disconnected"));
            await ai.executeCommand(session, cmd.id, liveTargetSessionId);
        } catch (e) {
            console.error("[ai] execute failed:", e);
            syncExecutionStatus();
            toast.error(t(
                resultDeliveryFailed
                    ? "ai.cmd.alert.result_delivery_failed"
                    : "ai.cmd.alert.exec_failed",
                { error: errMsg(e) },
            ));
            terminating = false;
            submitting = false;
            return;
        }
        // executeCommand awaits until the result is delivered, so on success the
        // card is already in its final state — reflect it and clear transient flags.
        syncExecutionStatus();
        terminating = false;
        submitting = false;
    }

    async function reject() {
        if (!askingReason) {
            askingReason = true;
            return;
        }
        const reason = rejectReason.trim();
        if (!reason) return;
        try {
            await ai.rejectCommand(sessionRef(), cmd.id, reason);
            askingReason = false;
            rejectReason = "";
        } catch (e) {
            // Close can win this invoke; the dialog is then gone, but the
            // rejected Promise still needs an owner.
            console.warn("[ai] reject command:", e);
        }
    }

    /** ssh/local 执行中点的"提前终止"：发 Ctrl+C；后续 finish() 上报 early_terminated=true。 */
    async function terminate() {
        if (terminating) return;
        terminating = true;
        try {
            await ai.terminateCommand(sessionRef(), cmd.id);
            syncExecutionStatus();
        } catch (e) {
            console.error("[ai] terminate failed:", e);
            syncExecutionStatus();
            terminating = false;
        }
    }

    /**
     * Raw-device-only "submit output": the user watched the device finish
     * responding. Reports the accumulated buffer as a CLEAN result — no Ctrl+C
     * (nothing to interrupt), not early-terminated. A dedicated button, fully
     * separate from terminate, so neither action is overloaded onto the other.
     */
    async function submit() {
        if (submitting) return;
        submitting = true;
        try {
            await ai.submitCommand(sessionRef(), cmd.id);
            syncExecutionStatus();
        } catch (e) {
            // Match approve()'s feedback — otherwise a failed submit looks like a
            // dead button (user clicked, nothing happened, no clue why).
            console.error("[ai] submit failed:", e);
            syncExecutionStatus();
            toast.error(t(
                resultDeliveryFailed
                    ? "ai.cmd.alert.result_delivery_failed"
                    : "ai.cmd.alert.submit_failed",
                { error: errMsg(e) },
            ));
            submitting = false;
        }
    }
</script>

<div class="cmd-card ai-confirm-card surface-flat" class:pending={isPending} class:done={!!result} class:rejected={!!rejected}>
    <div class="head">
        <span class="tag">
            {t("ai.cmd.proposed.tag")}
        </span>
        <code class="cmd" title={cmd.cmd}>{cmd.cmd}</code>
    </div>
    <div class="meta command-meta">
        <div><span class="label">{t("ai.cmd.label.explain")}</span><span class="val" title={cmd.explain}>{cmd.explain}</span></div>
        <div><span class="label">{t("ai.cmd.label.side_effect")}</span><span class="val" title={cmd.side_effect}>{cmd.side_effect}</span></div>
        <div><span class="label">{t("ai.cmd.label.timeout")}</span><span class="val">{cmd.execution.timeout_s}s</span></div>
    </div>

    {#if isPending}
        {#if !askingReason}
            <div class="actions">
                <button class="btn btn-approve" onclick={approve} disabled={executing}>
                    {resultDeliveryFailed ? t("ai.cmd.btn.retry_result") : executing ? t("ai.cmd.btn.executing") : t("ai.cmd.btn.approve")}
                </button>
                {#if transportRunning && isRawDeviceKind(targetKind)}
                    <!-- Raw devices: a dedicated "submit output" button, fully separate
                         from Terminate. The user clicks it when the device has finished
                         responding; it reports the buffer as a clean result. -->
                    <button class="btn btn-submit" onclick={submit} disabled={submitting}>
                        {submitting ? t("ai.cmd.btn.submitting") : t("ai.cmd.btn.submit")}
                    </button>
                {:else if transportRunning}
                    <!-- ack-only 命令（analyze_locally）没 PTY，
                         Terminate 发 Ctrl+C 是 no-op，不该露给用户当 affordance。 -->
                    <button class="btn btn-terminate" onclick={terminate} disabled={terminating}>
                        {terminating ? t("ai.cmd.btn.terminating") : t("ai.cmd.btn.terminate")}
                    </button>
                {:else if !executing && !resultDeliveryFailed}
                    <button class="btn btn-reject" onclick={reject}>{t("ai.cmd.btn.reject")}</button>
                {/if}
            </div>
            {#if transportRunning}
                <div class="hint">{targetKind === "serial" ? t("ai.cmd.hint.executing_serial") : targetKind === "telnet" ? t("ai.cmd.hint.executing_telnet") : t("ai.cmd.hint.executing")}</div>
            {/if}
        {:else}
            <div class="reject-form">
                <input
                    bind:value={rejectReason}
                    placeholder={t("ai.cmd.reject.placeholder")}
                    onkeydown={(e) => { if (e.key === "Enter") reject(); }}
                />
                <button class="btn" onclick={reject} disabled={!rejectReason.trim()}>{t("ai.cmd.reject.submit")}</button>
                <button class="btn btn-ghost" onclick={() => (askingReason = false)}>{t("ai.cmd.reject.cancel")}</button>
            </div>
        {/if}
    {:else if rejected}
        <div class="rejected-note">{t("ai.cmd.rejected_note", { reason: rejected.reason })}</div>
    {:else if result}
        <div class="result">
            <div class="result-meta">
                <span>exit={result.exit_code}</span>
                <span>{result.duration_ms}ms</span>
                {#if result.timed_out}<span class="warn">{t("ai.cmd.warn.timed_out")}</span>{/if}
                {#if result.early_terminated}<span class="warn">{t("ai.cmd.warn.early_terminated")}</span>{/if}
                {#if result.truncated_bytes > 0}<span class="warn">{t("ai.cmd.warn.truncated", { bytes: result.truncated_bytes })}</span>{/if}
            </div>
            <pre class="output">{commandOutput(result.output, result.exit_code) || t("ai.cmd.empty_output")}</pre>
        </div>
    {/if}
</div>
