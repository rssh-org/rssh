import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { runInNewContext } from "node:vm";
import ts from "typescript";
import { describe, expect, it, vi } from "vitest";

const sourcePath = fileURLToPath(new URL(
  "../app/common/runtime/src/main/ets/plugins/RuntimePlugin.ets", import.meta.url,
));
const windowCapability = "SystemCapability.Window.SessionManager";
const folderCapability = "SystemCapability.FileManagement.UserFileService.FolderSelection";
const usbSerialCapability = "SystemCapability.USB.USBManager.Serial";
const trayCapability = "SystemCapability.PCService.StatusBarManager";
const busSerialCapability = "SystemCapability.BusManager.Serial";

function harness(deviceType: string, supported: string[], sdkApiVersion = 25, systemBack = false) {
  const canIUse = vi.fn((capability: string) => supported.includes(capability));
  const icon = {};
  const ability = { resourceManager: { getDrawableDescriptorByName: () => ({ getPixelMap: () => icon }) } };
  const windows = { get: () => ({ context: ability }), focus: vi.fn().mockResolvedValue(undefined) };
  const statusBar = {
    addToStatusBar: vi.fn((_ctx: unknown, _item: unknown, done: (error?: Error) => void) => done()),
    isStatusBarCapabilitySupported: vi.fn().mockResolvedValue(true),
    on: vi.fn(), off: vi.fn(), removeFromStatusBar: vi.fn(),
  };
  const modules: Record<string, unknown> = {
    "@ohos.deviceInfo": { default: { deviceType, sdkApiVersion } },
    "@ohos-rs/ability": { AsyncPluginBase: class {}, ApplicationWindows: { find: () => windows } },
    "@hms.pcService.statusBarManager": { default: statusBar },
  };
  type RuntimeModule = { RuntimePlugin: new (systemBack: boolean) => {
    onDispose(): void;
    invokeAsync(action: string, payload: { typeName: string }, context: {
      isActive: () => boolean; isCancelled: () => boolean;
    }): Promise<unknown>;
  } };
  const context = { isActive: () => true, isCancelled: () => false };
  const cache = new Map<string, object>();
  function load(file: string): object {
    const cached = cache.get(file);
    if (cached) return cached;
    const exports = {};
    cache.set(file, exports);
    const code = ts.transpileModule(readFileSync(file, "utf8"), {
      compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS },
    }).outputText;
    runInNewContext(code, { exports, canIUse, require: (name: string) => {
      if (name.startsWith(".")) return load(path.resolve(path.dirname(file), `${name}.ets`));
      if (!(name in modules)) throw new Error(`Unexpected native dependency: ${name}`);
      return modules[name];
    } }, { filename: file });
    return exports;
  }
  const exports = load(sourcePath) as RuntimeModule;
  return { plugin: new exports.RuntimePlugin(systemBack), canIUse, context, statusBar, ability, windows, icon };
}

describe("HarmonyOS runtime capability bridge", () => {
  it("reports device shape and actual system capabilities independently", async () => {
    const h = harness("2in1", [windowCapability, folderCapability]);
    await expect(h.plugin.invokeAsync("device", { typeName: "rssh.runtime.DeviceRequest" }, h.context))
      .resolves.toEqual({ typeName: "rssh.runtime.DeviceResponse", value: {
        serial: false, deviceType: "2in1", multiWindow: true, folderSelection: true, systemBack: false,
      } });
    expect(h.canIUse.mock.calls).toEqual([[usbSerialCapability], [windowCapability], [folderCapability]]);
  });

  it("does not infer native file or window support from being a PC", async () => {
    const h = harness("2in1", [windowCapability]);
    await expect(h.plugin.invokeAsync("device", { typeName: "rssh.runtime.DeviceRequest" }, h.context))
      .resolves.toEqual({ typeName: "rssh.runtime.DeviceResponse", value: {
        serial: false, deviceType: "2in1", multiWindow: true, folderSelection: false, systemBack: false,
      } });
  });

  it.each([
    [18, [usbSerialCapability], false],
    [19, [], false],
    [19, [usbSerialCapability], true],
    [25, [busSerialCapability], false],
    [25, [usbSerialCapability], true],
    [26, [], false],
    [26, [busSerialCapability], true],
    [26, [usbSerialCapability], true],
  ] as Array<[number, string[], boolean]>)("advertises public serial support for API %i and matching system capabilities", async (version, supported, expected) => {
    // The harness rejects either native serial import. Capability discovery
    // must not load them, including on a phone below their supported API.
    const h = harness("2in1", supported, version);
    await expect(h.plugin.invokeAsync("device", { typeName: "rssh.runtime.DeviceRequest" }, h.context))
      .resolves.toMatchObject({ value: { serial: expected } });
  });

  it.each(["phone", "tablet"])("preserves the %s device type for host input policy", async (deviceType) => {
    const h = harness(deviceType, []);
    await expect(h.plugin.invokeAsync("device", { typeName: "rssh.runtime.DeviceRequest" }, h.context))
      .resolves.toEqual({ typeName: "rssh.runtime.DeviceResponse", value: {
        serial: false, deviceType, multiWindow: false, folderSelection: false, systemBack: false,
      } });
  });

  it("reports the installed back handler independently from device shape", async () => {
    const h = harness("tablet", [], 12, true);
    await expect(h.plugin.invokeAsync("device", { typeName: "rssh.runtime.DeviceRequest" }, h.context))
      .resolves.toMatchObject({ value: { deviceType: "tablet", systemBack: true } });
  });

  it.each([
    { isActive: () => false, isCancelled: () => false },
    { isActive: () => true, isCancelled: () => true },
  ])("rejects a detached or cancelled Ability before accessing device APIs", async (context) => {
    const h = harness("2in1", [windowCapability, folderCapability]);
    await expect(h.plugin.invokeAsync("device", { typeName: "rssh.runtime.DeviceRequest" }, context))
      .rejects.toThrow("cancelled");
    expect(h.canIUse).not.toHaveBeenCalled();
  });

  it.each([
    ["unknown", "rssh.runtime.DeviceRequest"],
    ["device", "wrong.Type"],
  ])("rejects a mismatched action or wire type (%s)", async (action, typeName) => {
    const h = harness("2in1", []);
    await expect(h.plugin.invokeAsync(action, { typeName }, h.context)).rejects.toThrow("Unsupported runtime");
  });
});

describe("HarmonyOS desktop tray", () => {
  const request = { typeName: "rssh.runtime.DeviceRequest" };
  it("restores the main window on left click and uses the system Quit menu", async () => {
    const h = harness("2in1", [trayCapability]);
    await expect(h.plugin.invokeAsync("install-tray", request, h.context))
      .resolves.toMatchObject({ value: { installed: true } });
    expect(h.statusBar.addToStatusBar.mock.calls[0].slice(0, 2)).toEqual([h.ability, {
      icons: { white: h.icon, black: h.icon }, quickOperation: { title: "RSSH", height: 1, abilityName: "" },
    }]);
    const [event, click] = h.statusBar.on.mock.calls[0];
    expect(event).toBe("statusBarIconClick");
    click({ data: { iconClickType: "rightClick" } });
    expect(h.windows.focus).not.toHaveBeenCalled();
    click({ data: { iconClickType: "leftClick" } });
    expect(h.windows.focus).toHaveBeenCalledExactlyOnceWith(0);
    h.plugin.onDispose();
    expect(h.statusBar.off).toHaveBeenCalledExactlyOnceWith(event, click);
  });

  it("propagates failed tray registration so the normal window close remains available", async () => {
    const h = harness("2in1", [trayCapability]);
    h.statusBar.addToStatusBar.mockImplementation((_ctx, _item, done) => done(new Error("tray unavailable")));
    await expect(h.plugin.invokeAsync("install-tray", request, h.context)).rejects.toThrow("tray unavailable");
    expect(h.statusBar.on).not.toHaveBeenCalled();
  });

  it("skips a desktop where the status area is unavailable", async () => {
    const h = harness("2in1", [trayCapability], 26);
    h.statusBar.isStatusBarCapabilitySupported.mockResolvedValue(false);
    await expect(h.plugin.invokeAsync("install-tray", request, h.context))
      .resolves.toMatchObject({ value: { installed: false } });
    expect(h.statusBar.addToStatusBar).not.toHaveBeenCalled();
  });

  it.each([["tablet", 26], ["phone", 25], ["2in1", 13]] as const)(
    "preserves normal close on %s API %i", async (device, api) => {
      const h = harness(device, [trayCapability], api);
      await expect(h.plugin.invokeAsync("install-tray", request, h.context))
        .resolves.toMatchObject({ value: { installed: false } });
      expect(h.statusBar.addToStatusBar).not.toHaveBeenCalled();
    });
});
