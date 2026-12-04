import deviceInfo from '@ohos.deviceInfo';
import type { emitter } from '@kit.BasicServicesKit';
import { ApplicationWindows, AsyncPluginBase, BridgeCallContext, BridgeContextRequirement, BridgeTypedValue } from '@ohos-rs/ability';
import { hasSerial } from './serial/SerialBackend';

class DeviceResponse {
  readonly systemBack: boolean;
  readonly deviceType: string = deviceInfo.deviceType;
  readonly serial: boolean = hasSerial();
  readonly multiWindow: boolean = canIUse('SystemCapability.Window.SessionManager');
  readonly folderSelection: boolean = canIUse('SystemCapability.FileManagement.UserFileService.FolderSelection');

  constructor(systemBack: boolean) {
    this.systemBack = systemBack;
  }
}

class TrayResponse {
  readonly installed: boolean;
  constructor(installed: boolean) { this.installed = installed; }
}

export class RuntimePlugin extends AsyncPluginBase {
  readonly id = 'rssh.runtime';
  readonly requires: BridgeContextRequirement[] = ['ability'];
  private removeTray?: () => void;
  private readonly systemBack: boolean;

  constructor(systemBack: boolean = false) {
    super();
    this.systemBack = systemBack;
  }

  private async installTray(context: BridgeCallContext): Promise<boolean> {
    if (this.removeTray) return true;
    if (deviceInfo.deviceType !== '2in1' || deviceInfo.sdkApiVersion < 15 ||
      !canIUse('SystemCapability.PCService.StatusBarManager')) return false;

    const windows = ApplicationWindows.find(context.sessionId);
    if (!windows) return false;
    const ability = windows.get(0).context;
    const manager = await import('@hms.pcService.statusBarManager');
    if (deviceInfo.sdkApiVersion >= 26 && !await manager.default.isStatusBarCapabilitySupported(ability)) return false;
    const icon = ability.resourceManager.getDrawableDescriptorByName('rssh_tray').getPixelMap();
    const onClick = (event: emitter.EventData): void => {
      if (event.data?.['iconClickType'] === 'leftClick') {
        windows.focus(0).catch((error: Error) => console.error(`Failed to restore RSSH: ${error}`));
      }
    };
    await new Promise<void>((resolve, reject) => {
      // The system supplies the localized Quit item when no custom menu is set.
      manager.default.addToStatusBar(ability, {
        icons: { white: icon, black: icon }, quickOperation: { title: 'RSSH', height: 1, abilityName: '' },
      }, (error) => { if (error) reject(error); else resolve(); });
    });
    try {
      if (!context.isActive()) throw new Error('Tray registration was cancelled');
      manager.default.on('statusBarIconClick', onClick);
    } catch (error) {
      manager.default.removeFromStatusBar(ability);
      throw error as Error;
    }
    this.removeTray = (): void => {
      try { manager.default.off('statusBarIconClick', onClick); }
      finally { manager.default.removeFromStatusBar(ability); }
    };
    return true;
  }

  override onDispose(): void {
    const remove = this.removeTray;
    this.removeTray = undefined;
    remove?.();
  }

  async invokeAsync(action: string, payload: BridgeTypedValue, context: BridgeCallContext): Promise<BridgeTypedValue> {
    if (!context.isActive() || context.isCancelled()) throw new Error('Runtime capability request was cancelled');
    if (action === 'install-tray' && payload.typeName === 'rssh.runtime.DeviceRequest') {
      return { typeName: 'rssh.runtime.TrayResponse', value: new TrayResponse(await this.installTray(context)) };
    }
    if (action !== 'device' || payload.typeName !== 'rssh.runtime.DeviceRequest') {
      throw new Error(`Unsupported runtime action or type '${action}' / '${payload.typeName}'`);
    }
    return { typeName: 'rssh.runtime.DeviceResponse', value: new DeviceResponse(this.systemBack) };
  }
}
