import { invoke, isTauri } from '@tauri-apps/api/core';
import type {
  AppHealth,
  HealthState,
  WorkspaceCounts,
  WorkspaceCountsState,
} from '../types/fovea';

const BROWSER_MOCK_HEALTH: AppHealth = {
  coreName: 'fovea-core',
  coreVersion: '0.1.0',
  shellVersion: '浏览器预览',
  status: 'degraded',
  journalMode: 'mock',
  schemaVersion: 1,
  dbReady: false,
};

const BROWSER_MOCK_COUNTS: WorkspaceCounts = {
  inboxCount: 0,
  projectsCount: 0,
  tagsCount: 0,
  flaggedCount: 0,
  schemaVersion: 1,
};

/**
 * Queries `app_health` from the Tauri 2 desktop shell, gracefully degrading
 * to a mock snapshot when opened in a regular web browser.
 */
export async function fetchAppHealth(): Promise<HealthState> {
  if (!isTauri()) {
    return {
      mode: 'browser',
      connected: false,
      data: { ...BROWSER_MOCK_HEALTH },
      detail: '当前处于普通浏览器预览环境，已使用本地 Mock 降级展示。',
    };
  }

  try {
    const data = await invoke<AppHealth>('app_health');
    return {
      mode: 'tauri',
      connected: data.dbReady && data.status === 'ok',
      data,
      detail: `已连接本地 SQLite（${data.journalMode.toUpperCase()} · Schema v${data.schemaVersion}）。`,
    };
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    return {
      mode: 'tauri',
      connected: false,
      data: {
        ...BROWSER_MOCK_HEALTH,
        shellVersion: 'Tauri 2',
        status: 'error',
        journalMode: 'unavailable',
      },
      detail: `调用 app_health 失败：${message}`,
    };
  }
}

/**
 * Queries live sidebar counters from SQLite via `get_workspace_counts`,
 * gracefully degrading to zeroed mock counters outside Tauri WebView.
 */
export async function fetchWorkspaceCounts(): Promise<WorkspaceCountsState> {
  if (!isTauri()) {
    return {
      mode: 'browser',
      connected: false,
      data: { ...BROWSER_MOCK_COUNTS },
    };
  }

  try {
    const data = await invoke<WorkspaceCounts>('get_workspace_counts');
    return {
      mode: 'tauri',
      connected: true,
      data,
    };
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    return {
      mode: 'tauri',
      connected: false,
      data: { ...BROWSER_MOCK_COUNTS },
      error: message,
    };
  }
}
