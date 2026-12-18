<script lang="ts">
  import { onDestroy, onMount, untrack } from "svelte";
  import { errMsg, t } from "../i18n/index.svelte.ts";
  import * as app from "../stores/app.svelte.ts";
  import * as discovery from "../stores/discovery.svelte.ts";
  import Modal from "./Modal.svelte";
  import Select from "./Select.svelte";

  let { name, spec, credentials, tagReady, onConnect, onClose }: {
    name: string;
    spec: Extract<app.ConnectorSpec, { type: "aws_native" }>;
    credentials: app.Credential[];
    tagReady: boolean;
    onConnect: (ssh: app.AwsSsmSshOptions | null) => void;
    onClose: () => void;
  } = $props();
  const id = $props.id();
  const standardDocument = "AWS-StartSSHSession";
  const target = untrack(() => spec);
  const initial = target.ssh;
  let mode = $state<"shell" | "ssh">(initial ? "ssh" : "shell");
  let credentialId = $state(initial?.credential_id ?? "");
  let advancedOpen = $state(!!initial && initial.document_name !== standardDocument);
  let documentName = $state(initial?.document_name ?? standardDocument);
  let port = $state<number | undefined>(initial ? initial.port_number ?? undefined : 22);
  let overwriteTargets = $state.raw<(typeof target)[]>([]);
  let saving = $state(false);
  let message = $state("");
  let firstChoice: HTMLInputElement;
  let alive = true;

  onMount(() => firstChoice.focus());
  onDestroy(() => { alive = false; });

  let targetAvailable = $derived(discovery.targets().some(({ name: currentName, connector_spec: current }) =>
    currentName === name && discovery.sameAwsInstance(current, target)));
  let otherTargets = $derived(discovery.otherAwsInstances(target));
  let options = $derived(credentials.map(c => ({ value: c.id, label: `${c.name} (${c.username})` })));
  let hasCredential = $derived(options.some(c => c.value === credentialId));
  let validSsh = $derived(hasCredential && !!documentName.trim()
    && (port === undefined || (Number.isInteger(port) && port >= 1 && port <= 65535)));
  let valid = $derived(targetAvailable && tagReady && (mode === "shell" || validSsh));

  function changeDocument(value: string) {
    // A custom document may have a fixed port and reject an undeclared portNumber.
    const standard = value.trim() === standardDocument;
    if (standard !== (documentName.trim() === standardDocument)) port = standard ? 22 : undefined;
    documentName = value;
  }

  async function connect() {
    if (!valid || saving) return;
    // A refresh can replace peers without changing their count. Keep the
    // confirmed credential values for the database's concurrent edit check.
    if (overwriteTargets.length && overwriteTargets !== otherTargets) {
      const ids = new Set(otherTargets.map(t => t.instance_id));
      if (ids.size !== overwriteTargets.length || overwriteTargets.some(t => !ids.has(t.instance_id))) {
        overwriteTargets = [];
        message = t("aws.overwrite_targets_changed");
        return;
      }
    }
    const ssh = mode === "shell" ? null : {
      credential_id: credentialId, document_name: documentName.trim(),
      ...(port === undefined ? {} : { port_number: port }),
    };
    saving = true;
    message = "";
    try {
      await discovery.saveAwsConnectionPreference(target, ssh, overwriteTargets);
    } catch (e) {
      message = errMsg(e);
      return;
    } finally {
      saving = false;
    }
    if (alive && valid) onConnect(ssh);
  }
</script>

<Modal onClose={() => { if (!saving) onClose(); }} class="stack" aria-labelledby={id + "-title"}>
  <h3 id={id + "-title"}>{t("aws.connection_method")}</h3>
  <p>{name} · {spec.region}</p>
  <fieldset class="methods" disabled={saving} aria-labelledby={id + "-title"}>
    <label><input type="radio" name={id} bind:this={firstChoice} bind:group={mode} value="shell" /> SSM Shell</label>
    <label><input type="radio" name={id} bind:group={mode} value="ssh" /> SSH over SSM</label>
  </fieldset>
  {#if mode === "ssh"}
    <label for={id + "-cred"}>{t("profile.credential")}</label>
    <Select id={id + "-cred"} bind:value={credentialId} {options} disabled={saving}
      placeholder={t("profile.select_credential")} />
    {#if !options.length}
      <button type="button" class="btn btn-sm" onclick={() => { onClose(); app.navigate("credentials"); }}>{t("settings.section.credentials")}</button>
    {/if}
    <details bind:open={advancedOpen}>
      <summary>{t("settings.group.advanced")}</summary>
      <label for={id + "-doc"}>{t("aws.session_document")}</label>
      <input id={id + "-doc"} name="document" type="text" disabled={saving} value={documentName}
        oninput={e => changeDocument(e.currentTarget.value)} />
      <label for={id + "-port"}>{t("aws.port_parameter")}</label>
      <input id={id + "-port"} type="number" min="1" max="65535" bind:value={port} disabled={saving}
        placeholder={t("aws.document_default_port")} />
    </details>
  {/if}
  <label class="overwrite">
    <input type="checkbox" checked={overwriteTargets.length > 0} disabled={saving || !otherTargets.length}
      onchange={e => { overwriteTargets = e.currentTarget.checked ? otherTargets : []; message = ""; }} />
    {t("aws.overwrite_others", { count: otherTargets.length })}
  </label>
  {#if !targetAvailable}
    <p class="form-error" role="alert">{t("error.dynamic_discovery_sources_changed")}</p>
  {:else if mode === "ssh" && credentialId && !hasCredential}
    <p class="form-error" role="alert">{t("error.cred_not_found")}</p>
  {:else if message}
    <p class="form-error" role="alert">{message}</p>
  {/if}
  <div class="modal-actions">
    <button type="button" class="btn btn-sm" disabled={saving} onclick={onClose}>{t("common.cancel")}</button>
    <button type="button" class="btn btn-accent btn-sm" disabled={!valid || saving} onclick={connect}>{t("home.connect")}</button>
  </div>
</Modal>

<style>
  h3, p { margin: 0; overflow-wrap: anywhere; }
  p { color: var(--text-sub); }
  .methods { display: flex; flex-wrap: wrap; gap: 12px; margin: 0; padding: 0; border: 0; }
  .methods label, .overwrite { display: flex; align-items: center; gap: 6px; min-height: 36px; }
  details > label { display: block; margin: 10px 0 4px; }
  details > input { width: 100%; }
  summary { cursor: pointer; }
  .form-error { color: var(--error); }
</style>
