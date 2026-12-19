import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { locale, setLocale } from "../i18n/index.svelte.ts";
import type { Credential, DynamicDiscoveredTarget, Profile } from "../stores/app.svelte.ts";
import { dynamicDetails, forwardDetails, serialDetails, sshDetails, telnetDetails } from "./home-details";

const initialLocale = locale();
beforeEach(() => setLocale("zh"));
afterEach(() => setLocale(initialLocale));

const credential: Credential = {
  id: "private-credential-id", name: "Production", username: "deploy", type: "key",
  secret: "private-key", passphrase: "private-passphrase", save_to_remote: false,
};
const profile: Profile = {
  id: "app", name: "App", host: "app.example", port: 2222, credential_id: credential.id,
  bastion_profile_id: "jump", group_id: null, init_command: "sensitive command",
  terminal_encoding: "utf-8", algorithms: { kex: [], key: [], cipher: [], mac: [], compression: [] },
};
const instance = {
  type: "aws_native", source_id: "source", region: "eu-west-1",
  instance_id: "i-123", account_id: "private-account-id",
} as const;
const target: DynamicDiscoveredTarget = {
  id: "target", name: "worker", source_name: "Production", source_id: "source",
  platform: "aws_native", sub: "old · unstructured · value", connector_spec: instance,
};

describe("home connection details", () => {
  it("resolves SSH references by ID without exposing IDs, secrets or commands", () => {
    expect(sshDetails(profile, [credential], [{ ...profile, id: "jump", name: "Bastion" }])).toEqual([
      ["主机", "app.example"], ["端口", "2222"], ["连接方式", "SSH"],
      ["用户名", "deploy"], ["凭证", "Production"], ["认证方式", "公钥"],
      ["堡垒机（跳板）", "Bastion"],
    ]);
    expect(sshDetails(profile, [], [])).toEqual([
      ["主机", "app.example"], ["端口", "2222"], ["连接方式", "SSH"],
      ["凭证", "—"], ["堡垒机（跳板）", "—"],
    ]);
  });

  it("shows the SSH proxy endpoint without its credential ID", () => {
    const rows = sshDetails({
      ...profile, bastion_profile_id: null,
      proxy: { kind: "http", host: "::1", port: 8080, credential_id: "private-proxy-id" },
    }, [], []);
    expect(rows).toContainEqual(["出站代理", "HTTP CONNECT [::1]:8080"]);
    expect(JSON.stringify(rows)).not.toContain("private-proxy-id");
  });

  it("shows every forwarding rule in the right direction", () => {
    setLocale("en");
    expect(forwardDetails({
      id: "forward", name: "Services", profile_id: profile.id, group_id: null,
      rules: [
        { type: "local", local_port: 8000, remote_host: "app", remote_port: 80 },
        { type: "remote", local_port: 9000, remote_host: "test", remote_port: 90 },
        { type: "dynamic", local_port: 1080, remote_host: "unused", remote_port: 0 },
      ],
    }, [profile])).toEqual([
      ["Profile", "App"], ["Rule 1", "-L 8000 → app:80"],
      ["Rule 2", "-R 90 → test:9000"], ["Rule 3", "-D 1080"],
    ]);
  });

  it("shows serial settings and Telnet echo policy without login scripts", () => {
    const line = {
      id: "console", name: "Console", group_id: null, local_echo: true, backspace: "del",
      input_newline: "cr", output_newline: "raw", login_script: "send private-password",
    };
    expect(serialDetails({
      ...line, port: "/dev/ttyUSB0", baud_rate: 115200, data_bits: 8, parity: "even", stop_bits: 1,
      flow_control: "hardware", xany: false, slow_send: false, input_mode: "normal", output_mode: "text",
    })).toEqual([
      ["端口", "/dev/ttyUSB0"], ["波特率", "115200"], ["数据位", "8"],
      ["校验位", "偶校验"], ["停止位", "1"], ["流控", "硬件 (RTS/CTS)"],
    ]);
    const telnet = { ...line, host: "router", port: 23 };
    expect(telnetDetails(telnet)).toEqual([
      ["主机", "router"], ["端口", "23"], ["本地回显", "始终开启"],
    ]);
    expect(telnetDetails({ ...telnet, echo_mode: "auto" })).toContainEqual(["本地回显", "自动（Telnet 协商）"]);
  });

  it("uses structured AWS addresses and the actual SSH over SSM settings", () => {
    const ssh = { credential_id: credential.id, document_name: "Custom-SSH", port_number: null };
    const details = dynamicDetails({
      ...target, status: "running", private_ip: "10.0.0.5", public_ip: "203.0.113.7",
      connector_spec: { ...instance, ssh },
    }, [credential]);
    expect(details).toEqual([
      ["实例 ID", "i-123"], ["私网 IP", "10.0.0.5"], ["公网 IP", "203.0.113.7"],
      ["区域", "eu-west-1"], ["状态", "running"], ["连接方式", "SSH over SSM"],
      ["用户名", "deploy"], ["凭证", "Production"], ["认证方式", "公钥"],
      ["端口", "使用文档的默认端口"], ["SSM 会话文档", "Custom-SSH"],
    ]);
    expect(dynamicDetails({
      ...target, status: "running", connector_spec: { ...instance, ssh: { ...ssh, port_number: 2022 } },
    }, [])).toContainEqual(["端口", "2022"]);
  });

  it("keeps public-only addresses public and omits SSH settings for SSM Shell", () => {
    setLocale("en");
    expect(dynamicDetails({
      ...target, platform: "aws_ssm", public_ip: "203.0.113.7", status: "stopped",
      connector_spec: { ...instance, type: "aws_ssm", profile: "default" },
    }, [credential])).toEqual([
      ["Instance ID", "i-123"], ["Public IP", "203.0.113.7"], ["Region", "eu-west-1"],
      ["Status", "stopped"], ["Connection method", "SSM Shell"],
    ]);
    expect(dynamicDetails(target, [])).toEqual([
      ["Instance ID", "i-123"], ["Region", "eu-west-1"], ["Connection method", "SSM Shell"],
      ["Details", target.sub],
    ]);
  });

  it("keeps container metadata intact, even with separators inside a value", () => {
    const docker: DynamicDiscoveredTarget = {
      ...target, platform: "docker", image: "registry:5000/web:v1", status: "Up 4 hours",
      connector_spec: { type: "docker_exec", context: "a · b", container_name: "worker", container_id: "abcdef", shell: "bash" },
    };
    expect(dynamicDetails(docker, [])).toEqual([
      ["镜像", "registry:5000/web:v1"], ["容器 ID", "abcdef"], ["上下文", "a · b"],
      ["状态", "Up 4 hours"], ["Shell", "bash"],
    ]);
    expect(dynamicDetails({
      ...target, platform: "k8s", status: "Running",
      connector_spec: { type: "kubectl_exec", context: "prod", namespace: "apps", pod: "worker", container: "api", shell: "sh" },
    }, [])).toEqual([
      ["命名空间", "apps"], ["容器", "api"], ["上下文", "prod"],
      ["状态", "Running"], ["Shell", "sh"],
    ]);
  });
});
