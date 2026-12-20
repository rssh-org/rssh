<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import * as app from "../stores/app.svelte.ts";
  import { canHandleBack, createScopedBackHandler } from "../stores/back.svelte.ts";
  import * as syncStatus from "../stores/sync.svelte.ts";
  import * as discovery from "../stores/discovery.svelte.ts";
  import type {
    Profile,
    Credential,
    Forward,
    Group,
    SerialProfile,
    TelnetProfile,
    DynamicDiscoveredTarget,
  } from "../stores/app.svelte.ts";
  import { errMsg, locale, t } from "../i18n/index.svelte.ts";
  import { toast } from "../stores/toast.svelte.ts";
  import { createHomeRefresh } from "./home-refresh.ts";
  import HomeCardDetails from "./HomeCardDetails.svelte";
  import { dynamicDetails, forwardDetails, serialDetails, sshDetails, telnetDetails } from "./home-details.ts";
  import { isTouchContextMenu } from "../input.ts";
  import { forwardDetail } from "./connection-list.ts";
  import AppIcon from "./AppIcon.svelte";
  import AwsConnectionDialog from "./AwsConnectionDialog.svelte";
  import {
    connectionIconName,
    dynamicPlatformIconName,
    type AppIconName,
  } from "./app-icon";
  import {
    buildHomeSections,
    homeViewStorageKey,
    loadHomeViewPreferences,
    parseHomeViewPreferences,
    updateHomeViewPreferences,
    type HomeGrouping,
    type HomeItemKind,
    type HomeLayoutItem,
    type HomeSorting,
    type HomeViewPreferences,
  } from "./home-layout.ts";

  let { paneId = "home" }: { paneId?: string } = $props();
  let workspaceId = $derived(app.tabs().find((tab) => tab.id === paneId)?.workspaceId ?? paneId);
  let homeElement: HTMLDivElement;

  let profiles = $state<Profile[]>([]);
  let credentials = $state<Credential[]>([]);
  let forwards = $state<Forward[]>([]);
  let groups = $state<Group[]>([]);
  let serialProfiles = $state<SerialProfile[]>([]);
  let telnetProfiles = $state<TelnetProfile[]>([]);
  const canDiscover = $derived(app.capabilities().localDiscovery || app.capabilities().cloudDiscovery);
  let sources = $state<app.DynamicDiscoverySource[]>([]);
  let tags = $state.raw<discovery.DiscoveryTag[]>([]);
  let dynamicTargets = $derived.by(() => {
    const byId = new Map(sources.map(s => [s.id, s]));
    return discovery.targets().filter(target => {
      const source = byId.get(target.source_id);
      return source && source.name === target.source_name && source.platform === target.platform;
    });
  });
  let tagsRevision = $state(-1);
  let tagsByName = $state.raw<Map<string, discovery.DiscoveryTag | undefined> | null>(null);
  let sourceCounts = $derived.by(() => {
    const counts = new Map<string, number>();
    for (const target of dynamicTargets) counts.set(target.source_id, (counts.get(target.source_id) ?? 0) + 1);
    return counts;
  });
  const activeSourceKey = "home.source.v1";
  function lastSource() {
    try { return localStorage.getItem(activeSourceKey); }
    catch { return null; }
  }
  // An empty string selects saved connections. Only choose a source automatically
  // when there is no previous choice and no saved connection.
  let selectedSource = $state(lastSource());
  let source = $derived(selectedSource === null && !staticItems.length
    ? sources[0] : sources.find(item => item.id === selectedSource));
  let sourceId = $derived(source?.id ?? "");
  let sourceLabel = $derived(source?.name ?? t("settings.section.connection_list"));
  let sourceMenuOpen = $state(false);
  let sourcePicker: HTMLDivElement;
  let sourceTrigger: HTMLButtonElement;
  const registerBack = createScopedBackHandler();
  let sourceError = $derived(discovery.errors().find(error => source && error.source_id === source.id
    && error.source_name === source.name && error.platform === source.platform)?.message ?? discovery.failure());
  let methodTarget = $state<DynamicDiscoveredTarget | null>(null);
  let methodButton: HTMLButtonElement | null = null;
  let searchInput: HTMLInputElement;
  let query = $state("");
  let sortHeight = $state(0);
  let searchFocused = $state(false);
  const searchExpanded = $derived(searchFocused || !!query);
  let viewPreferences = $derived<HomeViewPreferences>(loadHomeViewPreferences(sourceId));

  function closeSourceMenu() {
    sourceMenuOpen = false;
    sourceTrigger.focus();
  }

  function dismissOutside(event: Event) {
    if (sourceMenuOpen && event.target instanceof Node && !sourcePicker.contains(event.target)) {
      sourceMenuOpen = false;
    }
  }

  $effect(() => {
    if (!sourceMenuOpen) return;
    if (app.activeTabId() !== paneId || app.settingsActive()) {
      sourceMenuOpen = false;
      return;
    }
    closeDetails();
    sourcePicker.querySelector<HTMLButtonElement>('[aria-current="page"]')?.focus();
    return registerBack({ handle: closeSourceMenu });
  });

  function handleSourceKey(event: KeyboardEvent) {
    if (!sourceMenuOpen || event.isComposing) return;
    if (event.key === "Escape") {
      event.preventDefault();
      closeSourceMenu();
    } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const buttons = [...sourcePicker.querySelectorAll<HTMLButtonElement>(".source-menu button")];
      const index = buttons.findIndex(button => button === event.target);
      const next = event.key === "ArrowDown"
        ? buttons[index + 1] ?? buttons[0]
        : buttons[index - 1] ?? buttons[buttons.length - 1];
      next?.focus();
    }
  }

  function selectSource(id: string) {
    closeSourceMenu();
    selectedSource = id;
    query = "";
    try { localStorage.setItem(activeSourceKey, id); }
    catch (e) { console.warn("[home] could not save source selection", e); }
  }

  onMount(() => {
    const syncPreferences = (event: StorageEvent) => {
      if (event.key !== homeViewStorageKey(sourceId)) return;
      viewPreferences = parseHomeViewPreferences(event.newValue);
    };
    window.addEventListener("storage", syncPreferences);
    return () => window.removeEventListener("storage", syncPreferences);
  });

  const homeRefresh = createHomeRefresh({
    loadStatic: async () => {
      const [
        loadedProfiles,
        loadedForwards,
        loadedGroups,
        loadedSerial,
        loadedTelnet,
      ] = await Promise.all([
        app.loadProfiles(),
        app.loadForwards(),
        app.loadGroups(),
        app.capabilities().serial ? app.loadSerialProfiles() : Promise.resolve([]),
        app.loadTelnetProfiles(),
      ]);
      return {
        loadedProfiles,
        loadedForwards,
        loadedGroups,
        loadedSerial,
        loadedTelnet,
      };
    },
    applyStatic: (loaded) => {
      profiles = loaded.loadedProfiles;
      forwards = loaded.loadedForwards;
      groups = loaded.loadedGroups;
      serialProfiles = loaded.loadedSerial;
      telnetProfiles = loaded.loadedTelnet;
    },
    onError: (error) => toast.error(errMsg(error)),
  });

  const credentialRefresh = createHomeRefresh({
    loadStatic: app.loadCredentials,
    applyStatic: loaded => credentials = loaded,
    onError: error => toast.error(errMsg(error)),
  });

  const discoveryRefresh = createHomeRefresh({
    loadStatic: () => Promise.all([
      app.loadDynamicDiscoverySources(),
      discovery.loadTags().catch(error => { toast.error(errMsg(error)); return []; }),
    ]),
    applyStatic: ([loadedSources, loadedTags]) => {
      sources = loadedSources.filter(s => s.enabled &&
        (s.platform === "aws_native" ? app.capabilities().cloudDiscovery : app.capabilities().localDiscovery));
      tagsRevision = discovery.configurationRevision();
      // A new rule set invalidates every old color. Background target refreshes
      // can keep showing names already matched by the same rules.
      if (JSON.stringify(tags) !== JSON.stringify(loadedTags)) {
        tags = loadedTags;
        tagsByName = tags.length ? new Map() : null;
      }
    },
    onError: (error) => toast.error(errMsg(error)),
  });

  function tagReady(name: string) {
    return tagsRevision === discovery.configurationRevision() && (!tagsByName || tagsByName.has(name));
  }

  $effect(() => {
    const rules = tags;
    if (!rules.length || !discovery.targets().length || app.activeWorkspaceId() !== workspaceId || app.settingsActive()) return;
    const names = [...new Set(discovery.targets().map(target => target.name))];
    let cancelled = false;
    discovery.matchTags(rules, names).then(matches => {
      if (!cancelled) tagsByName = matches;
    }).catch(error => {
      if (cancelled) return;
      tagsByName = null;
      toast.error(errMsg(error));
    });
    return () => { cancelled = true; };
  });

  // One global nav index into the flat (display-order) item list.
  let navIdx = $state(-1);

  // ── Normalize saved and discovered targets into one shape ──────────────────
  // Static profiles and dynamic connector results share the same HomeItem path.
  // Opening behavior lives on the item itself, so Home does not assume that every
  // discovered target is a container/pod connector.
  interface HomeItem extends HomeLayoutItem {
    sub: string;
    icon: AppIconName;
    iconClass: string;
    pinProfileId: string | null;
    details: () => [string, string][];
    awsTarget?: DynamicDiscoveredTarget;
    open: (ssh: app.AwsSsmSshOptions | null) => void;
  }

  function dynamicTargetPresentation(target: DynamicDiscoveredTarget): Pick<HomeItem, "icon" | "iconClass"> {
    switch (target.connector_spec.type) {
      case "docker_exec":
        return { icon: dynamicPlatformIconName("docker"), iconClass: "docker" };
      case "kubectl_exec":
        return { icon: dynamicPlatformIconName("k8s"), iconClass: "k8s" };
      case "aws_native":
      case "aws_ssm":
        return { icon: dynamicPlatformIconName("aws_ssm"), iconClass: "" };
    }

    const _exhaustive: never = target.connector_spec;
    throw new Error(`Unsupported connector spec: ${JSON.stringify(_exhaustive)}`);
  }

  let staticItems = $derived<HomeItem[]>([
    ...profiles.map((p): HomeItem => {
      const cred = credentials.find((c) => c.id === p.credential_id);
      return {
        kind: "ssh", id: `ssh:${p.id}`, name: p.name,
        sub: `${cred?.username ?? "?"}@${p.host}:${p.port}`,
        icon: connectionIconName("ssh"), iconClass: "", groupId: p.group_id ?? null,
        pinProfileId: p.id, open: () => connectProfile(p),
        details: () => sshDetails(p, credentials, profiles),
      };
    }),
    ...forwards.map((f): HomeItem => ({
      kind: "forward", id: `forward:${f.id}`, name: f.name,
      sub: forwardDetail(f),
      icon: connectionIconName("forward"),
      iconClass: "fwd", groupId: f.group_id ?? null,
      pinProfileId: null, open: () => openForward(f),
      details: () => forwardDetails(f, profiles),
    })),
    ...serialProfiles.map((s): HomeItem => ({
      kind: "serial", id: `serial:${s.id}`, name: s.name,
      sub: `${s.port} · ${s.baud_rate}`,
      icon: connectionIconName("serial"), iconClass: "serial", groupId: s.group_id ?? null,
      pinProfileId: null, open: () => app.connectSerialProfile(s, paneId),
      details: () => serialDetails(s),
    })),
    ...telnetProfiles.map((tp): HomeItem => ({
      kind: "telnet", id: `telnet:${tp.id}`, name: tp.name,
      sub: `${tp.host}:${tp.port}`,
      icon: connectionIconName("telnet"), iconClass: "telnet", groupId: tp.group_id ?? null,
      pinProfileId: null, open: () => app.connectTelnetProfile(tp, paneId),
      details: () => telnetDetails(tp),
    })),
  ]);

  let allItems = $derived(sourceId ? dynamicTargets
    .filter(target => target.source_id === sourceId && tagReady(target.name))
    .map((target): HomeItem => {
      const tag = tagsByName?.get(target.name);
      const presentation = dynamicTargetPresentation(target);
      return {
        kind: target.connector_spec.type,
        id: `dynamic:${target.source_id}:${target.id}`,
        name: target.name,
        sub: target.connector_spec.type === "aws_native"
          ? `${target.connector_spec.ssh ? "SSH over SSM" : "SSM Shell"} · ${target.sub}`
          : target.sub,
        icon: presentation.icon,
        iconClass: presentation.iconClass,
        groupId: tag?.id ?? null,
        pinProfileId: null,
        awsTarget: target.connector_spec.type === "aws_native" ? target : undefined,
        details: () => dynamicDetails(target, credentials),
        open: ssh => app.connectDynamicTarget(target, paneId, ssh, tag),
      };
    }) : staticItems);

  // Search filters all item kinds at once (#4): match the name or the sub-line
  // (which carries host / ports / baud), case-insensitive.
  let filtered = $derived(
    query
      ? allItems.filter((it) => {
          const q = query.toLowerCase();
          return it.name.toLowerCase().includes(q) || it.sub.toLowerCase().includes(q);
        })
      : allItems
  );

  function kindLabel(kind: HomeItemKind): string {
    switch (kind) {
      case "ssh": return t("settings.section.profiles");
      case "forward": return t("settings.section.forwards");
      case "serial": return t("settings.section.serial");
      case "telnet": return t("settings.section.telnet");
      case "docker_exec": return t("home.type.docker");
      case "kubectl_exec": return t("home.type.kubernetes");
      case "aws_ssm": return t("home.type.aws_ssm");
      case "aws_native": return t("home.type.aws_native");
    }
  }

  // Searching temporarily reveals every matching card without changing saved folds.
  let collapsed = $derived(new Set(query ? [] : viewPreferences.collapsed));
  let sections = $derived(buildHomeSections({
    collapsed,
    grouping: sourceId ? "group" : viewPreferences.grouping,
    sorting: viewPreferences.sorting,
    items: filtered,
    groups: sourceId ? tags.map((tag, index) => ({
      id: tag.id, name: tag.name, color: tag.color, sortOrder: index,
    })) : groups.map((group: Group) => ({
      id: group.id,
      name: group.name,
      color: group.color,
      sortOrder: group.sort_order,
    })),
    recentItemIds: app.recentHomeItemIds(),
    ungroupedLabel: t(sourceId ? "home.untagged" : "profile.ungrouped"),
    kindLabel,
    locale: locale(),
  }));

  let summary = $derived(t(
    sourceId ? "home.tag_count" : viewPreferences.grouping === "type" ? "home.type_count" : "home.group_count",
    { sections: sections.filter(section => section.key !== "ungrouped").length, count: filtered.length },
  ));
  // Flat list in display order — what arrow-key nav walks.
  let visibleSections = $derived(sections.filter(section => section.offset >= 0));
  let navItems = $derived(visibleSections.flatMap((section) => section.items));

  const detailId = $props.id();
  let detail = $state.raw<{ anchor: HTMLButtonElement; id: string; touch: boolean } | null>(null);
  // Resolve against the current snapshot, including when a refresh reuses the same card.
  let detailItem = $derived(detail && navItems.find(item => item.id === detail?.id));
  let detailTimer: ReturnType<typeof setTimeout>;
  let press: PointerEvent | null = null;
  let held: HTMLButtonElement | null = null;

  function cancelTimer() {
    clearTimeout(detailTimer);
    press = null;
  }

  function closeDetails() {
    cancelTimer();
    detail = null;
  }
  onDestroy(cancelTimer);

  function showDetails(anchor: HTMLButtonElement, id: string, touch = false) {
    cancelTimer();
    if (!anchor.isConnected || app.activeWorkspaceId() !== workspaceId || app.settingsActive()) return;
    if (touch) held = anchor;
    detail = { anchor, id, touch };
  }

  function enterCard(event: PointerEvent, anchor: HTMLButtonElement, id: string) {
    if (sourceMenuOpen || event.pointerType !== "mouse" || event.buttons) return;
    cancelTimer();
    if (detail?.anchor === anchor) return;
    detail = null;
    detailTimer = setTimeout(() => showDetails(anchor, id), 350);
  }

  function leaveCard(event: PointerEvent) {
    if (event.pointerType !== "mouse") return;
    cancelTimer();
    if (detail) detailTimer = setTimeout(closeDetails, 160);
  }

  function pressCard(event: PointerEvent, anchor: HTMLButtonElement, id: string) {
    closeDetails();
    held = null;
    if (event.pointerType !== "touch" && event.pointerType !== "pen") return;
    press = event;
    detailTimer = setTimeout(() => showDetails(anchor, id, true), 480);
  }

  function moveCard(event: PointerEvent) {
    if (press && Math.hypot(press.clientX - event.clientX, press.clientY - event.clientY) > 10) cancelTimer();
  }

  $effect(() => {
    if (app.activeWorkspaceId() !== workspaceId || app.settingsActive() || methodTarget
      || (detail && (!detailItem || !detail.anchor.isConnected))) closeDetails();
  });

  function getCols(): number {
    const el = homeElement.querySelector(".grid");
    if (!el) return 3;
    return getComputedStyle(el).gridTemplateColumns.split(" ").length;
  }

  // Locate which section a global navIdx falls into.
  function findSection(idx: number) {
    for (let sIdx = 0; sIdx < visibleSections.length; sIdx++) {
      const s = visibleSections[sIdx];
      if (idx < s.offset + s.items.length) return { s, sIdx, i: idx - s.offset };
    }
    return null;
  }

  function selectCard(index: number) {
    navIdx = index;
    homeElement.querySelectorAll(".card-btn")[index]?.scrollIntoView({ block: "nearest" });
  }

  function handleHomeKey(e: KeyboardEvent) {
    if (e.defaultPrevented || e.isComposing || e.keyCode === 229) return;
    if (app.activeTabId() !== paneId || app.settingsActive() || canHandleBack()) return;
    if (!(e.target instanceof Element) || !homeElement) return;
    const target = e.target;
    if (target === searchInput) {
      if (e.key === "Enter") {
        e.preventDefault();
        homeElement.focus({ preventScroll: true });
      }
      return;
    }

    const fromPage = target === document.body || target === homeElement || target === homeElement.closest(".pane");
    const inHome = homeElement.contains(target);
    const fromGrid = inHome && (target.matches(".grid") || !!target.closest(".card-btn"));
    if (!e.ctrlKey && !e.metaKey && !e.altKey && /^[a-zA-Z]$/.test(e.key)) {
      // Switching sources or returning from another tab can leave focus on the button.
      const fromButton = (inHome && target.matches("button"))
        || (paneId === "home" && target.hasAttribute("data-home-trigger"));
      if (!fromPage && !fromGrid && !fromButton) return;
      e.preventDefault();
      closeDetails();
      query += e.key;
      searchInput.focus();
      return;
    }

    // Keep native button navigation and don't launch a result by holding Enter in search.
    if (!fromPage && !fromGrid) return;
    if (e.key === "Enter" && e.repeat) { e.preventDefault(); return; }
    if (e.key.startsWith("Arrow") || e.key === "Enter") closeDetails();
    const total = navItems.length;
    if (!total) return;

    // Initialize nav on first arrow / Enter — top-left.
    if (navIdx < 0 && (e.key.startsWith("Arrow") || e.key === "Enter")) {
      selectCard(0);
      e.preventDefault();
      return;
    }
    const cols = getCols();

    if (e.key === "ArrowRight") {
      e.preventDefault();
      selectCard(Math.min(navIdx + 1, total - 1));
    } else if (e.key === "ArrowLeft") {
      e.preventDefault();
      selectCard(Math.max(navIdx - 1, 0));
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      const cur = findSection(navIdx);
      if (!cur) return;
      const col = cur.i % cols;
      if (cur.i + cols < cur.s.items.length) {
        selectCard(cur.s.offset + cur.i + cols); // next row within this section
      } else if (cur.sIdx + 1 < visibleSections.length) {
        const next = visibleSections[cur.sIdx + 1]; // next section, same column
        selectCard(next.offset + Math.min(col, next.items.length - 1));
      }
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      const cur = findSection(navIdx);
      if (!cur) return;
      const col = cur.i % cols;
      if (cur.i - cols >= 0) {
        selectCard(cur.s.offset + cur.i - cols); // prev row within this section
      } else if (cur.sIdx - 1 >= 0) {
        const prev = visibleSections[cur.sIdx - 1]; // prev section, last row, same column
        const lastRowStart = Math.floor((prev.items.length - 1) / cols) * cols;
        selectCard(prev.offset + Math.min(lastRowStart + col, prev.items.length - 1));
      }
    } else if (e.key === "Enter" && navIdx >= 0 && navIdx < total) {
      e.preventDefault();
      activate(navItems[navIdx]);
    }
  }

  $effect(() => {
    syncStatus.configurationRevision();
    if (app.activeWorkspaceId() !== workspaceId || app.settingsActive()) {
      homeRefresh.cancel();
      return;
    }
    void homeRefresh.refresh();
    return () => homeRefresh.cancel();
  });

  $effect(() => {
    if (app.activeWorkspaceId() !== workspaceId || app.settingsActive()) return;
    syncStatus.configurationRevision();
    // Another window or the CLI can change an instance's credential between refreshes.
    if (app.capabilities().cloudDiscovery) discovery.targets();
    void credentialRefresh.refresh();
    return () => credentialRefresh.cancel();
  });

  $effect(() => {
    if (!canDiscover || app.activeWorkspaceId() !== workspaceId || app.settingsActive()) return;
    syncStatus.configurationRevision();
    discovery.configurationRevision();
    // A refresh can see source edits made outside this window's storage domain.
    discovery.targets();
    void discoveryRefresh.refresh();
    return () => discoveryRefresh.cancel();
  });

  // Clear the selection whenever any layout input changes — otherwise the
  // highlight could point at a different item after filtering or reordering.
  // First arrow press re-enters at top-left.
  $effect(() => {
    void query;
    void viewPreferences.grouping;
    void viewPreferences.sorting;
    void navItems.map((item) => item.id).join("\0");
    navIdx = -1;
  });

  function setGrouping(grouping: HomeGrouping) {
    if (viewPreferences.grouping === grouping) return;
    viewPreferences = updateHomeViewPreferences(viewPreferences, { grouping });
  }

  function setSorting(sorting: HomeSorting) {
    if (viewPreferences.sorting === sorting) return;
    viewPreferences = updateHomeViewPreferences(viewPreferences, { sorting }, sourceId);
  }

  function toggleFold(key?: string) {
    // Sibling panes share storage but don't receive each other's storage events.
    const next = new Set(loadHomeViewPreferences(sourceId, viewPreferences).collapsed);
    const keys = key ? [key] : sections.map(section => section.key);
    const expand = key ? collapsed.has(key) : visibleSections.length < sections.length;
    for (const id of keys) {
      if (expand) next.delete(id);
      else next.add(id);
    }
    viewPreferences = updateHomeViewPreferences(viewPreferences, { collapsed: [...next] }, sourceId);
  }

  async function activate(it: HomeItem, button: HTMLButtonElement | null = null, chooseMethod = false) {
    const target = it.awsTarget;
    const spec = target?.connector_spec;
    if (!target || spec?.type !== "aws_native") return it.open(null);

    // CLI changes do not send storage events. Check the saved method before
    // testing for a missing credential or opening the editor.
    try {
      const current = await discovery.refreshAwsConnection(spec);
      if (!current) return;
      const ssh = current.ssh ?? null;
      if (ssh && !credentials.some(c => c.id === ssh.credential_id)) await credentialRefresh.refresh();
      if (app.activeTabId() !== paneId || app.settingsActive() || methodTarget || sourceId !== target.source_id
        || !tagReady(target.name) || !dynamicTargets.includes(target) || target.connector_spec !== current) return;
      if (!chooseMethod && (!ssh || credentials.some(c => c.id === ssh.credential_id))) return it.open(ssh);
      methodButton = button;
      methodTarget = target;
    } catch (error) {
      toast.error(errMsg(error));
    }
  }

  function closeMethodDialog() {
    methodTarget = null;
    methodButton?.focus();
    methodButton = null;
  }

  function connectWithMethod(ssh: app.AwsSsmSshOptions | null) {
    const target = methodTarget;
    if (!target) return;
    closeMethodDialog();
    app.connectDynamicTarget(target, paneId, ssh, tagsByName?.get(target.name));
  }

  function toggleProfilePin(profileId: string) {
    if (app.isProfilePinned(profileId)) app.unpinProfile(profileId);
    else app.pinProfile(profileId);
  }

  function connectProfile(p: Profile) {
    const tabId = `ssh:${crypto.randomUUID()}`;
    const cred = credentials.find((c) => c.id === p.credential_id);
    app.openTab({
      id: tabId, type: "ssh", label: p.name,
      meta: {
        profileId: p.id,
        host: p.host, port: String(p.port),
        username: cred?.username ?? "",
        authType: cred?.type ?? "password",
        secret: cred?.secret ?? "",
      },
    }, paneId);
  }

  function openForward(f: Forward) {
    const fp = profiles.find((p) => p.id === f.profile_id);
    const id = `fwd:${f.id}:${Date.now()}`;
    app.openTab({
      id, type: "forward", label: f.name,
      meta: {
        forwardId: f.id, name: f.name,
        ruleCount: String(f.rules.length),
        profileName: fp?.name ?? "?",
      },
    }, paneId);
  }

  function openLocal() {
    app.openTab({
      id: `local:${crypto.randomUUID()}`,
      type: "local",
      label: t("tab.local"),
    }, paneId);
  }
</script>

<svelte:window onkeydown={handleHomeKey} onblur={() => { sourceMenuOpen = false; closeDetails(); }}
  onpointerdowncapture={dismissOutside} onfocuscapture={dismissOutside} />

<div
  class="home"
  bind:this={homeElement}
  role="presentation"
  tabindex="-1"
  onscroll={closeDetails}
  onpointerdown={() => app.setActivePane(paneId)}
  onfocusin={() => app.setActivePane(paneId)}
>
  <div class="view-bar">
    <div class="source-picker" bind:this={sourcePicker} role="presentation" onkeydown={handleSourceKey}>
      <button class="source-trigger" bind:this={sourceTrigger} disabled={!canDiscover}
        aria-expanded={canDiscover ? sourceMenuOpen : undefined}
        onclick={() => sourceMenuOpen = !sourceMenuOpen}>
        <AppIcon name={source ? dynamicPlatformIconName(source.platform) : "terminal"} size={20} />
        <span title={sourceLabel}>{sourceLabel}</span>
        {#if canDiscover}
          <svg aria-hidden="true" width="16" height="16" viewBox="0 0 16 16" fill="none">
            <path d="m4 6 4 4 4-4" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>
          </svg>
        {/if}
      </button>
      {#if sourceMenuOpen}
        <nav class="source-menu surface-menu" aria-label={t("home.sources")} tabindex="-1">
          <div class="source-caption">{t("home.sources")}</div>
          {#each [null, ...sources] as item (item?.id ?? "")}
            {@const id = item?.id ?? ""}
            <button data-source={id} aria-current={sourceId === id ? "page" : undefined}
              onclick={() => selectSource(id)}>
              <AppIcon name={item ? dynamicPlatformIconName(item.platform) : "terminal"} size={17} />
              <span>{item?.name ?? t("settings.section.connection_list")}</span>
              <span class="count">{item ? sourceCounts.get(id) ?? 0 : staticItems.length}</span>
              {#if sourceId === id}<AppIcon name="check" size={15} />{/if}
            </button>
            {#if !item && sources.length}<hr />{/if}
          {/each}
          <hr />
          <button class="add-source" onclick={() => { sourceMenuOpen = false; app.navigate("dynamic-discovery"); }}>
            <AppIcon name="add" size={17} />{t("settings.section.dynamic_discovery")}
          </button>
        </nav>
      {/if}
    </div>
    <div class="summary">
      <span>{summary}</span>
      {#if sourceId}
        {@const label = t("home.refresh_source", { source: sourceLabel })}
        <button type="button" class="refresh-source" title={label} aria-label={label}
          disabled={discovery.refreshing()} aria-busy={discovery.refreshing(sourceId)}
          onclick={() => discovery.refresh(sourceId).catch(error => toast.error(errMsg(error)))}>
          <AppIcon name="refresh" size={16} />
        </button>
      {/if}
      {#if allItems.length}
        <button class="fold-all" disabled={!!query} onclick={() => toggleFold()}>
          {t(visibleSections.length < sections.length ? "home.expand_all" : "home.collapse_all")}
        </button>
      {/if}
    </div>
    <div class="home-controls">
      {#if paneId !== "home" && app.capabilities().localPty}
        <button type="button" class="btn" onclick={openLocal}>
          <AppIcon name="terminal" size={16} />{t("tab.new_terminal")}
        </button>
      {/if}
      {#if !sourceId}
        <div class="segmented" role="group" aria-label={t("home.display.aria")}>
          <button
            type="button"
            class:active={viewPreferences.grouping === "group"}
            aria-pressed={viewPreferences.grouping === "group"}
            onclick={() => setGrouping("group")}
          >{t("home.display.group")}</button>
          <button
            type="button"
            class:active={viewPreferences.grouping === "type"}
            aria-pressed={viewPreferences.grouping === "type"}
            onclick={() => setGrouping("type")}
          >{t("home.display.type")}</button>
        </div>
      {/if}
      <div class="sort-search" style:--search-size="{sortHeight}px">
        <div class="segmented" role="group" aria-label={t("home.sort.aria")}
          bind:offsetHeight={sortHeight} inert={searchExpanded}>
          <button
            type="button"
            class:active={viewPreferences.sorting === "name"}
            aria-pressed={viewPreferences.sorting === "name"}
            onclick={() => setSorting("name")}
          >{t("home.sort.az")}</button>
          <button
            type="button"
            class:active={viewPreferences.sorting === "recent"}
            aria-pressed={viewPreferences.sorting === "recent"}
            onclick={() => setSorting("recent")}
          >{t("home.sort.recent")}</button>
        </div>
        <!--
          From Uiverse.io by krlozCJ - https://uiverse.io/krlozCJ/splendid-starfish-73
          MIT License, Copyright (c) krlozCJ (Carlos Juárez)
        -->
        <div class="home-search" class:expanded={searchExpanded}>
          <input
            class="search-input"
            type="search"
            bind:this={searchInput}
            bind:value={query}
            onfocus={() => searchFocused = true}
            onblur={() => searchFocused = false}
            aria-label={t("home.search_source", { source: sourceLabel })}
            placeholder="{t('common.search')}…"
          />
          <svg class="search-icon" aria-hidden="true" viewBox="0 0 512 512" fill="none" stroke="currentColor" stroke-width="32" stroke-miterlimit="10">
            <path d="M221.09 64a157.09 157.09 0 10157.09 157.09A157.1 157.1 0 00221.09 64z" />
            <path stroke-linecap="round" d="M338.29 338.29L448 448" />
          </svg>
        </div>
      </div>
    </div>
  </div>

  {#if sourceId && sourceError}
    <p class="source-error" role="alert">{errMsg(sourceError)}</p>
  {/if}
  {#if sections.length > 0}
    {#each sections as section, sIdx (section.key)}
      {@const headingId = `home-section-${paneId}-${sIdx}`}
      <section aria-labelledby={headingId}>
        <h2 id={headingId} class="section-label">
          <button class="section-toggle" aria-expanded={section.offset >= 0} disabled={!!query}
            onclick={() => toggleFold(section.key)}>
            {#if !query}
              <svg viewBox="0 0 16 16" width="16" height="16" aria-hidden="true">
                <path d="m6 4 4 4-4 4" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" />
              </svg>
            {/if}
            {#if section.color}<span class="marker" style:background={section.color}></span>{/if}
            {section.label}
          </button>
          <span class="count">{section.items.length}</span>
        </h2>
        {#if section.offset >= 0}
          <div class="grid" aria-labelledby={headingId}>
            {#each section.items as it, i (it.id)}
              <div class="card-wrap">
                <button
                  class="card-btn surface-raised"
                  class:selected={navIdx === section.offset + i}
                  class:has-method={!!it.awsTarget}
                  class:has-pin={!!it.pinProfileId}
                  aria-describedby={detail?.id === it.id ? detailId : undefined}
                  onpointerenter={e => enterCard(e, e.currentTarget, it.id)}
                  onpointerleave={leaveCard}
                  onpointerdown={e => pressCard(e, e.currentTarget, it.id)}
                  onpointermove={moveCard}
                  onpointerup={cancelTimer}
                  onpointercancel={cancelTimer}
                  oncontextmenu={e => {
                    if (isTouchContextMenu(e)) { e.preventDefault(); e.stopPropagation(); }
                  }}
                  onfocus={e => {
                    navIdx = section.offset + i;
                    if (!press && e.currentTarget.matches(":focus-visible")) showDetails(e.currentTarget, it.id);
                  }}
                  onclick={e => {
                    if (held === e.currentTarget) { held = null; return; }
                    closeDetails();
                    activate(it, e.currentTarget);
                  }}
                >
                  <div class="card-icon {it.iconClass}"><AppIcon name={it.icon} size={20} /></div>
                  <div class="card-body">
                    <div class="card-name">{it.name}</div>
                    <div class="card-sub">{it.sub}</div>
                  </div>
                </button>
                {#if it.awsTarget}
                  <button
                    type="button" class="method-btn" aria-haspopup="dialog"
                    aria-label={t("aws.connection_method_for", { name: it.name })}
                    title={t("aws.connection_method")}
                    onclick={e => activate(it, e.currentTarget, true)}
                  ><svg aria-hidden="true" width="16" height="16" viewBox="0 0 16 16" fill="none"><path d="m4 6 4 4 4-4" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg></button>
                {:else if it.pinProfileId}
                  <button
                    class="pin-btn"
                    class:pinned={app.isProfilePinned(it.pinProfileId)}
                    title={app.isProfilePinned(it.pinProfileId) ? "Unpin" : "Pin to sidebar"}
                    aria-label={app.isProfilePinned(it.pinProfileId) ? "Unpin" : "Pin to sidebar"}
                    onclick={(e) => { e.stopPropagation(); if (it.pinProfileId) toggleProfilePin(it.pinProfileId); }}
                  ><AppIcon name="star" size={16} filled={app.isProfilePinned(it.pinProfileId)} /></button>
                {/if}
              </div>
            {/each}
          </div>
        {/if}
      </section>
    {/each}
  {:else if sourceId && !allItems.length && sourceCounts.get(sourceId)}
    <p class="empty-state">{t("dynamic_discovery.refreshing")}</p>
  {:else if query}
    <p class="empty-state">{t("home.no_results")}</p>
  {:else if sourceId}
    {#if !sourceError}
      <p class="empty-state">{t(discovery.refreshing(sourceId) ? "dynamic_discovery.refreshing" : "home.empty_source")}</p>
    {/if}
  {:else}
    <div class="empty-state">
      <p>{t("home.empty.title")}</p>
      <p class="cta">{t("home.empty.cta")}</p>
      <div class="empty-actions">
        <button class="btn btn-accent" onclick={() => app.navigate("settings")}>{t("home.empty.go_settings")}</button>
        <button class="btn" onclick={() => app.navigate("connections")}>{t("home.empty.migrate")}</button>
      </div>
    </div>
  {/if}
</div>

{#if detail && detailItem}
  {@const group = (source ? tags : groups).find(g => g.id === detailItem?.groupId)}
  {#key detail.anchor}
    <HomeCardDetails id={detailId} anchor={detail.anchor} touch={detail.touch}
      item={detailItem} context={source?.name ?? (detailItem.kind === "ssh" ? "SSH" : kindLabel(detailItem.kind))}
      label={group?.name ?? t(source ? "home.untagged" : "profile.ungrouped")} color={group?.color}
      onClose={closeDetails} onEnter={cancelTimer} onLeave={leaveCard} />
  {/key}
{/if}

{#if methodTarget?.connector_spec.type === "aws_native" && app.activeTabId() === paneId && !app.settingsActive()}
  <AwsConnectionDialog name={methodTarget.name} spec={methodTarget.connector_spec} {credentials}
    tagReady={tagReady(methodTarget.name)}
    onClose={closeMethodDialog} onConnect={connectWithMethod} />
{/if}

<style>
  .home { padding: clamp(12px, 3vw, 24px); flex: 1; overflow-y: auto; min-height: 0; min-width: 0; container-type: size; }
  .view-bar, .summary, .home-controls {
    display: flex; flex-wrap: wrap; align-items: center; gap: 8px;
  }
  .view-bar { column-gap: 15px; margin-bottom: 12px; }
  .source-picker { position: relative; min-width: 0; max-width: min(100%, 320px); margin-left: -6px; }
  .source-picker button, .summary button, .section-toggle {
    display: inline-flex; align-items: center; gap: 7px; max-width: 100%;
    background: transparent; border: none; cursor: pointer; font: inherit; color: var(--text-sub);
  }
  .source-picker :global(svg) { flex: none; }
  .source-picker .source-trigger {
    display: flex; min-height: 36px; padding: 0 8px; border-radius: var(--radius-sm);
    color: var(--text); font-size: 17px; font-weight: 650; letter-spacing: -0.02em;
  }
  .source-trigger span { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .source-trigger :global(svg:first-child) { color: var(--accent); }
  .source-trigger svg { color: var(--text-sub); }
  .source-trigger[aria-expanded="true"] svg { transform: rotate(180deg); }
  .source-picker .source-trigger:disabled { opacity: 1; cursor: default; }
  .source-trigger:hover:enabled, .source-trigger[aria-expanded="true"] { background: var(--surface); }
  .source-menu {
    position: absolute; left: 6px; top: calc(100% + 8px); z-index: 5;
    width: min(254px, 100cqi); max-height: clamp(92px, 100cqh - 54px, 400px);
    overflow-y: auto; overscroll-behavior: contain; padding: 12px 8px 8px;
    display: flex; flex-direction: column; gap: 4px;
  }
  .source-caption { padding: 0 10px 5px; font-size: 12px; color: var(--text-sub); font-weight: 600; }
  .source-menu hr { height: 1px; flex: none; border: 0; background: var(--divider); margin: 5px 7px; }
  .source-menu button {
    flex: none; min-height: 39px; gap: 9px; padding: 6px 10px; border-radius: var(--radius-sm);
    text-align: left; color: var(--text); overflow-wrap: anywhere;
  }
  .source-menu button:hover, .source-menu [aria-current="page"] { background: var(--accent-soft); color: var(--accent); }
  .source-menu [aria-current="page"] { font-weight: 600; }
  .source-menu .add-source, .summary button:hover:enabled, .section-toggle:hover:not(:disabled) { color: var(--accent); }
  .source-picker button:focus-visible, .summary button:focus-visible { outline: 2px solid var(--accent); outline-offset: 1px; }
  .count {
    font-size: 12px; font-weight: 500; line-height: 1.5; padding: 0 6px; flex-shrink: 0;
    border-radius: 6px; background: var(--surface); color: var(--text-sub); font-variant-numeric: tabular-nums;
  }
  .source-menu .count { margin-left: auto; padding: 0; background: none; }
  .source-menu [aria-current="page"] .count { color: var(--accent); }
  .home-controls { justify-content: flex-end; margin-left: auto; min-width: 0; }
  .sort-search { position: relative; display: flex; gap: inherit; }
  /* Reserve only the closed button. The field grows over the sort controls. */
  .sort-search::after { content: ""; width: var(--search-size); }
  .sort-search .segmented { transition: opacity 0.15s ease; }
  .sort-search .segmented[inert] { opacity: 0; }
  .home-search {
    position: absolute;
    inset: 0 0 0 auto;
    width: var(--search-size);
    border-radius: 50px;
    transition: width 0.3s ease, box-shadow 0.3s ease;
  }
  .home-search.expanded { width: 100%; box-shadow: var(--shadow-menu); }
  .home-search .search-input {
    appearance: none;
    width: 100%;
    height: 100%;
    padding: 0;
    border-radius: inherit;
    font-size: 15px;
    box-shadow: var(--raised-sm);
    transition: padding-right 0.3s ease, box-shadow 0.3s ease;
    cursor: pointer;
  }
  :global([data-mode="dark"]) .search-input { color-scheme: dark; }
  .home-search:not(.expanded) .search-input::placeholder { color: transparent; }
  .expanded .search-input {
    padding: 0 12px 0 var(--search-size);
    cursor: text;
    box-shadow: var(--pressed);
  }
  .search-icon {
    position: absolute;
    top: 0;
    left: 0;
    width: var(--search-size);
    height: var(--search-size);
    padding: calc(var(--search-size) * 0.2);
    pointer-events: none;
  }
  .expanded .search-icon {
    pointer-events: all;
    cursor: pointer;
  }
  .summary { font-size: 12px; color: var(--text-sub); }
  .summary span { border-left: 1px solid var(--divider); padding-left: 15px; }
  .fold-all, .refresh-source { font-weight: 600; padding: 6px; }
  .fold-all:disabled { visibility: hidden; }
  .refresh-source:disabled { cursor: default; opacity: 0.6; }
  @media (prefers-reduced-motion: no-preference) {
    .refresh-source[aria-busy="true"] :global(svg) { animation: refresh-spin 1s linear infinite; }
  }
  @keyframes refresh-spin { to { transform: rotate(-360deg); } }
  .source-error { color: var(--error); overflow-wrap: anywhere; }
  .segmented {
    display: inline-flex;
    padding: 2px;
    border: 1px solid var(--divider);
    border-radius: var(--radius-sm);
    background: var(--surface);
  }
  .segmented button {
    padding: 5px 10px;
    border: 0;
    border-radius: calc(var(--radius-sm) - 2px);
    background: transparent;
    color: var(--text-sub);
    cursor: pointer;
    font-family: inherit;
    font-size: 12px;
    font-weight: 600;
    white-space: nowrap;
  }
  .segmented button:hover:not(.active) { color: var(--text); }
  .segmented button.active {
    background: color-mix(in srgb, var(--accent) 12%, var(--bg));
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--accent) 55%, transparent);
    color: var(--text);
  }
  .segmented button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  .home section + section { border-top: 1px solid var(--divider); }
  .section-label {
    display: flex; align-items: center; gap: 7px;
    padding: 0; font-size: 14px; font-weight: 600; text-transform: none; letter-spacing: normal;
  }
  .section-toggle {
    min-width: 0; text-align: left; padding: 13px 0; color: var(--text); overflow-wrap: anywhere;
  }
  .section-toggle:disabled { cursor: default; opacity: 1; }
  .section-toggle svg { flex: none; color: var(--text-sub); }
  .section-toggle[aria-expanded="true"] svg { transform: rotate(90deg); }
  .marker { width: 4px; height: 15px; flex: none; border-radius: 3px; }

  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(min(190px, 100%), 1fr));
    gap: 14px;
    margin: 2px 0 18px;
  }

  .card-wrap { position: relative; min-width: 0; }
  .card-btn.has-method { padding-right: 48px; }
  .card-btn.has-pin .card-name { margin-right: 18px; }
  .method-btn {
    position: absolute; inset: 0 0 0 auto; width: 44px;
    display: grid; place-content: center;
    border: 0; border-inline-start: 1px solid var(--divider); border-radius: 0 var(--radius) var(--radius) 0;
    background: transparent; color: var(--text-sub); cursor: pointer;
  }
  .method-btn:hover, .method-btn:focus-visible { background: var(--accent-soft); color: var(--accent); }
  .pin-btn {
    position: absolute; top: 6px; right: 6px;
    display: grid; place-items: center;
    background: none; border: none;
    color: var(--text-dim); cursor: pointer;
    opacity: 0; transition: opacity 0.15s;
    padding: 2px 4px; line-height: 1;
  }
  .card-wrap:hover .pin-btn, .pin-btn.pinned { opacity: 1; }
  .pin-btn.pinned { color: var(--warning); }
  .pin-btn:hover { color: var(--accent); }

  .card-btn {
    display: flex; align-items: flex-start; gap: calc(12px * var(--density));
    padding: calc(14px * var(--density)); text-align: left; width: 100%; height: 100%;
    border: none; cursor: pointer; font-family: inherit;
    transition: box-shadow 0.2s;
  }
  .card-btn[aria-describedby] { outline: 1px solid var(--accent); outline-offset: -1px; }
  .card-btn.selected { outline: 2px solid var(--accent); outline-offset: -2px; }
  .card-btn:active { box-shadow: var(--pressed); }

  .card-icon {
    width: 36px; height: 36px; border-radius: 10px;
    background: var(--accent-soft); color: var(--accent);
    display: flex; align-items: center; justify-content: center;
    font-weight: 700; font-size: 14px; flex-shrink: 0;
  }
  .card-icon.fwd { background: color-mix(in srgb, var(--success) 15%, transparent); color: var(--success); }
  .card-icon.serial { background: color-mix(in srgb, var(--warning) 18%, transparent); color: var(--warning); }
  .card-icon.telnet { background: color-mix(in srgb, var(--purple) 15%, transparent); color: var(--purple); }
  .card-icon.docker { background: var(--accent-soft); color: var(--accent); }
  .card-icon.k8s { background: color-mix(in srgb, var(--purple) 15%, transparent); color: var(--purple); }

  .card-body { flex: 1; min-width: 0; }
  .card-name {
    font-weight: 600; font-size: 14px; color: var(--text); margin-bottom: 2px;
    display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 2;
    overflow: hidden; overflow-wrap: anywhere;
  }
  .card-sub { font-size: 12px; color: var(--text-sub); font-family: var(--term-font); overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }

  .empty-state { text-align: center; padding: 60px 24px; color: var(--text-dim); }
  .empty-state p { margin-bottom: 12px; }
  .empty-state .cta { font-size: 13px; }
  .empty-actions { display: flex; flex-wrap: wrap; justify-content: center; gap: 8px; }

  @container (min-width: 1000px) {
    .grid { grid-template-columns: repeat(4, minmax(0, 1fr)); }
  }
  @container (max-width: 665px) {
    .source-picker .source-trigger { font-size: 15px; }
    .summary span { border: 0; padding-left: 0; }
    .view-bar { column-gap: 10px; }
  }
  @container (max-width: 520px) {
    .view-bar, .home-controls { gap: 6px; }
    .fold-all { padding-inline: 2px; }
    .segmented button { padding: 5px 8px; }
  }
  @media (pointer: coarse) {
    /* Keep iOS from zooming the viewport when the search receives focus. */
    .home-search .search-input { font-size: 16px; }
    .source-picker .source-trigger, .source-menu button, .section-toggle, .segmented button, .summary button { min-height: 44px; }
    .refresh-source { min-width: 44px; justify-content: center; }
  }
</style>
