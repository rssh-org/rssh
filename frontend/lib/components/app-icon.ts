import type { ConnectionKind, DynamicPlatform, TabType } from "../stores/app.svelte.ts";

export const APP_ICON_NAMES = [
  "add",
  "ai",
  "auto",
  "aws",
  "check",
  "chevrons-left",
  "chevrons-right",
  "cloud-download",
  "cloud-upload",
  "copy",
  "docker",
  "edit",
  "file",
  "folder",
  "forward",
  "home",
  "kubernetes",
  "link",
  "pin",
  "play",
  "refresh",
  "save",
  "serial",
  "settings",
  "snippet",
  "ssh",
  "star",
  "telnet",
  "terminal",
  "transfer",
  "trash",
  "warning",
] as const;

export type AppIconName = (typeof APP_ICON_NAMES)[number];

export function sidebarInitial(label: string): string {
  return Array.from(label.trim())[0]?.toUpperCase() ?? "?";
}

export function connectionIconName(kind: ConnectionKind): AppIconName {
  switch (kind) {
    case "ssh": return "ssh";
    case "forward": return "forward";
    case "serial": return "serial";
    case "telnet": return "telnet";
  }
}

export function dynamicPlatformIconName(platform: DynamicPlatform): AppIconName {
  switch (platform) {
    case "docker": return "docker";
    case "k8s": return "kubernetes";
    case "aws_ssm":
    case "aws_native": return "aws";
  }
}

export function tabIconName(type: TabType): AppIconName {
  switch (type) {
    case "home": return "home";
    case "ssh": return "ssh";
    case "local": return "terminal";
    case "serial": return "serial";
    case "telnet": return "telnet";
    case "docker_exec": return "docker";
    case "kubectl_exec": return "kubernetes";
    case "aws_ssm":
    case "aws_native": return "aws";
    case "forward": return "forward";
    case "edit": return "edit";
  }
}
