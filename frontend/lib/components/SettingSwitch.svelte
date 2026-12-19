<script lang="ts">
  let { id, title, description, checked = $bindable(), disabled = false, onchange }: {
    id: string;
    title: string;
    description: string;
    checked: boolean;
    disabled?: boolean;
    onchange: () => void;
  } = $props();
</script>

<div class="setting-row">
  <div class="setting-body">
    <label for={id} class="setting-title" class:on={checked}>{title}</label>
    <div id={`${id}-hint`} class="setting-desc">{description}</div>
  </div>
  <label class="switch">
    <input {id} type="checkbox" bind:checked {disabled} {onchange} aria-describedby={`${id}-hint`} />
    <span class="slider"></span>
  </label>
</div>
