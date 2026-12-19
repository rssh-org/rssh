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
  let bastionId = $state<string | null>(null);
  let proxyKind = $state<SshProxy["kind"] | null>(null);
  let proxyHost = $state("");
  let proxyPort = $state(1080);
  let proxyCredentialId = $state<string | null>(null);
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

  let bastionProfiles = $derived(profiles.filter(p => p.id !== id));

  /** 下拉选项 —— 列表动态，跟随 onMount 拉到的数据。 */
  const credentialOption = (c: Credential) => ({ value: c.id, label: `${c.name} (${c.username})` });
  let credentialOptions = $derived(credentials.map(credentialOption));
  let proxyCredentialOptions = $derived([
    { value: null, label: t("profile.none") },
    ...credentials.filter(c => c.type === "password" && c.id !== credentialId).map(credentialOption),
  ]);
  let proxyError = $derived.by(() => {
    if (!proxyKind) return "";
    if (bastionId) return t("error.ssh_proxy_bastion_conflict");
    if (!proxyCredentialOptions.some(c => c.value === proxyCredentialId)) return t("error.ssh_proxy_credential_invalid");
    if (!proxyHost.trim() || /[\s/@]/.test(proxyHost.trim()) || !Number.isInteger(proxyPort) || proxyPort < 1 || proxyPort > 65535) {
      return t("error.ssh_proxy_invalid");
    }
    return "";
  });
  let bastionOptions = $derived([
    { value: null, label: t("profile.none") },
    ...bastionProfiles.map((p) => ({ value: p.id, label: `${p.name} (${p.host}:${p.port})` })),
  ]);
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
        if (p.proxy) {
          proxyKind = p.proxy.kind;
          proxyHost = p.proxy.host;
          proxyPort = p.proxy.port;
          proxyCredentialId = p.proxy.credential_id;
        }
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
    if (loading || loadError || saving || proxyError) return;
    saving = true;
    try {
      const profile = {
        id: id ?? crypto.randomUUID(),
        name, host, port,
        credential_id: credentialId,
        bastion_profile_id: bastionId || null,
        proxy: proxyKind ? {
          kind: proxyKind, host: proxyHost.trim(), port: proxyPort, credential_id: proxyCredentialId,
        } : null,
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
    <label for="profile-name">{t("profile.name")}</label>
    <input id="profile-name" type="text" bind:value={name} placeholder={t("profile.placeholder.name")} />
    <label for="profile-host">{t("profile.host")}</label>
    <input id="profile-host" type="text" bind:value={host} placeholder={t("profile.placeholder.host")} />
    <label for="profile-port">{t("profile.port")}</label>
    <input id="profile-port" type="number" bind:value={port} min="1" max="65535" />
    <label for="profile-credential">{t("profile.credential")}</label>
    <Select id="profile-credential" bind:value={credentialId} options={credentialOptions} placeholder={t("profile.select_credential")} />
    <label for="profile-bastion">{t("profile.bastion")} {t("common.optional")}</label>
    <Select id="profile-bastion" bind:value={bastionId} options={bastionOptions} />
    <label for="profile-proxy">{t("profile.proxy")} {t("common.optional")}</label>
    <Select id="profile-proxy" bind:value={proxyKind} options={[
      { value: null, label: t("profile.none") },
      { value: "socks5", label: "SOCKS5" },
      { value: "http", label: "HTTP CONNECT" },
    ]} />
    {#if proxyKind}
      <label for="profile-proxy-host">{t("profile.proxy_host")}</label>
      <input id="profile-proxy-host" type="text" bind:value={proxyHost} placeholder="127.0.0.1" />
      <label for="profile-proxy-port">{t("profile.proxy_port")}</label>
      <input id="profile-proxy-port" type="number" bind:value={proxyPort} min="1" max="65535" />
      <label for="profile-proxy-credential">{t("profile.proxy_credential")} {t("common.optional")}</label>
      <Select id="profile-proxy-credential" bind:value={proxyCredentialId} options={proxyCredentialOptions} />
      {#if proxyCredentialId}
        <p class="proxy-note">{t("profile.proxy_password_warning")}</p>
      {/if}
      {#if proxyError}
        <p class="form-error" role="alert">{proxyError}</p>
      {/if}
    {/if}
    <label for="profile-group">{t("profile.group")} {t("common.optional")}</label>
    <Select id="profile-group" bind:value={groupId} options={groupOptions} />
    <label for="profile-init-command">{t("profile.init_command")} {t("common.optional")}</label>
    <input id="profile-init-command" type="text" bind:value={shellCommand} placeholder={t("profile.placeholder.init")} />
    <label for="profile-terminal-encoding">{t("profile.terminal_encoding")}</label>
    <Select id="profile-terminal-encoding" bind:value={terminalEncoding} options={[
      { value: "utf-8", label: "UTF-8" },
      { value: "gbk", label: "GBK" },
    ]} />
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
    <button type="button" class="btn btn-accent btn-sm" onclick={save} disabled={loading || !!loadError || saving || !name || !host || !credentialId || !!proxyError || !algorithmSelectionComplete}>
      {loading ? t("common.loading") : saving ? t("common.saving") : t("common.save")}
    </button>
    <button type="button" class="btn btn-sm" onclick={() => app.navigate("connections")}>{t("common.cancel")}</button>
  </div>
</div>

<style>
  .form { display: flex; flex-direction: column; gap: 10px; }
  .proxy-note { color: var(--text-sub); font-size: 12px; margin: 0; }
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
    grid-template-columns: repeat(auto-fit, minmax(240px, 1fr));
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
