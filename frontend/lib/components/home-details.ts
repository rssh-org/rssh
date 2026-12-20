import { t } from "../i18n/index.svelte.ts";
import type {
  Credential, DynamicDiscoveredTarget, Forward, Profile, SerialProfile, TelnetProfile,
} from "../stores/app.svelte.ts";
import { forwardDetail } from "./connection-list";

type Details = [label: string, value: string][];

function authMethod(type: string): string {
  switch (type) {
    case "key": return t("home.detail.public_key");
    case "agent": return "SSH Agent";
    case "password":
    case "interactive":
    case "none": return t(`credential.type.${type}`);
    default: return "—";
  }
}

function credentialDetails(id: string, credentials: Credential[]): Details {
  const credential = credentials.find(c => c.id === id);
  if (!credential) return [[t("profile.credential"), "—"]];
  return [
    [t("profile.username"), credential.username],
    [t("profile.credential"), credential.name],
    [t("credential.auth_type"), authMethod(credential.type)],
  ];
}

export function sshDetails(profile: Profile, credentials: Credential[], profiles: Profile[]): Details {
  const rows: Details = [
    [t("profile.host"), profile.host],
    [t("profile.port"), String(profile.port)],
    [t("aws.connection_method"), t("connection.type.ssh")],
    ...credentialDetails(profile.credential_id, credentials),
  ];
  const { route } = profile;
  if (route.kind === "bastion") {
    const bastion = profiles.find(p => p.id === route.profile_id);
    rows.push([t("profile.bastion"), bastion?.name ?? "—"]);
  } else if (route.kind === "socks5" || route.kind === "http") {
    const { kind, host, port } = route;
    const address = host.includes(":") ? `[${host}]` : host;
    rows.push([t("profile.proxy"), `${kind === "http" ? "HTTP CONNECT" : "SOCKS5"} ${address}:${port}`]);
  }
  return rows;
}

export function forwardDetails(forward: Forward, profiles: Profile[]): Details {
  const profile = profiles.find(p => p.id === forward.profile_id);
  const rows: Details = [[t("forward.profile"), profile?.name ?? "—"]];
  forward.rules.forEach((rule, index) => {
    rows.push([`${t("forward.rule")} ${index + 1}`, forwardDetail({ ...forward, rules: [rule] })]);
  });
  return rows;
}

export function serialDetails(serial: SerialProfile): Details {
  const { parity, flow_control: flow } = serial;
  return [
    [t("serial.port"), serial.port],
    [t("serial.baud"), String(serial.baud_rate)],
    [t("serial.data_bits"), String(serial.data_bits)],
    [t("serial.parity"), parity === "none" || parity === "odd" || parity === "even" ? t(`serial.parity.${parity}`) : parity],
    [t("serial.stop_bits"), String(serial.stop_bits)],
    [t("serial.flow"), flow === "none" || flow === "software" || flow === "hardware" ? t(`serial.flow.${flow}`) : flow],
  ];
}

export function telnetDetails(telnet: TelnetProfile): Details {
  const echo = telnet.echo_mode ?? (telnet.local_echo ? "on" : "off");
  return [
    [t("telnet.host"), telnet.host],
    [t("telnet.port"), String(telnet.port)],
    [t("telnet.echo_mode"), t(`telnet.echo.${echo}`)],
  ];
}

export function dynamicDetails(target: DynamicDiscoveredTarget, credentials: Credential[]): Details {
  const spec = target.connector_spec;
  const rows: Details = [];
  if (spec.type === "docker_exec" || spec.type === "kubectl_exec") {
    if (spec.type === "docker_exec") {
      if (target.image) rows.push([t("home.detail.image"), target.image]);
      rows.push([t("home.detail.container_id"), spec.container_id]);
    } else {
      rows.push([t("home.detail.namespace"), spec.namespace]);
      if (spec.container) rows.push([t("home.detail.container"), spec.container]);
    }
    rows.push([t("home.detail.context"), spec.context]);
    if (target.status) rows.push([t("home.detail.status"), target.status]);
    rows.push([t("dynamic_discovery.shell"), spec.shell]);
  } else {
    const ssh = spec.type === "aws_native" ? spec.ssh : null;
    rows.push([t("home.detail.instance_id"), spec.instance_id]);
    if (target.private_ip) rows.push([t("home.detail.private_ip"), target.private_ip]);
    if (target.public_ip) rows.push([t("home.detail.public_ip"), target.public_ip]);
    rows.push([t("home.detail.region"), spec.region]);
    if (target.status) rows.push([t("home.detail.status"), target.status]);
    rows.push([t("aws.connection_method"), ssh ? "SSH over SSM" : "SSM Shell"]);
    if (ssh) {
      rows.push(...credentialDetails(ssh.credential_id, credentials));
      rows.push([t("profile.port"), ssh.port_number == null ? t("aws.document_default_port") : String(ssh.port_number)]);
      rows.push([t("aws.session_document"), ssh.document_name]);
    }
  }
  // Older discovery snapshots only carry a display string. Its separators are not a wire format.
  if (target.sub && (!target.status || (spec.type === "docker_exec" && !target.image))) {
    rows.push([t("home.detail.summary"), target.sub]);
  }
  return rows;
}
