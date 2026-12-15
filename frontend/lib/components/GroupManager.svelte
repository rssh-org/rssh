<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import type { Group } from "../stores/app.svelte.ts";
  import * as app from "../stores/app.svelte.ts";
  import { loadTags, saveTags, type DiscoveryTag } from "../stores/discovery.svelte.ts";
  import { toast } from "../stores/toast.svelte.ts";
  import { t, errCoded, errMsg } from "../i18n/index.svelte.ts";
  import AppIcon from "./AppIcon.svelte";
  import ColorInput from "./ColorInput.svelte";
  import { normalizeHexColor } from "./color-input.ts";
  import EnvironmentWave from "./EnvironmentWave.svelte";

  let { tagMode = false }: { tagMode?: boolean } = $props();
  const uid = $props.id();

  let groups = $state<Group[]>([]);
  let tags = $state<DiscoveryTag[]>([]);
  let items = $derived(tagMode ? tags : groups);
  let adding = $state(false);
  let editId = $state<string | null>(null);
  let deleting = $state<string | null>(null);
  let busy = $state(true);
  let loadError = $state("");
  let formError = $state("");

  // Form fields
  let formName = $state("");
  let formPattern = $state("");
  let formColor = $state("#4A6CF7");
  let color = $derived(normalizeHexColor(formColor));
  let canSave = $derived(!busy && !loadError && !!formName.trim() && !!color && (!tagMode || !!formPattern.trim()));
  let formOrder = $state(0);
  let formWavesEnabled = $state(false);

  let destroyed = false;
  onMount(refresh);
  onDestroy(() => { destroyed = true; });

  async function refresh() {
    busy = true;
    try {
      if (tagMode) tags = await loadTags();
      else groups = await app.loadGroups();
      loadError = "";
      cancelForm();
    } catch (error) {
      loadError = errMsg(error);
    } finally {
      busy = false;
    }
  }

  function startAdd() {
    adding = true;
    editId = null;
    formName = "";
    formPattern = "";
    formError = "";
    formColor = "#4A6CF7";
    formOrder = 0;
    formWavesEnabled = false;
  }

  function startEdit(g: Group | DiscoveryTag) {
    adding = false;
    editId = g.id;
    formName = g.name;
    formColor = g.color;
    formPattern = "pattern" in g ? g.pattern : "";
    formOrder = "sort_order" in g ? g.sort_order : 0;
    formError = "";
    formWavesEnabled = g.terminal_waves_enabled;
  }

  function cancelForm() {
    adding = false;
    editId = null;
    formError = "";
  }

  async function commitTags(next: DiscoveryTag[]) {
    await saveTags(next, tags);
    tags = next;
  }

  async function save() {
    if (!canSave || !color) return;
    const fields = {
      id: editId ?? crypto.randomUUID(),
      name: formName.trim(),
      color,
      terminal_waves_enabled: formWavesEnabled,
    };
    busy = true;
    formError = "";
    try {
      if (tagMode) {
        const tag = { ...fields, pattern: formPattern };
        await commitTags(editId ? tags.map(item => item.id === editId ? tag : item) : [...tags, tag]);
        cancelForm();
      } else {
        await invoke(editId ? "update_group" : "create_group", { group: { ...fields, sort_order: formOrder } });
        await refresh();
      }
    } catch (error) {
      if (destroyed || !tagMode) toast.error(`${t(editId ? "toast.error.save" : "toast.error.add")}: ${errMsg(error)}`);
      else if (errCoded(error)?.code === "discovery_tags_changed") loadError = errMsg(error);
      else formError = errMsg(error);
    } finally {
      busy = false;
    }
  }

  async function remove(id: string) {
    if (busy || loadError) return;
    busy = true;
    deleting = id;
    try {
      if (tagMode) await commitTags(tags.filter(tag => tag.id !== id));
      else {
        await invoke("delete_group", { id });
        groups = await app.loadGroups();
      }
    } catch (error) {
      if (!destroyed && errCoded(error)?.code === "discovery_tags_changed") loadError = errMsg(error);
      else toast.error(`${t("toast.error.delete")}: ${errMsg(error)}`);
    } finally {
      deleting = null;
      busy = false;
    }
  }
</script>

{#snippet editor()}
  <fieldset class="card inline-form" disabled={busy} oninput={() => formError = ""}>
    <label for={`${uid}-name`}>{t(tagMode ? "discovery_tag.name" : "common.name")}</label>
    <input id={`${uid}-name`} type="text" bind:value={formName} placeholder={t(tagMode ? "discovery_tag.name" : "group.name_placeholder")} />
    {#if tagMode}
      <label for={`${uid}-pattern`}>{t("discovery_tag.pattern")}</label>
      <input id={`${uid}-pattern`} type="text" class="pattern" bind:value={formPattern} spellcheck={false} autocapitalize="off" autocomplete="off" />
    {/if}
    <ColorInput bind:value={formColor} />
    <div class="group-settings">
      <div class="setting-row background-row">
        <div class="setting-body">
          <label for={`${uid}-waves`} class="setting-title" class:on={formWavesEnabled}>{t("group.terminal_background")}</label>
          <div id={`${uid}-waves-hint`} class="setting-desc">{t(tagMode ? "discovery_tag.terminal_background_hint" : "group.terminal_background_hint")}</div>
        </div>
        <label class="switch">
          <input id={`${uid}-waves`} type="checkbox" role="switch" bind:checked={formWavesEnabled} aria-describedby={`${uid}-waves-hint`} />
          <span class="slider"></span>
        </label>
        {#if formWavesEnabled}
          <EnvironmentWave color={color ?? "transparent"} />
        {/if}
      </div>
      <div class="card-divider"></div>
      {#if !tagMode}
        <div class="setting-row">
          <div class="setting-body">
            <label for={`${uid}-order`} class="setting-title">{t("group.sort_order")}</label>
          </div>
          <input id={`${uid}-order`} type="number" bind:value={formOrder} min="0" />
        </div>
        <div class="card-divider"></div>
      {/if}
    </div>
    {#if formError}<p role="alert">{formError}</p>{/if}
    <div class="form-actions">
      <button class="btn btn-accent btn-sm" onclick={save} disabled={!canSave}>{t("common.save")}</button>
      <button class="btn btn-sm" onclick={cancelForm}>{t("common.cancel")}</button>
    </div>
  </fieldset>
{/snippet}

<div class="page" aria-busy={busy}>
  <div class="toolbar">
    <button class="btn btn-accent btn-sm" onclick={startAdd} disabled={busy || !!loadError}>{t(tagMode ? "discovery_tag.new" : "group.new")}</button>
  </div>
  {#if tagMode}<p class="hint">{t("discovery_tag.hint")}</p>{/if}
  {#if loadError}
    <p role="alert">{loadError}</p>
    <button class="btn btn-sm" onclick={refresh} disabled={busy}>{t(adding || editId ? "discovery_tag.discard_reload" : "common.retry")}</button>
  {/if}

  {#if adding}{@render editor()}{/if}
  {#each items as g (g.id)}
    {#if editId === g.id}
      {@render editor()}
    {:else}
      <div class="card item-row">
        <div class="item-info">
          <span class="color-swatch" style="background: {g.color}"></span>
          <div class="item-text">
            <div class="item-name" title={g.name}>{g.name}</div>
            {#if "pattern" in g}
              <div class="item-sub pattern">{g.pattern}</div>
            {:else}
              <div class="item-sub">{t("group.order", { n: g.sort_order })}</div>
            {/if}
          </div>
        </div>
        <div class="item-actions">
          <button
            class="btn btn-sm btn-icon"
            title={t("common.edit")}
            aria-label={`${t("common.edit")} ${g.name}`}
            onclick={() => startEdit(g)}
            disabled={busy || !!loadError}
          >
            <AppIcon name="edit" size={16} />
          </button>
          <button
            class="btn btn-sm btn-icon btn-danger"
            title={t("common.delete")}
            aria-label={`${t("common.delete")} ${g.name}`}
            aria-busy={deleting === g.id}
            onclick={() => remove(g.id)}
            disabled={busy || !!loadError}
          >
            {#if deleting === g.id}…{:else}<AppIcon name="trash" size={16} />{/if}
          </button>
        </div>
      </div>
    {/if}
  {:else}
    {#if !adding && !busy && !loadError}
      <p class="empty">{t(tagMode ? "discovery_tag.empty" : "group.empty")}</p>
    {/if}
  {/each}
</div>

<style>
  .page { padding: 24px; }
  .hint, [role="alert"] { font-size: 12px; color: var(--text-sub); margin: 0 0 16px; }
  [role="alert"] { color: var(--error); overflow-wrap: anywhere; white-space: pre-wrap; }
  .pattern { font-family: var(--term-font); overflow-wrap: anywhere; white-space: pre-wrap; }
  .group-settings { margin: 0 -14px; }
  .setting-row { display: flex; align-items: center; gap: 12px; padding: 14px; }
  .setting-body { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 4px; }
  .setting-title { font-size: 13px; font-weight: 600; color: var(--text); text-transform: uppercase; letter-spacing: 0.04em; }
  .setting-title.on { color: var(--accent); }
  .setting-desc { font-size: 11px; color: var(--text-dim); line-height: 1.5; }
  .background-row {
    position: relative;
    overflow: hidden;
    isolation: isolate;
  }
  .background-row .setting-body, .background-row .switch { position: relative; z-index: 1; }
  .switch input:focus-visible + .slider { outline: 2px solid var(--accent); outline-offset: 3px; }
  .card-divider { height: 1px; background: var(--divider); }
  .toolbar { display: flex; justify-content: flex-end; margin-bottom: 16px; }
  .item-row { display: flex; justify-content: space-between; align-items: center; gap: 12px; margin-bottom: 16px; }
  .item-info { display: flex; align-items: center; gap: 10px; min-width: 0; }
  /* min-width:0 closes the ellipsis chain across the flex wrapper — without
     it the wrapper's min-width:auto blocks truncation on .item-name. */
  .item-text { min-width: 0; }
  .item-name { font-weight: 600; font-size: 14px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .item-sub { font-size: 12px; color: var(--text-sub); }
  .item-actions { display: flex; gap: 10px; flex: 0 0 auto; }
  .color-swatch {
    width: 20px; height: 20px; border-radius: 4px; flex-shrink: 0;
    border: 1px solid var(--divider);
  }
  .inline-form {
    display: flex; flex-direction: column; gap: 8px;
    padding: 14px; margin: 0 0 10px; min-inline-size: 0; border: 0;
  }
  .inline-form input[type="number"] { width: 80px; flex-shrink: 0; }
  .form-actions { display: flex; gap: 10px; margin-top: 4px; }
  .empty { text-align: center; color: var(--text-dim); padding: 32px; }
</style>
