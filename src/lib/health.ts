import { invoke, isTauri } from '@tauri-apps/api/core';

export interface AppHealthPayload {
  coreName: string;
  coreVersion: string;
  shellVersion: string;
  status: string;
}

export type RuntimeMode = 'tauri' | 'browser';

export interface HealthViewModel {
  mode: RuntimeMode;
  connected: boolean;
  coreName: string;
  coreVersion: string;
  shellVersion: string;
  status: string;
  detail: string;
}

/**
 * Fetches health status from the Tauri desktop shell (`app_health`),
 * gracefully degrading without throwing when running in a standard browser.
 */
export async function fetchAppHealth(): Promise<HealthViewModel> {
  if (!isTauri()) {
    return {
      mode: 'browser',
      connected: false,
      coreName: 'fovea-core',
      coreVersion: '未连接',
      shellVersion: '浏览器预览模式',
      status: 'degraded',
      detail: '当前运行在非 Tauri WebView 环境中，已自动跳过原生 IPC 调用并安全降级。',
    };
  }

  try {
    const payload = await invoke<AppHealthPayload>('app_health');
    return {
      mode: 'tauri',
      connected: true,
      coreName: payload.coreName,
      coreVersion: payload.coreVersion,
      shellVersion: payload.shellVersion,
      status: payload.status,
      detail: '已通过 Tauri 2 桌面外壳成功连接纯 Rust 领域核心。',
    };
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    return {
      mode: 'tauri',
      connected: false,
      coreName: 'fovea-core',
      coreVersion: '未知',
      shellVersion: 'Tauri 2',
      status: 'error',
      detail: `调用 app_health 失败：${message}`,
    };
  }
}
