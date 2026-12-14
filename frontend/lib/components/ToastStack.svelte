<script lang="ts">
    import { toasts } from "../stores/toast.svelte.ts";

    // Toast 默认只显示文字并自动消失。按钮暂时只允许用于鸿蒙 USB 串口关闭失败后的重试。
    // 现有重试入口在「设置 → 连接清单」。其他场景要在 toast 上加按钮，须先与项目负责人确认。
</script>

<div class="toast-stack" role="status" aria-atomic="false" aria-relevant="additions">
    {#each [...toasts()].reverse() as item (item.id)}
        <div class="toast toast-{item.kind} surface-raised">{item.message}</div>
    {/each}
</div>

<style>
    .toast-stack {
        position: fixed;
        top: calc(16px + env(safe-area-inset-top, 0px));
        right: calc(16px + env(safe-area-inset-right, 0px));
        z-index: 1000;
        display: flex;
        flex-direction: column;
        gap: 8px;
        max-width: min(420px, calc(100vw - 32px - env(safe-area-inset-left, 0px) - env(safe-area-inset-right, 0px)));
        max-height: calc(100dvh - 32px - env(safe-area-inset-top, 0px) - env(safe-area-inset-bottom, 0px));
        overflow: hidden;
        pointer-events: none;
    }
    .toast {
        padding: calc(10px * var(--density)) calc(14px * var(--density));
        border-radius: var(--radius-sm);
        background: var(--bg);
        box-shadow: var(--raised);
        color: var(--text);
        font-family: inherit;
        font-size: 13px;
        text-align: left;
        animation: slide-in 0.15s ease-out;
        overflow-wrap: anywhere;
        white-space: pre-line;
        flex-shrink: 0;
    }
    .toast-error { border-left: 3px solid var(--error); }
    .toast-success { border-left: 3px solid var(--success); }
    .toast-info { border-left: 3px solid var(--accent); }
    @media (prefers-reduced-motion: reduce) {
        .toast { animation: none; }
    }
    @keyframes slide-in {
        from { transform: translateX(16px); opacity: 0; }
        to { transform: translateX(0); opacity: 1; }
    }
</style>
