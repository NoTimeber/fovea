/** Built-in GTD navigation views defined by F-50 for v0.1. */
export type BuiltInView = 'inbox' | 'projects' | 'tags' | 'flagged';

/** Runtime environment indicator for Tauri desktop vs. browser preview fallback. */
export type RuntimeMode = 'tauri' | 'browser';

/** Payload returned by the `app_health` Tauri command. */
export interface AppHealth {
  coreName: string;
  coreVersion: string;
  shellVersion: string;
  status: string;
  journalMode: string;
  schemaVersion: number;
  dbReady: boolean;
}

/** Payload returned by the `get_workspace_counts` Tauri command. */
export interface WorkspaceCounts {
  inboxCount: number;
  projectsCount: number;
  tagsCount: number;
  flaggedCount: number;
  schemaVersion: number;
}

/** UI-ready wrapper around `AppHealth` including connection & fallback metadata. */
export interface HealthState {
  mode: RuntimeMode;
  connected: boolean;
  data: AppHealth;
  detail: string;
}

/** UI-ready wrapper around `WorkspaceCounts`. */
export interface WorkspaceCountsState {
  mode: RuntimeMode;
  connected: boolean;
  data: WorkspaceCounts;
  error?: string;
}

export interface BuiltInViewMeta {
  id: BuiltInView;
  label: string;
  shortcut: string;
  subtitle: string;
  emptyTitle: string;
  emptyDescription: string;
  countKey: keyof Pick<
    WorkspaceCounts,
    'inboxCount' | 'projectsCount' | 'tagsCount' | 'flaggedCount'
  >;
}

export const BUILT_IN_VIEWS: readonly BuiltInViewMeta[] = [
  {
    id: 'inbox',
    label: '收件箱',
    shortcut: 'Alt+1',
    subtitle: '暂存尚未分配项目的想法与待办，稍后集中整理',
    emptyTitle: '收件箱已清空',
    emptyDescription: '使用上方快速收集栏记录新事项，或稍后通过 CRUD 接入直接回车录入本地 SQLite。',
    countKey: 'inboxCount',
  },
  {
    id: 'projects',
    label: '项目',
    shortcut: 'Alt+2',
    subtitle: '按文件夹组织的多步骤成果，项目截止与旗标自动向下继承',
    emptyTitle: '暂无进行中的项目',
    emptyDescription: '下一步接入项目与文件夹管理后，可在此维护备注、推迟日期、截止日期与旗标。',
    countKey: 'projectsCount',
  },
  {
    id: 'tags',
    label: '标签',
    shortcut: 'Alt+3',
    subtitle: '按场景、人物或精力横向筛选任务，单个任务可挂多个标签',
    emptyTitle: '暂无活跃标签',
    emptyDescription: '标签软删除后支持重建同名活跃标签，并保留关联墓碑防止导入合并复活。',
    countKey: 'tagsCount',
  },
  {
    id: 'flagged',
    label: '旗标',
    shortcut: 'Alt+4',
    subtitle: '集中查看自身带旗标或继承自所属项目的重点行动',
    emptyTitle: '暂无旗标任务',
    emptyDescription: '为任务或所属项目添加旗标后，未完成事项会自动汇总到此视图。',
    countKey: 'flaggedCount',
  },
] as const;
