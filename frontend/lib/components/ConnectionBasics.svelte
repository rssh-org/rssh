<script lang="ts">
  import type { Snippet } from "svelte";
  import type { Group } from "../stores/app.svelte.ts";
  import { t } from "../i18n/index.svelte.ts";
  import Select from "./Select.svelte";

  let { prefix, placeholder, name = $bindable(), groupId = $bindable(), groups, children }: {
    prefix: string;
    placeholder: string;
    name: string;
    groupId: string | null;
    groups: Group[];
    children?: Snippet;
  } = $props();

  let groupOptions = $derived([
    { value: null, label: t("profile.none") },
    ...groups.map((g) => ({ value: g.id, label: g.name })),
  ]);
</script>

<fieldset class="connection-section">
  <legend>{t("profile.section.general")}</legend>
  <div class="row">
    <div class="field">
      <label for={`${prefix}-name`}>{t("profile.name")}</label>
      <input id={`${prefix}-name`} type="text" bind:value={name} {placeholder} />
    </div>
    <div class="field">
      <label for={`${prefix}-group`}>{t("profile.group")} {t("common.optional")}</label>
      <Select id={`${prefix}-group`} bind:value={groupId} options={groupOptions} />
    </div>
  </div>
  {@render children?.()}
</fieldset>
