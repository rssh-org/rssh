<script lang="ts">
  import * as app from "../stores/app.svelte.ts";
  import type { ConnectionKind } from "../stores/app.svelte.ts";
  import { t } from "../i18n/index.svelte.ts";
  import { availableConnectionKinds } from "./connection-editor.ts";
  import ProfileEditor from "./ProfileEditor.svelte";
  import ForwardEditor from "./ForwardEditor.svelte";
  import SerialProfileEditor from "./SerialProfileEditor.svelte";
  import TelnetProfileEditor from "./TelnetProfileEditor.svelte";
  import AppIcon from "./AppIcon.svelte";
  import { connectionIconName } from "./app-icon";

  const intent = app.connectionEditorIntent();
  const locked = app.connectionTypeLocked();
  const updateId = app.connectionUpdateId();
  const copyFromId = intent.mode === "copy" ? intent.sourceId : null;
  let selectedKind = $state<ConnectionKind>(intent.kind);

  let typeOptions = $derived(availableConnectionKinds(app.capabilities().serial).map((kind) => ({
    kind,
    label: kindLabel(kind),
    description: kindDescription(kind),
    icon: connectionIconName(kind),
  })));

  function kindLabel(kind: ConnectionKind): string {
    switch (kind) {
      case "ssh": return t("connection.type.ssh");
      case "forward": return t("connection.type.forward");
      case "serial": return t("connection.type.serial");
      case "telnet": return t("connection.type.telnet");
    }
  }

  function kindDescription(kind: ConnectionKind): string {
    switch (kind) {
      case "ssh": return t("connection.type.ssh_description");
      case "forward": return t("connection.type.forward_description");
      case "serial": return t("connection.type.serial_description");
      case "telnet": return t("connection.type.telnet_description");
    }
  }

</script>

<div class="page">
  <div class="card editor-card">
    <fieldset
      class="type-picker"
      disabled={locked}
      aria-describedby={locked ? "connection-type-locked" : undefined}
    >
      <legend class="type-legend">{t("connection.type")}</legend>
      <div class="type-grid">
        {#each typeOptions as option (option.kind)}
          <label class="type-option">
            <input type="radio" name="connection-type" value={option.kind} bind:group={selectedKind} />
            <span class="choice-card">
              <span class="choice-icon"><AppIcon name={option.icon} size={17} /></span>
              <span class="choice-copy">
                <span class="choice-title">{option.label}</span>
                <span class="choice-sub">{option.description}</span>
              </span>
            </span>
          </label>
        {/each}
      </div>
      {#if locked}
        <p id="connection-type-locked" class="type-help">{t("connection.type_locked")}</p>
      {/if}
    </fieldset>

    {#key selectedKind}
      {#if selectedKind === "ssh"}
        <ProfileEditor id={updateId} {copyFromId} />
      {:else if selectedKind === "forward"}
        <ForwardEditor id={updateId} {copyFromId} />
      {:else if selectedKind === "serial"}
        <SerialProfileEditor id={updateId} {copyFromId} />
      {:else}
        <TelnetProfileEditor id={updateId} {copyFromId} />
      {/if}
    {/key}
  </div>
</div>

<style>
  .page { padding: 24px; }
  .editor-card {
    display: flex;
    flex-direction: column;
    gap: 16px;
    padding: 16px;
    margin-bottom: 12px;
  }
  .editor-card :global(.connection-section) {
    display: flex;
    flex-direction: column;
    gap: 8px;
    min-width: 0;
    margin: 0;
    padding: 10px;
    border: 1px solid var(--divider);
    border-radius: 6px;
  }
  .editor-card :global(.connection-section > legend) {
    padding: 0 4px;
    color: var(--text-sub);
    font-size: 12px;
  }
  .editor-card :global(.connection-section .row) { display: flex; flex-wrap: wrap; gap: 8px; }
  .editor-card :global(.connection-section .row > .field) { flex: 1 1 200px; }
  .editor-card :global(.connection-section .address-row) {
    display: grid;
    grid-template-columns: minmax(0, 1fr) clamp(96px, 20%, 132px);
    align-items: end;
    gap: 8px;
  }
  .editor-card :global(.connection-section .field) {
    display: flex;
    flex-direction: column;
    gap: 4px;
    min-width: 0;
  }
  .editor-card :global(.connection-section .field > input) { width: 100%; min-width: 0; }
  .editor-card :global(.connection-section .check) { display: flex; align-items: center; gap: 8px; }
  .editor-card :global(.connection-section textarea) { font-family: var(--term-font); resize: vertical; }
  .type-picker { min-width: 0; margin: 0; padding: 0; border: 0; }
  .type-legend {
    margin-bottom: 8px;
    color: var(--text-sub);
    font-size: 12px;
    font-weight: 600;
  }
  .type-grid {
    display: grid;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: 10px;
  }
  .type-option {
    position: relative;
    min-width: 0;
    color: inherit;
    cursor: pointer;
    text-transform: none;
  }
  .type-option > input {
    position: absolute;
    width: 1px;
    height: 1px;
    margin: 0;
    opacity: 0;
    clip-path: inset(50%);
    overflow: hidden;
  }
  .type-help { margin: 8px 0 0; color: var(--text-dim); font-size: 11px; }

  @media (max-width: 760px) {
    .type-grid { grid-template-columns: repeat(2, minmax(0, 1fr)); }
  }
  @media (max-width: 480px) {
    .type-grid { grid-template-columns: 1fr; }
  }
</style>
