import { invoke } from "@tauri-apps/api/core";
import type { AwsSsmSshOptions, ConnectorSpec, DynamicDiscoverySnapshot, DynamicDiscoverySource } from "./app.svelte.ts";
import { t } from "../i18n/index.svelte.ts";

export interface DiscoveryRefreshPreferences {
  auto_refresh: boolean;
  interval_seconds: number;
}

const SETTING_KEY = "dynamic_discovery_refresh";
const PREFERENCES_CHANGED_KEY = `${SETTING_KEY}.changed`;
const SOURCES_CHANGED_KEY = "dynamic_discovery_sources.changed";
const AWS_CONNECTION_CHANGED_KEY = "dynamic_connection_preferences.changed";
const TAGS_CHANGED_KEY = "dynamic_discovery_tags.changed";
type AwsTarget = Extract<ConnectorSpec, { type: "aws_native" }>;
let _configurationRevision = $state(0);
let _preferences = $state<DiscoveryRefreshPreferences>({ auto_refresh: true, interval_seconds: 60 });
let _loaded = $state(false);
let _snapshot = $state<DynamicDiscoverySnapshot>({ targets: [], errors: [] });
let _failure = $state<unknown>(null);
let loading: Promise<void> | null = null;
let pending = $state.raw<{
  generation: number;
  sourceId?: string;
  promise: Promise<DynamicDiscoverySnapshot>;
  awsChanges: Set<string>;
  staleSources: Set<string>;
} | null>(null);
let timer: ReturnType<typeof setTimeout> | null = null;
let running = false;
let generation = 0;
let runGeneration = 0;
const sourceGenerations = new Map<string, number>();
let preferencesRevision = 0;

export function preferences(): Readonly<DiscoveryRefreshPreferences> { return _preferences; }
export function loaded(): boolean { return _loaded; }
export function targets() { return _snapshot.targets; }
export function errors() { return _snapshot.errors; }
export function refreshing(sourceId?: string): boolean {
  return pending !== null && (sourceId === undefined || pending.sourceId === undefined || pending.sourceId === sourceId);
}
export function failure(): unknown { return _failure; }
export function configurationRevision() { return _configurationRevision; }

function sameAwsScope(current: ConnectorSpec, target: AwsTarget): current is AwsTarget {
  return current.type === "aws_native" && current.source_id === target.source_id
    && current.region === target.region && current.account_id === target.account_id;
}

export function sameAwsInstance(current: ConnectorSpec, target: AwsTarget): boolean {
  return sameAwsScope(current, target) && current.instance_id === target.instance_id;
}

export function otherAwsInstances(target: AwsTarget): AwsTarget[] {
  return _snapshot.targets.map(item => item.connector_spec).filter((spec): spec is AwsTarget =>
    sameAwsScope(spec, target) && spec.instance_id !== target.instance_id);
}

function awsKey(target: AwsTarget) {
  return `${target.source_id}:${target.account_id}:${target.region}:${target.instance_id}`;
}

async function loadAwsConnectionPreferences(targets: AwsTarget[]) {
  const saved = await invoke<(AwsSsmSshOptions | null)[]>("get_aws_connection_preferences", { targets });
  if (!Array.isArray(saved) || saved.length !== targets.length
    || saved.some(ssh => ssh !== null && (!ssh?.credential_id || !ssh.document_name))) {
    throw new Error(t("aws.connection_read_failed"));
  }
  return saved;
}

function sameConnection(target: AwsTarget, ssh: AwsSsmSshOptions | null) {
  return target.ssh?.credential_id === ssh?.credential_id && target.ssh?.document_name === ssh?.document_name
    && target.ssh?.port_number === ssh?.port_number;
}

export async function refreshAwsConnection(target: AwsTarget) {
  const [ssh] = await loadAwsConnectionPreferences([target]);
  // A concurrent save or source change may have replaced this card.
  const card = _snapshot.targets.find(item => item.connector_spec === target);
  if (!card) return;
  if (!sameConnection(target, ssh)) {
    card.connector_spec = { ...target, ssh };
    if (pending && refreshing(target.source_id)) pending.awsChanges.add(awsKey(target));
  }
  return card.connector_spec as AwsTarget;
}

export async function saveAwsConnectionPreference(
  target: AwsTarget, ssh: AwsSsmSshOptions | null, otherTargets: AwsTarget[] = [],
) {
  await invoke("save_aws_connection_preference", { target, ssh, ...(otherTargets.length ? { otherTargets } : {}) });
  const selected = [target, ...otherTargets];
  if (selected.every(t => sameConnection(t, ssh))) return;
  const keys = new Set(selected.map(awsKey));
  for (const item of _snapshot.targets) {
    const spec = item.connector_spec;
    if (spec.type === "aws_native" && keys.has(awsKey(spec))) item.connector_spec = { ...spec, ssh };
  }
  // The CLI can commit another value before discovery returns. Only remember
  // which instances need a fresh local read, never replay our own value.
  if (pending && refreshing(target.source_id)) {
    for (const key of keys) pending.awsChanges.add(key);
  }
  try {
    localStorage.setItem(AWS_CONNECTION_CHANGED_KEY, JSON.stringify({ sourceId: target.source_id, nonce: crypto.randomUUID() }));
  } catch (error) {
    console.warn("[dynamic-discovery] AWS preference notification failed:", error);
  }
}

export interface DiscoveryTag {
  id: string;
  name: string;
  pattern: string;
  color: string;
  terminal_waves_enabled: boolean;
}

export function loadTags(): Promise<DiscoveryTag[]> {
  return invoke("list_discovery_tags");
}

export async function saveTags(tags: DiscoveryTag[], expectedTags: DiscoveryTag[]): Promise<void> {
  await invoke("save_discovery_tags", { tags, expectedTags });
  _configurationRevision += 1;
  try {
    localStorage.setItem(TAGS_CHANGED_KEY, crypto.randomUUID());
  } catch (error) {
    console.warn("[dynamic-discovery] tag notification failed:", error);
  }
}

// Batch names using the same regex engine that validates saves.
export async function matchTags(tags: DiscoveryTag[], names: string[]): Promise<Map<string, DiscoveryTag | undefined>> {
  const indices = await invoke<(number | null)[]>("match_discovery_tags", {
    patterns: tags.map(tag => tag.pattern), names,
  });
  if (indices.length !== names.length || indices.some(i => i !== null && (!Number.isInteger(i) || !tags[i]))) {
    throw new Error(t("home.tags_failed"));
  }
  // A missing key still awaits matching. An undefined value is a known untagged name.
  return new Map(names.map((name, i) => {
    const index = indices[i];
    return [name, index === null ? undefined : tags[index]];
  }));
}

function validInterval(value: number): boolean {
  return Number.isInteger(value) && value >= 1 && value <= 86_400;
}

export function loadPreferences(): Promise<void> {
  if (_loaded) return Promise.resolve();
  if (loading) return loading;
  const revision = preferencesRevision;
  loading = invoke<string | null>("get_setting", { key: SETTING_KEY }).then((raw) => {
    if (revision !== preferencesRevision) return;
    if (raw !== null) {
      let value: DiscoveryRefreshPreferences;
      try {
        value = JSON.parse(raw);
      } catch {
        throw new Error(t("dynamic_discovery.error.refresh_settings_invalid"));
      }
      if (!value || typeof value.auto_refresh !== "boolean" || !validInterval(value.interval_seconds)) {
        throw new Error(t("dynamic_discovery.error.refresh_settings_invalid"));
      }
      _preferences = { auto_refresh: value.auto_refresh, interval_seconds: value.interval_seconds };
    } else {
      _preferences = { auto_refresh: true, interval_seconds: 60 };
    }
    _loaded = true;
    scheduleNext();
  }).finally(() => { loading = null; });
  return loading;
}

function onStorageChanged(event: StorageEvent): void {
  if (!running) return;
  if (event.key === TAGS_CHANGED_KEY) {
    _configurationRevision += 1;
    return;
  }
  if (event.key === AWS_CONNECTION_CHANGED_KEY && event.newValue) {
    try {
      const change = JSON.parse(event.newValue);
      if (typeof change?.sourceId !== "string" || typeof change.nonce !== "string") return;
      const { sourceId } = change;
      if (!refreshing(sourceId) && !_snapshot.targets.some(item => item.source_id === sourceId)) return;
      // Hide old credentials now and in any in-flight result. Invalidating the
      // whole generation here would also cancel other sources' queued reloads.
      if (pending && refreshing(sourceId)) pending.staleSources.add(sourceId);
      _snapshot = withoutSources(_snapshot, new Set([sourceId]));
      void refresh(sourceId).catch(error => {
        console.warn("[dynamic-discovery] AWS preference refresh failed:", error);
      });
    } catch (error) {
      console.warn("[dynamic-discovery] AWS preference notification invalid:", error);
    }
    return;
  }
  if (event.key === SOURCES_CHANGED_KEY) {
    if (event.newValue === null) return;
    try {
      const change: unknown = JSON.parse(event.newValue);
      if (!change || typeof change !== "object"
        || !("ids" in change) || !Array.isArray(change.ids)
        || !change.ids.every((id): id is string => typeof id === "string")
        || !("nonce" in change) || typeof change.nonce !== "string") return;
      invalidateSources(new Set(change.ids));
    } catch (error) {
      console.warn("[dynamic-discovery] source change notification invalid:", error);
    }
    return;
  }
  if (event.key !== PREFERENCES_CHANGED_KEY) return;
  preferencesRevision += 1;
  _loaded = false;
  clearTimer();
  const current = runGeneration;
  // A notification carries no preferences. Read the DB after any stale read
  // settles, then schedule using the same policy as a normal preference load.
  const reload = () => running && current === runGeneration ? loadPreferences() : Promise.resolve();
  void (loading ? loading.then(reload, reload) : reload()).catch((error) => {
    console.warn("[dynamic-discovery] refresh settings reload failed:", error);
  });
}

function clearTimer(): void {
  if (timer !== null) clearTimeout(timer);
  timer = null;
}

function scheduleNext(): void {
  clearTimer();
  if (!running || !_loaded || !_preferences.auto_refresh) return;
  timer = setTimeout(() => {
    timer = null;
    if (running && _loaded && _preferences.auto_refresh) void refreshAutomatically();
  }, _preferences.interval_seconds * 1000);
}

async function refreshAutomatically(): Promise<void> {
  try {
    await requestRefresh(undefined, preferencesRevision);
  } catch (error) {
    // Keep the last snapshot; the settings block exposes the current failure.
    console.warn("[dynamic-discovery] automatic refresh failed:", error);
  }
}

export function refresh(sourceId?: string): Promise<DynamicDiscoverySnapshot> {
  return requestRefresh(sourceId);
}

// Every edit invalidates a full snapshot. A single source only depends on its
// own last edit or, if unchanged, the current application lifecycle.
function refreshGeneration(sourceId?: string): number {
  return sourceId === undefined ? generation : sourceGenerations.get(sourceId) ?? runGeneration;
}

/** Share a pending request only when it covers the requested sources. */
function requestRefresh(sourceId: string | undefined, autoRevision?: number): Promise<DynamicDiscoverySnapshot> {
  const current = refreshGeneration(sourceId);
  if (pending) {
    const { promise, sourceId: activeId, generation: started, staleSources } = pending;
    const stale = sourceId === undefined ? staleSources.size > 0 : staleSources.has(sourceId);
    if (!stale && activeId === sourceId && started === current) return promise;
    const retry = () => {
      if (current !== refreshGeneration(sourceId)) return _snapshot;
      if (autoRevision !== undefined && autoRevision !== preferencesRevision) return _snapshot;
      return requestRefresh(sourceId, autoRevision);
    };
    // A full refresh may be discarded for an edit unrelated to this source.
    if (!stale && activeId === undefined && sourceId !== undefined) {
      return promise.then(
        result => started === generation ? result : retry(),
        error => started === generation ? Promise.reject(error) : retry(),
      );
    }
    return promise.then(retry, retry);
  }
  // Refreshing one source must not postpone the other sources' scheduled refresh.
  if (sourceId === undefined) clearTimer();
  const args = sourceId === undefined ? undefined : { sourceId };
  const awsChanges = new Set<string>();
  const promise = invoke<DynamicDiscoverySnapshot>("discover_dynamic_targets", args).then(async snapshot => {
    while (awsChanges.size && current === refreshGeneration(sourceId)) {
      const changed = snapshot.targets.flatMap(item => {
        const spec = item.connector_spec;
        return spec.type === "aws_native" && awsChanges.has(awsKey(spec)) ? [{ item, spec }] : [];
      });
      // A second save during the read adds its key back for the next pass.
      awsChanges.clear();
      if (!changed.length) break;
      const saved = await loadAwsConnectionPreferences(changed.map(({ spec }) => spec));
      changed.forEach(({ item, spec }, i) => { item.connector_spec = { ...spec, ssh: saved[i] }; });
    }
    if (current === refreshGeneration(sourceId)) {
      if (pending?.staleSources.size) snapshot = withoutSources(snapshot, pending.staleSources);
      _snapshot = sourceId === undefined ? snapshot : {
        targets: [..._snapshot.targets.filter(target => target.source_id !== sourceId), ...snapshot.targets],
        errors: [..._snapshot.errors.filter(error => error.source_id !== sourceId), ...snapshot.errors],
      };
      _failure = null;
    }
    return snapshot;
  }).catch((error) => {
    if (sourceId === undefined && current === generation) _failure = error;
    throw error;
  }).finally(() => {
    pending = null;
    // A queued automatic refresh can be invalidated after its timer has fired.
    if (sourceId === undefined || timer === null) scheduleNext();
  });
  pending = { generation: current, sourceId, promise, awsChanges, staleSources: new Set() };
  return promise;
}

function invalidateSources(changed: ReadonlySet<string>): void {
  generation += 1;
  for (const id of changed) sourceGenerations.set(id, generation);
  _configurationRevision += 1;
  _snapshot = withoutSources(_snapshot, changed);
}

function withoutSources(snapshot: DynamicDiscoverySnapshot, changed: ReadonlySet<string>): DynamicDiscoverySnapshot {
  return {
    targets: snapshot.targets.filter((target) => !changed.has(target.source_id)),
    errors: snapshot.errors.filter((error) => !changed.has(error.source_id)),
  };
}

function sameSourceFields(left: DynamicDiscoverySource, right?: DynamicDiscoverySource): boolean {
  return !!right && Object.keys(left).length === Object.keys(right).length
    && Object.entries(left).every(([key, value]) => value === Reflect.get(right, key));
}

/** Called after saving sources. Invalidate every window's cached results without
 * triggering discovery; notifications carry source IDs, never discovered data. */
export function sourcesChanged(previous: DynamicDiscoverySource[], next: DynamicDiscoverySource[], changedAuthorizations: string[] = []): void {
  const updated = new Map(next.map((source) => [source.id, source]));
  const changed = new Set([...changedAuthorizations, ...previous
    .filter((source) => !sameSourceFields(source, updated.get(source.id)))
    .map((source) => source.id)]);
  if (changed.size === 0 && previous.length === next.length) return;
  // Additions also invalidate in-flight discovery, even without cached IDs to remove.
  invalidateSourceResults(changed);
}

/** Drop results locally and notify other windows when source config or credentials change. */
export function invalidateSourceResults(changed: ReadonlySet<string>): void {
  invalidateSources(changed);
  try {
    localStorage.setItem(SOURCES_CHANGED_KEY, JSON.stringify({ ids: [...changed], nonce: crypto.randomUUID() }));
  } catch (error) {
    console.warn("[dynamic-discovery] source change notification failed:", error);
  }
}

export async function savePreferences(next: DiscoveryRefreshPreferences): Promise<void> {
  if (!validInterval(next.interval_seconds)) {
    throw new Error(t("dynamic_discovery.error.refresh_interval_invalid"));
  }
  if (loading) await loading;
  await invoke("set_setting", { key: SETTING_KEY, value: JSON.stringify(next) });
  preferencesRevision += 1;
  _preferences = { ...next };
  _loaded = true;
  clearTimer();
  if (running && next.auto_refresh) void refreshAutomatically();
  try {
    localStorage.setItem(PREFERENCES_CHANGED_KEY, crypto.randomUUID());
  } catch (error) {
    console.warn("[dynamic-discovery] refresh settings notification failed:", error);
  }
}

export async function startBackgroundRefresh(): Promise<void> {
  if (running && _loaded) return;
  // Keep the window's lifecycle active if reading settings fails. A later
  // settings load or save can then resume scheduling without an app reload.
  running = true;
  if (typeof window !== "undefined") window.addEventListener("storage", onStorageChanged);
  const current = runGeneration;
  await loadPreferences();
  if (running && current === runGeneration && _loaded && _preferences.auto_refresh) await refreshAutomatically();
}

export function stopBackgroundRefresh(): void {
  running = false;
  if (typeof window !== "undefined") window.removeEventListener("storage", onStorageChanged);
  runGeneration = ++generation;
  sourceGenerations.clear();
  clearTimer();
}
