/**
 * OSC sequence handlers for the rssh CLI <-> app integration.
 *
 * Currently handles `OSC 7337 ; <kind>:<name> ST`, where kind is one of:
 *   - `open`  open an SSH profile by name
 *   - `fwd`   start a port forward by name
 */

import { invoke } from "@tauri-apps/api/core";
import { errMsg } from "../i18n/index.svelte.ts";
import * as app from "../stores/app.svelte.ts";

const OSC_RSSH_ID = 7337;

export interface OscReporter {
  /** Called when an OSC referenced item cannot be resolved. */
  error(message: string): void;
}

type OscHandler = (name: string, ctx: OscReporter) => Promise<void> | void;

const HANDLERS: Record<string, OscHandler> = {
  open: openProfile,
  fwd: openForward,
};

async function openProfile(name: string, ctx: OscReporter) {
  let profiles: app.Profile[];
  try {
    profiles = await invoke<app.Profile[]>("list_profiles");
  } catch (e) {
    ctx.error(`Profile '${name}': ${errMsg(e)}`);
    return;
  }
  const p = profiles.find(x => x.name.toLowerCase() === name.toLowerCase());
  if (!p) { ctx.error(`Profile '${name}' not found`); return; }
  app.connectSshProfile(p);
}

async function openForward(name: string, ctx: OscReporter) {
  const forwards = await invoke<any[]>("list_forwards");
  const f = forwards.find(x => x.name.toLowerCase() === name.toLowerCase());
  if (!f) { ctx.error(`Forward '${name}' not found`); return; }
  let profileName = "?";
  try { const p = await invoke<any>("get_profile", { id: f.profile_id }); profileName = p.name; } catch {}
  const tid = `fwd:${f.id}:${Date.now()}`;
  app.addTab({
    id: tid, type: "forward", label: f.name,
    meta: {
      forwardId: f.id, name: f.name,
      ruleCount: String(f.rules?.length ?? 1),
      profileName,
    },
  });
}

/** xterm.js Terminal.parser shape we depend on. */
export interface OscParser {
  registerOscHandler(id: number, handler: (data: string) => boolean): void;
}

/** Hook the rssh OSC sequences into a terminal's OSC parser. */
export function registerRsshOscHandlers(parser: OscParser, reporter: OscReporter): void {
  parser.registerOscHandler(OSC_RSSH_ID, (data: string) => {
    const sep = data.indexOf(":");
    if (sep < 0) return false;
    const kind = data.slice(0, sep);
    const name = data.slice(sep + 1);
    const handler = HANDLERS[kind];
    if (!handler) return false;
    void handler(name, reporter);
    return true;
  });
}
