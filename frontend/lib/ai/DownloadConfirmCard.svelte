<script lang="ts">
    import "./confirm-card.css";
    import { onDestroy, onMount } from "svelte";
    import { invoke } from "@tauri-apps/api/core";
    import * as ai from "./store.svelte.ts";
    import { commandApprovals, isAutoApprovalAllowed } from "./command-approval.ts";
    import type { SessionInstanceRef } from "./session-identity.ts";
    import { t, errMsg } from "../i18n/index.svelte.ts";
    import { toast } from "../stores/toast.svelte.ts";
    import type { DownloadProposal, DownloadResult } from "./types.ts";

    // Dedicated approval card for download_file. Independent data
    // model (DownloadProposal / DownloadResult). Ack-only: approve just acks
    // via ai_command_result (shared approve channel, by id); the backend does
    // the file transfer itself, no PTY execution.
    let { tabId, instanceId, proposal, result, rejected, active } = $props<{
        tabId: string;
        instanceId: string;
        proposal: DownloadProposal;
        result?: DownloadResult;
        rejected?: { reason: string };
        active: boolean;
    }>();

    let askingReason = $state(false);
    let rejectReason = $state("");
    let executing = $state(false);
    let eligibilityReady = $state(false);
    let autoApproveEligible = $state(false);

    const sessionRef = (): SessionInstanceRef => ({ tabId, instanceId });
    let isPending = $derived(!result && !rejected);

    onMount(() => {
        autoApproveEligible = commandApprovals.eligibleWhileAllowed(
            sessionRef(),
            proposal.id,
            isAutoApprovalAllowed(ai.settings(), "download_file"),
        );
        eligibilityReady = true;
        if (isPending && commandApprovals.isAcknowledged(sessionRef(), proposal.id)) {
            executing = true;
        }
    });

    onDestroy(() => {
        if (!ai.isOpen(tabId)) commandApprovals.clear(sessionRef(), proposal.id);
    });

    // A later settings disable revokes the arrival snapshot before any auto run.
    $effect(() => {
        if (eligibilityReady && autoApproveEligible) {
            autoApproveEligible = commandApprovals.eligibleWhileAllowed(
                sessionRef(),
                proposal.id,
                isAutoApprovalAllowed(ai.settings(), "download_file"),
            );
        }
    });

    // Auto-approve only from the visible tab; re-entry guarded by the registry
    // so a remount can never double-ack the same proposal.
    $effect(() => {
        if (
            active
            && eligibilityReady
            && autoApproveEligible
            && isPending
            && !executing
            && !askingReason
            && !commandApprovals.isAcknowledged(sessionRef(), proposal.id)
            && !commandApprovals.wasAttempted(sessionRef(), proposal.id)
        ) {
            void approve();
        }
    });

    $effect(() => {
        if (result || rejected) commandApprovals.clear(sessionRef(), proposal.id);
    });

    async function approve() {
        if (executing) return;
        const session = sessionRef();
        if (commandApprovals.isAcknowledged(session, proposal.id)) return;
        commandApprovals.markAttempted(session, proposal.id);
        executing = true;
        commandApprovals.markAcknowledged(session, proposal.id);
        try {
            await invoke("ai_command_result", {
                tabId,
                instanceId,
                toolCallId: proposal.id,
                exitCode: 0,
                output: "",
                timedOut: false,
                earlyTerminated: false,
            });
        } catch (e) {
            commandApprovals.clearAcknowledged(session, proposal.id);
            executing = false;
            toast.error(t("ai.cmd.alert.exec_failed", { error: errMsg(e) }));
        }
    }

    async function reject() {
        if (!askingReason) {
            askingReason = true;
            return;
        }
        const reason = rejectReason.trim();
        if (!reason) return;
        try {
            await ai.rejectCommand(sessionRef(), proposal.id, reason);
            askingReason = false;
            rejectReason = "";
        } catch (e) {
            // Close/reject can win this invoke (card already gone). Surface it
            // rather than swallowing — mirrors approve()'s catch.
            toast.error(t("ai.cmd.alert.exec_failed", { error: errMsg(e) }));
        }
    }
</script>

<div class="dl-card ai-confirm-card surface-flat" class:pending={isPending} class:done={!!result} class:rejected={!!rejected}>
    <div class="head">
        <span class="tag">{t("ai.dl.tag")}</span>
        <code class="target" title={proposal.remote_path}>{proposal.remote_path}</code>
    </div>
    <div class="meta">
        <span>{t("ai.dl.meta", { max_mb: proposal.max_mb })}</span>
        <code class="dest" title={proposal.dest_dir}>{proposal.dest_dir}</code>
    </div>

    {#if isPending}
        {#if !askingReason}
            <div class="actions">
                <button class="btn btn-approve" onclick={approve} disabled={executing}>
                    {executing ? t("ai.dl.running") : t("ai.dl.allow")}
                </button>
                <button class="btn btn-reject" onclick={reject}>{t("ai.dl.reject")}</button>
            </div>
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
        <div class="result result-summary">
            <span class="output" title={result.summary}>{result.summary || t("ai.dl.done")}</span>
            {#if !result.ok}
                <span class="warn">{t("ai.dl.failed")}</span>
            {/if}
            <span class="dur">{result.duration_ms}ms</span>
        </div>
    {/if}
</div>

<style>
    .meta {
        margin-top: 4px;
        display: flex;
        gap: 8px;
        align-items: baseline;
        font-size: 11px;
        color: var(--text-dim);
    }
    .dest {
        font-family: var(--term-font);
        font-size: 11px;
        flex: 1;
        min-width: 0;
        white-space: nowrap;
        overflow: hidden;
        text-overflow: ellipsis;
    }
</style>
