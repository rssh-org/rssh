<script lang="ts">
  import { onMount } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import * as app from "../stores/app.svelte.ts";
  import type { Credential, Profile, Group, SshAlgorithmCatalog, SshAlgorithms, SshProxy } from "../stores/app.svelte.ts";
  import { toast } from "../stores/toast.svelte.ts";
  import { t, errMsg } from "../i18n/index.svelte.ts";
  import type { MessageKey } from "../i18n/locales/en.ts";
  import Select from "./Select.svelte";
  import { connectionCopyName } from "./connection-editor.ts";

  let { id = null, copyFromId = null }: { id?: string | null; copyFromId?: string | null } = $props();
  type AlgorithmCategory = keyof SshAlgorithms;

  const emptyAlgorithms = (): SshAlgorithms => ({
    kex: [],
    key: [],
    cipher: [],
    mac: [],
    compression: [],
  });
  const algorithmCategories: Array<{ id: AlgorithmCategory; labelKey: MessageKey }> = [
    { id: "kex", labelKey: "profile.algorithms.kex" },
    { id: "key", labelKey: "profile.algorithms.key" },
    { id: "cipher", labelKey: "profile.algorithms.cipher" },
    { id: "mac", labelKey: "profile.algorithms.mac" },
    { id: "compression", labelKey: "profile.algorithms.compression" },
  ];

  let name = $state(""); let host = $state(""); let port = $state(22);
  // credential_id 必填：空串 placeholder 仅用于 select 初始值，Save 按钮在
  // 未选时 disabled。后端 add/edit 入口也校验，前端的禁用只是少一次往返。
  let credentialId = $state("");
  let method = $state<"direct" | "bastion" | SshProxy["kind"]>("direct");
  let bastionId = $state<string | null>(null);
  const proxies = $state({
    socks5: { host: "", port: 1080 },
    http: { host: "", port: 8080 },
  });
  let proxy = $derived(method === "socks5" || method === "http" ? proxies[method] : null);
  let shellCommand = $state("");
  let terminalEncoding = $state<Profile["terminal_encoding"]>("utf-8");
  let credentials = $state<Credential[]>([]);
  let profiles = $state<Profile[]>([]);
  let groups = $state<Group[]>([]);
  let groupId = $state<string | null>(null);
  let algorithmCatalog = $state<SshAlgorithmCatalog | null>(null);
  let algorithms = $state<SshAlgorithms>(emptyAlgorithms());
  let loading = $state(true);
  let loadError = $state<string | null>(null);
  let saving = $state(false);

  let proxyError = $derived.by(() => {
    if (!proxy) return "";
    const address = proxy.host.trim();
    if (!address || /[\s/@]/.test(address)
      || !Number.isInteger(proxy.port) || proxy.port < 1 || proxy.port > 65535) {
      return t("error.ssh_proxy_invalid");
    }
    return "";
  });

  /** 下拉选项 —— 列表动态，跟随 onMount 拉到的数据。 */
  let credentialOptions = $derived(
    credentials.map((c) => ({ value: c.id, label: `${c.name} (${c.username})` })),
  );
  let bastionOptions = $derived(profiles
    .filter(p => p.id !== id)
    .map(p => ({ value: p.id, label: `${p.name} (${p.host}:${p.port})` })));
  let groupOptions = $derived([
    { value: null, label: t("profile.none") },
    ...groups.map((g) => ({ value: g.id, label: g.name })),
  ]);
  let algorithmSelectionComplete = $derived(
    algorithmCategories.every((category) => {
      const supported = algorithmCatalog?.supported[category.id] ?? [];
      return algorithms[category.id].some((name) => supported.includes(name));
    }),
  );
  let canSave = $derived(!loading && !loadError && !saving && !!name && !!host && !!credentialId
    && algorithmSelectionComplete && !proxyError
    && (method !== "bastion" || bastionOptions.some(p => p.value === bastionId)));

  onMount(async () => {
    try {
      [credentials, profiles, groups, algorithmCatalog] = await Promise.all([
        app.loadCredentials(),
        app.loadProfiles(),
        app.loadGroups(),
        invoke<SshAlgorithmCatalog>("ssh_algorithm_catalog"),
      ]);
      algorithms = cloneAlgorithms(algorithmCatalog.defaults);
      // `id` is the update target. `copyFromId` is only a hydrate source, so a
      // copied profile always reaches create_profile with a fresh UUID.
      const sourceId = id ?? copyFromId;
      if (sourceId) {
        const p = await invoke<Profile>("get_profile", { id: sourceId });
        name = copyFromId ? connectionCopyName(p.name) : p.name;
        host = p.host; port = p.port;
        credentialId = p.credential_id ?? ""; bastionId = p.bastion_profile_id;
        method = p.proxy?.kind ?? (bastionId == null ? "direct" : "bastion");
        if (p.proxy) proxies[p.proxy.kind] = p.proxy;
        shellCommand = p.init_command ?? "";
        terminalEncoding = p.terminal_encoding ?? "utf-8";
        groupId = p.group_id ?? null;
        algorithms = cloneAlgorithms(p.algorithms ?? algorithmCatalog.defaults);
      }
    } catch (error) {
      loadError = errMsg(error);
    } finally {
      loading = false;
    }
  });

  function cloneAlgorithms(value: SshAlgorithms): SshAlgorithms {
    return {
      kex: [...(value.kex ?? [])],
      key: [...(value.key ?? [])],
      cipher: [...(value.cipher ?? [])],
      mac: [...(value.mac ?? [])],
      compression: [...(value.compression ?? [])],
    };
  }

  function checked(category: AlgorithmCategory, name: string) {
    return algorithms[category].includes(name);
  }

  function toggleAlgorithm(category: AlgorithmCategory, name: string) {
    const current = algorithms[category];
    const next = current.includes(name)
      ? current.filter((item) => item !== name)
      : [...current, name];
    algorithms = { ...algorithms, [category]: next };
  }

  function resetAlgorithms() {
    if (!algorithmCatalog) return;
    algorithms = cloneAlgorithms(algorithmCatalog.defaults);
  }

  async function save() {
    if (!canSave) return;
    saving = true;
    try {
      const profile = {
        id: id ?? crypto.randomUUID(),
        name, host, port,
        credential_id: credentialId,
        bastion_profile_id: method === "bastion" ? bastionId : null,
        proxy: proxy ? { kind: method, host: proxy.host.trim(), port: proxy.port } : null,
        init_command: shellCommand || null,
        terminal_encoding: terminalEncoding,
        group_id: groupId || null,
        algorithms,
      };
      if (id) await invoke("update_profile", { profile });
      else await invoke("create_profile", { profile });
      app.navigate("connections");
    } catch (e: any) { toast.error(`${t("toast.error.save")}: ${errMsg(e)}`); }
    finally { saving = false; }
  }
</script>

<div class="form" aria-busy={loading}>
    {#if loadError}
      <div class="form-error load-error" role="alert">{loadError}</div>
    {/if}
    <fieldset class="connection-section">
      <legend>{t("profile.section.general")}</legend>
      <div class="row">
        <div class="field">
          <label for="profile-name">{t("profile.name")}</label>
          <input id="profile-name" type="text" bind:value={name} placeholder={t("profile.placeholder.name")} />
        </div>
        <div class="field">
          <label for="profile-group">{t("profile.group")} {t("common.optional")}</label>
          <Select id="profile-group" bind:value={groupId} options={groupOptions} />
        </div>
      </div>
    </fieldset>
    <fieldset class="connection-section">
      <legend>{t("profile.section.connection")}</legend>
      <div class="address-row">
        <div class="field">
          <label for="profile-host">{t("profile.host")}</label>
          <input id="profile-host" type="text" bind:value={host} placeholder={t("profile.placeholder.host")} />
        </div>
        <div class="field">
          <label for="profile-port">{t("profile.port")}</label>
          <input id="profile-port" type="number" bind:value={port} min="1" max="65535" />
        </div>
      </div>
      <div class="row">
        <div class="field">
          <label for="profile-credential">{t("profile.credential")}</label>
          <Select id="profile-credential" bind:value={credentialId} options={credentialOptions} placeholder={t("profile.select_credential")} />
        </div>
        <div class="field">
          <label for="profile-connection-method">{t("profile.connection_method")}</label>
          <Select id="profile-connection-method" bind:value={method} options={[
            { value: "direct", label: t("profile.direct") },
            { value: "bastion", label: t("profile.jump_host") },
            { value: "socks5", label: "SOCKS5" },
            { value: "http", label: "HTTP CONNECT" },
          ]} />
        </div>
      </div>
      {#if method === "bastion"}
        <div class="field">
          <label for="profile-bastion">{t("profile.bastion")}</label>
          <Select id="profile-bastion" bind:value={bastionId} options={bastionOptions}
            disabled={!bastionOptions.length}
            placeholder={t(bastionOptions.length ? "profile.select_bastion" : "profile.no_bastion")} />
        </div>
      {:else if proxy}
        <div class="address-row">
          <div class="field">
            <label for="profile-proxy-host">{t("profile.proxy_host")}</label>
            <input id="profile-proxy-host" type="text" bind:value={proxy.host} placeholder="127.0.0.1" />
          </div>
          <div class="field">
            <label for="profile-proxy-port">{t("profile.proxy_port")}</label>
            <input id="profile-proxy-port" type="number" bind:value={proxy.port} min="1" max="65535" />
          </div>
        </div>
        {#if proxyError}
          <p class="form-error" role="alert">{proxyError}</p>
        {/if}
      {/if}
    </fieldset>
    <fieldset class="connection-section">
      <legend>{t("profile.section.terminal")}</legend>
      <div class="row">
        <div class="field">
          <label for="profile-init-command">{t("profile.init_command")} {t("common.optional")}</label>
          <input id="profile-init-command" type="text" bind:value={shellCommand} placeholder={t("profile.placeholder.init")} />
        </div>
        <div class="field">
          <label for="profile-terminal-encoding">{t("profile.terminal_encoding")}</label>
          <Select id="profile-terminal-encoding" bind:value={terminalEncoding} options={[
            { value: "utf-8", label: "UTF-8" },
            { value: "gbk", label: "GBK" },
          ]} />
        </div>
      </div>
    </fieldset>
    <details class="algorithm-panel">
      <summary>{t("profile.algorithms")}</summary>
      {#if algorithmCatalog}
        <div class="algorithm-actions">
          <button type="button" class="btn btn-sm" onclick={resetAlgorithms}>
            {t("profile.algorithms.reset")}
          </button>
        </div>
        {#each algorithmCategories as category}
          <fieldset class="algorithm-category">
            <legend>{t(category.labelKey)}</legend>
            <div class="algorithm-list">
              {#each algorithmCatalog.supported[category.id] as algorithm}
                <label class="algorithm-option">
                  <input
                    type="checkbox"
                    checked={checked(category.id, algorithm)}
                    onchange={() => toggleAlgorithm(category.id, algorithm)}
                  />
                  <span>{algorithm}</span>
                </label>
              {/each}
            </div>
          </fieldset>
        {/each}
        {#if !algorithmSelectionComplete}
          <p class="form-error">{t("profile.algorithms.empty")}</p>
        {/if}
      {/if}
    </details>
  <div class="form-actions">
    <button type="button" class="btn btn-accent btn-sm" onclick={save} disabled={!canSave}>
      {loading ? t("common.loading") : saving ? t("common.saving") : t("common.save")}
    </button>
    <button type="button" class="btn btn-sm" onclick={() => app.navigate("connections")}>{t("common.cancel")}</button>
  </div>
</div>

<style>
  .form { display: flex; flex-direction: column; gap: 10px; }
  .row, .address-row {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 200px), 1fr));
    gap: 8px;
  }
  .address-row { grid-template-columns: minmax(0, 1fr) clamp(96px, 20%, 132px); }
  .field { display: flex; flex-direction: column; gap: 4px; min-width: 0; }
  .field input { width: 100%; min-width: 0; }
  .form-actions { display: flex; justify-content: flex-end; gap: 10px; margin-top: 8px; }
  .algorithm-panel {
    border: 1px solid var(--divider);
    border-radius: 8px;
    padding: 10px 12px;
  }
  .algorithm-panel summary {
    cursor: pointer;
    font-weight: 600;
  }
  .algorithm-actions {
    display: flex;
    justify-content: flex-end;
    margin: 10px 0;
  }
  .algorithm-category {
    min-width: 0;
    border: 0;
    margin: 0 0 12px;
    padding: 0;
  }
  .algorithm-category legend {
    color: var(--text-sub);
    font-size: 12px;
    font-weight: 600;
    margin-bottom: 6px;
  }
  .algorithm-list {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 240px), 1fr));
    gap: 6px 12px;
  }
  .algorithm-option {
    align-items: flex-start;
    display: flex;
    gap: 8px;
    min-width: 0;
  }
  .algorithm-option input {
    flex: 0 0 auto;
    margin-top: 2px;
  }
  .algorithm-option span {
    font-family: var(--term-font);
    font-size: 12px;
    line-height: 1.35;
    overflow-wrap: anywhere;
  }
  .form-error {
    color: var(--error);
    font-size: 12px;
    margin: 0;
  }
  .load-error {
    padding: 6px 10px;
    border-radius: 4px;
    background: color-mix(in srgb, var(--error) 8%, transparent);
  }
</style>
