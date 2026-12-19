<script lang="ts">
  import { onMount } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import SettingSwitch from "./SettingSwitch.svelte";
  import * as app from "../stores/app.svelte.ts";
  import * as startup from "../stores/startup.svelte.ts";
  import type { StartupAction } from "../stores/startup.svelte.ts";
  import * as transfers from "../stores/transfers.svelte.ts";
  import { isMac } from "../stores/keymap.svelte.ts";
  import { t, errMsg } from "../i18n/index.svelte.ts";
  import { toast } from "../stores/toast.svelte.ts";
  import Select from "./Select.svelte";
  import Modal from "./Modal.svelte";

  let shells = $state<string[]>([]);
  let selectedShell = $state("");
  /** Custom radio 自己的 path —— 独立持有，切到内置 shell 再回来不丢用户输入。 */
  let customPath = $state("");
  /** 用户选了 Custom 但还没填路径的瞬态标记 —— 不持久化。
   *  避免把占位字符串写进 local_shell 设置导致重启坏 shell。 */
  let pendingCustom = $state(false);
  let startupAction = $state<StartupAction | null>(null);
  let startupBusy = $state(false);
  let verboseLog = $state(true);
  let connectTimeout = $state(10);
  let copyOnSelect = $state(false);
  let confirmCloseTab = $state(false);
  let splitOpensHomeBusy = $state(true);
  let rightClickAction = $state<app.RightClickAction>("menu");
  let ctrlRightClickMenu = $state(false);
  /** Modifier key label for the ctrl+right-click hint — Cmd on macOS, Ctrl elsewhere. */
  const modKey = isMac ? "⌘" : "Ctrl";
  let rightClickOptions = $derived([
    { value: "menu", label: t("settings.shell.right_click_menu") },
    { value: "paste", label: t("settings.shell.right_click_paste") },
    { value: "copyPaste", label: t("settings.shell.right_click_copy_paste") },
  ]);
  let startupOptions = $derived([
    { value: "restore", label: t("settings.shell.startup_restore") },
    ...(shells.length ? [{ value: "local", label: t("settings.shell.startup_local") }] : []),
    { value: "home", label: t("settings.shell.startup_home") },
  ]);
  /** SFTP 并发上限。main.ts 启动时 loadMaxConcurrent 已写过 store，
   *  这里 onMount 再读一次显示当前值。 */
  let sftpMaxConcurrent = $state(transfers.maxConcurrent());
  const sftpBounds = transfers.maxConcurrentBounds();

  /** 用户当前选中的是 Custom 还是某个内置 shell。
   *  pendingCustom（点了 Custom 没填）或 selectedShell 不在 shells 里都算 custom。 */
  let customMode = $derived(pendingCustom || (selectedShell !== "" && !shells.includes(selectedShell)));

  onMount(async () => {
    await app.loadSplitOpensHome();
    splitOpensHomeBusy = false;
  });

  onMount(async () => {
    await loadStartup();
    if (app.capabilities().localPty) {
      selectedShell = await invoke<string | null>("get_setting", { key: "local_shell" }) ?? "";
      if (selectedShell && !shells.includes(selectedShell)) {
        customPath = selectedShell;
      }
    }
    verboseLog = (await invoke<string | null>("get_setting", { key: "verbose_log" })) !== "false";
    const ts = await invoke<string | null>("get_setting", { key: "connect_timeout" });
    if (ts) connectTimeout = parseInt(ts, 10) || 10;
    copyOnSelect = await app.loadCopyOnSelect();
    confirmCloseTab = await app.loadConfirmCloseTab();
    rightClickAction = await app.loadRightClickAction();
    ctrlRightClickMenu = await app.loadCtrlRightClickMenu();
    // SFTP 并发上限：main.ts 启动时已读过持久值进 store，但用户可能在打开 Settings 前
    // 还没 await 完。再读一次确保 input 显示真实当前值。
    await transfers.loadMaxConcurrent();
    sftpMaxConcurrent = transfers.maxConcurrent();
  });

  async function saveShell() {
    await invoke("set_setting", { key: "local_shell", value: selectedShell });
  }

  /** 选中内置 shell —— radio onchange 触发。 */
  function pickShell(sh: string) {
    pendingCustom = false;
    selectedShell = sh;
    saveShell();
  }

  /** 切到 Custom radio：仅在 customPath 已有值时才写入持久化；
   *  没填路径时只切 UI 状态，保留之前 selectedShell 不动，避免存空/占位污染。
   *  幂等：input refocus 时也调用本函数，已经等于 selectedShell 就不重复 invoke。 */
  function pickCustom() {
    pendingCustom = true;
    const v = customPath.trim();
    if (v && v !== selectedShell) {
      selectedShell = v;
      saveShell();
    }
  }

  /** Custom input blur：把 input 内容写回 selectedShell。 */
  function onCustomBlur() {
    const v = customPath.trim();
    if (v && pendingCustom) {
      selectedShell = v;
      saveShell();
    }
  }

  async function saveVerbose() {
    await invoke("set_setting", { key: "verbose_log", value: String(verboseLog) });
  }

  async function loadStartup() {
    if (startupBusy) return;
    startupBusy = true;
    try {
      const [action, availableShells] = await Promise.all([startup.action(), startup.availableShells()]);
      shells = availableShells;
      startupAction = action === "local" && !shells.length ? "home" : action;
    } catch (error) {
      startupAction = null;
      toast.error(errMsg(error));
    } finally {
      startupBusy = false;
    }
  }

  async function saveStartup(action: StartupAction) {
    startupBusy = true;
    try {
      await startup.setAction(action);
    } catch (error) {
      toast.error(errMsg(error));
    } finally {
      startupBusy = false;
      await loadStartup();
    }
  }

  async function saveTimeout() {
    const val = Math.max(1, Math.min(300, connectTimeout));
    connectTimeout = val;
    await invoke("set_setting", { key: "connect_timeout", value: String(val) });
  }

  async function saveCopyOnSelect() {
    await app.setCopyOnSelect(copyOnSelect);
  }

  async function saveConfirmCloseTab() {
    await app.setConfirmCloseTab(confirmCloseTab);
  }

  async function saveSplitOpensHome(event: Event) {
    splitOpensHomeBusy = true;
    const input = event.currentTarget as HTMLInputElement;
    try {
      await app.setSplitOpensHome(input.checked);
    } catch (error) {
      toast.error(errMsg(error));
    } finally {
      input.checked = app.splitOpensHome();
      splitOpensHomeBusy = false;
    }
  }

  /** Right-click change awaiting confirmation — non-null opens the dialog.
   *  Only leaving "menu" needs one: that transition hides the system menu
   *  (the copy/paste entry point); every other switch changes nothing visible. */
  let pendingRightClick = $state<app.RightClickAction | null>(null);

  function saveRightClickAction(v: app.RightClickAction) {
    if (v !== "menu" && app.rightClickAction() === "menu") {
      pendingRightClick = v;
      return;
    }
    void app.setRightClickAction(v);
  }

  function confirmRightClick() {
    if (pendingRightClick) void app.setRightClickAction(pendingRightClick);
    pendingRightClick = null;
  }

  /** bind:value already moved the select; resync it to the committed value. */
  function cancelRightClick() {
    rightClickAction = app.rightClickAction();
    pendingRightClick = null;
  }

  async function saveCtrlRightClickMenu() {
    await app.setCtrlRightClickMenu(ctrlRightClickMenu);
  }

  async function saveSftpMaxConcurrent() {
    const clamped = Math.max(sftpBounds.min, Math.min(sftpBounds.max, sftpMaxConcurrent | 0));
    sftpMaxConcurrent = clamped;
    await transfers.setMaxConcurrent(clamped);
  }
</script>

<svelte:window onfocus={loadStartup} />

<div class="page">
  {#if app.capabilities().localPty}
    <div class="section-label" id="local-shell-label">{t("settings.shell.local_shell")}</div>
  {/if}
  <div class="card surface-raised shell-card">
    {#if app.capabilities().localPty}
      <div class="shell-hint">
        {t("settings.shell.pick_hint")}
      </div>
      <div class="radio-group" role="radiogroup" aria-labelledby="local-shell-label">
        {#each shells as sh, i}
          {@const id = `shell-r-${i}`}
          {@const basename = (sh.split("/").pop() || sh).toUpperCase()}
          <div class="radio-option">
            <input type="radio" id={id} name="local-shell" class="radio-state"
                   value={sh} checked={!customMode && (selectedShell === sh || (!selectedShell && shells[0] === sh))}
                   onchange={() => pickShell(sh)} />
            <label for={id} class="radio-label">
              <span class="info">
                <span class="name">{basename}</span>
                <span class="path">({sh})</span>
              </span>
            </label>
          </div>
        {/each}
        <div class="radio-option">
          <input type="radio" id="shell-r-custom" name="local-shell" class="radio-state"
                 checked={customMode}
                 onchange={pickCustom} />
          <label for="shell-r-custom" class="radio-label">
            <span class="info">
              <span class="name">{t("settings.shell.custom")}</span>
              <input class="custom-input" type="text"
                     bind:value={customPath}
                     placeholder={t("settings.shell.custom_placeholder")}
                     onfocus={() => pickCustom()}
                     onblur={onCustomBlur} />
            </span>
          </label>
        </div>
      </div>
      <div class="setting-divider"></div>
    {/if}
    <div class="setting-row action-row">
      <div class="setting-body">
        <label for="startup-action" class="setting-title">{t("settings.shell.startup_action")}</label>
        {#if startupAction === "restore"}
          <div class="setting-desc">{t("settings.shell.startup_restore_desc")}</div>
        {/if}
      </div>
      <div class="action-select">
        <Select id="startup-action" bind:value={startupAction} options={startupOptions}
          disabled={startupBusy || startupAction === null}
          placeholder={startupBusy ? t("common.loading") : ""}
          onchange={(value) => saveStartup(value as StartupAction)} />
      </div>
    </div>
  </div>

  <div class="section-label">{t("settings.shell.connection_settings")}</div>
  <div class="card surface-raised connection-card">
    <div class="setting-row">
      <div class="setting-body">
        <label for="connect-timeout" class="setting-title">{t("settings.shell.timeout_label")}</label>
        <div id="connect-timeout-hint" class="setting-desc">{t("settings.shell.timeout_hint")}</div>
      </div>
      <input id="connect-timeout" type="number" bind:value={connectTimeout} min="1" max="300"
        aria-describedby="connect-timeout-hint" onblur={saveTimeout}
        onkeydown={(e) => { if (e.key === "Enter") saveTimeout(); }} />
    </div>

    <div class="setting-divider"></div>

    <div class="setting-row">
      <div class="setting-body">
        <label for="sftp-concurrent" class="setting-title">{t("settings.shell.sftp_concurrent_label")}</label>
        <div id="sftp-concurrent-hint" class="setting-desc">{t("settings.shell.sftp_concurrent_hint", {
          min: sftpBounds.min, max: sftpBounds.max, def: sftpBounds.def,
        })}</div>
      </div>
      <input id="sftp-concurrent" type="number" bind:value={sftpMaxConcurrent}
        min={sftpBounds.min} max={sftpBounds.max} aria-describedby="sftp-concurrent-hint"
        onblur={saveSftpMaxConcurrent}
        onkeydown={(e) => { if (e.key === "Enter") saveSftpMaxConcurrent(); }} />
    </div>

    <div class="setting-divider"></div>

    <SettingSwitch id="ssh-connection-log"
      title={t("settings.shell.verbose_log")}
      description={t("settings.shell.verbose_log_desc")}
      bind:checked={verboseLog} onchange={saveVerbose} />
  </div>

  <div class="section-label">{t("settings.shell.interaction")}</div>
  <!-- 终端交互：选中即复制、关闭标签确认、分屏首页与右键动作合在一张卡片，
       "行 + 分隔线 + 行"结构，跟命令块卡片同款，避免控件割裂。 -->
  <div class="card surface-raised mouse-card">
    <SettingSwitch id="copy-on-select"
      title={t("settings.shell.copy_on_select")}
      description={t("settings.shell.copy_on_select_desc")}
      bind:checked={copyOnSelect} onchange={saveCopyOnSelect} />

    <div class="setting-divider"></div>

    <SettingSwitch id="confirm-close-tab"
      title={t("settings.shell.confirm_close_tab")}
      description={t("settings.shell.confirm_close_tab_desc")}
      bind:checked={confirmCloseTab} onchange={saveConfirmCloseTab} />

    <div class="setting-divider"></div>

    <div class="setting-row">
      <div class="setting-body">
        <label for="split-opens-home" class="setting-title" class:on={app.splitOpensHome()} class:off={!app.splitOpensHome()}>{t("settings.shell.split_opens_home")}</label>
        <div id="split-opens-home-hint" class="setting-desc">{t("settings.shell.split_opens_home_desc")}</div>
      </div>
      <label class="switch">
        <input id="split-opens-home" type="checkbox" checked={app.splitOpensHome()}
          disabled={splitOpensHomeBusy} aria-describedby="split-opens-home-hint" onchange={saveSplitOpensHome} />
        <span class="slider"></span>
      </label>
    </div>

    <div class="setting-divider"></div>

    <div class="setting-row action-row">
      <div class="setting-body">
        <label for="rca-select" class="setting-title">{t("settings.shell.right_click")}</label>
        <div class="setting-desc">{t("settings.shell.right_click_desc")}</div>
      </div>
      <div class="action-select">
        <Select id="rca-select" bind:value={rightClickAction}
                options={rightClickOptions}
                onchange={(v) => saveRightClickAction(v as app.RightClickAction)} />
      </div>
    </div>
  </div>

  <!-- Leaving "menu" hides the system right-click menu (entry point for many
       features), so it needs an explicit confirm before committing. -->
  {#if pendingRightClick}
    {@const actionLabel = rightClickOptions.find((o) => o.value === pendingRightClick)?.label ?? ""}
    <Modal onClose={cancelRightClick} class="stack"
           aria-labelledby="rca-confirm-title" aria-describedby="rca-confirm-body">
      <h3 id="rca-confirm-title" class="dialog-title">{t("settings.shell.right_click_confirm_title")}</h3>
      <div id="rca-confirm-body" class="dialog-body">{t("settings.shell.right_click_confirm_body", { action: actionLabel })}</div>
      <div class="dialog-hint">{t("settings.shell.right_click_confirm_hint")}</div>
      <SettingSwitch id="ctrl-right-click-menu"
        title={t("settings.shell.ctrl_right_click_menu", { mod: modKey })}
        description={t("settings.shell.ctrl_right_click_menu_desc", { mod: modKey })}
        bind:checked={ctrlRightClickMenu} onchange={saveCtrlRightClickMenu} />
      <div class="modal-actions">
        <button class="btn btn-sm" onclick={cancelRightClick}>{t("common.cancel")}</button>
        <button class="btn btn-sm btn-primary" onclick={confirmRightClick}>{t("settings.shell.right_click_confirm_ok")}</button>
      </div>
    </Modal>
  {/if}

</div>

<style>
  .page { padding: 24px; display: flex; flex-direction: column; gap: 16px; }

  /* 卡片：复用全局 .card.surface-raised，本地只加 padding + 内布局，
     跟 SyncScreen / AiSettings 同款。 */
  .shell-card,
  .connection-card,
  .mouse-card {
    padding: 18px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  /* 提示文本：跟 SyncScreen .pat-hint 同一档（11px / text-dim / 行高 1.5）。 */
  .shell-hint {
    font-size: 11px;
    color: var(--text-dim);
    line-height: 1.5;
  }

  .radio-group {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .radio-label { flex: 1; min-width: 0; }

  /* 文字：name + path 单行 inline 排列。
     opacity 1 不衰减 —— 之前 0.6→1 的微交互是参考里 `:focus ~` 那套的辅助效果，
     focus 部分删了之后留着反而让 Custom 行的 input placeholder 也跟着淡到 0.36
     几乎看不见。状态对比交给 name 的 accent 配色就够。 */
  .info {
    flex: 1;
    display: inline-flex;
    align-items: baseline;
    gap: 8px;
    min-width: 0;
  }
  .name {
    font-size: 13px;
    font-weight: 600;
    color: var(--text);
    letter-spacing: 0.04em;
    flex-shrink: 0;
  }
  .radio-state:checked ~ .radio-label .name { color: var(--accent); }
  .path {
    font-size: 11px;
    color: var(--text-dim);
    font-family: var(--term-font);
    word-break: break-all;
  }

  /* Custom radio 行的 input 紧贴 name 后面，跟其它行的 path 同槽位、同样式（dim/monospace）。
     placeholder 写 "(/usr/local/bin/fish)"，括号风格跟内置行的 (/bin/zsh) 一致。 */
  .custom-input {
    flex: 1;
    background: transparent;
    border: none;
    box-shadow: none;
    padding: 0;
    font-size: 11px;
    font-family: var(--term-font);
    color: var(--text-dim);
    border-radius: 0;
    min-width: 0;
  }
  .custom-input:focus { outline: none; color: var(--text); }
  .custom-input::placeholder { color: var(--text-dim); opacity: 0.6; }

  .connection-card input[type="number"] {
    width: 80px;
    flex-shrink: 0;
  }

  /* 动作下拉框：定宽靠右，窄窗口换行并限制在卡片内。 */
  .action-row { flex-wrap: wrap; }
  .action-row .setting-body { flex-basis: 180px; }
  .action-select { width: 260px; max-width: 100%; flex-shrink: 0; margin-left: auto; }

  /* Right-click confirm dialog — shell (scrim + card) comes from Modal.svelte,
     title/body typography from global .dialog-title/.dialog-body. */
  .dialog-hint {
    font-size: 11px;
    color: var(--text-dim);
    line-height: 1.5;
  }
</style>
