<script setup lang="ts">
import { computed, type ComponentPublicInstance } from 'vue';
import {
  BUILT_IN_VIEWS,
  type BuiltInView,
  type HealthState,
  type WorkspaceCounts,
} from '../types/fovea';

const props = defineProps<{
  activeView: BuiltInView;
  counts: WorkspaceCounts;
  health: HealthState | null;
  loading: boolean;
}>();

const emit = defineEmits<{
  select: [view: BuiltInView];
}>();

const navButtons: Array<HTMLButtonElement | null> = [];

function setNavButtonRef(el: Element | ComponentPublicInstance | null, index: number): void {
  navButtons[index] = el instanceof HTMLButtonElement ? el : null;
}

const statusTone = computed<'ok' | 'warn' | 'error' | 'neutral'>(() => {
  if (props.loading || !props.health) return 'neutral';
  if (props.health.mode === 'tauri' && props.health.connected) return 'ok';
  if (props.health.mode === 'browser') return 'warn';
  return 'error';
});

const engineModeLabel = computed(() => {
  if (!props.health) return '连接中';
  return props.health.mode === 'tauri' ? '本地核心' : 'Mock 降级';
});

const engineSubtitle = computed(() => {
  if (props.loading || !props.health) return '正在连接存储引擎…';
  const { journalMode, schemaVersion } = props.health.data;
  if (props.health.mode === 'tauri' && props.health.connected) {
    return `SQLite ${journalMode.toUpperCase()} · Schema v${schemaVersion}`;
  }
  if (props.health.mode === 'browser') {
    return `浏览器预览 · Schema v${schemaVersion}`;
  }
  return '核心连接异常';
});

function handleNavKeydown(event: KeyboardEvent, index: number): void {
  let targetIndex: number | null = null;

  if (event.key === 'ArrowDown') {
    targetIndex = (index + 1) % BUILT_IN_VIEWS.length;
  } else if (event.key === 'ArrowUp') {
    targetIndex = (index - 1 + BUILT_IN_VIEWS.length) % BUILT_IN_VIEWS.length;
  } else if (event.key === 'Home') {
    targetIndex = 0;
  } else if (event.key === 'End') {
    targetIndex = BUILT_IN_VIEWS.length - 1;
  }

  if (targetIndex === null) return;

  event.preventDefault();
  const target = BUILT_IN_VIEWS[targetIndex];
  emit('select', target.id);
  navButtons[targetIndex]?.focus();
}
</script>

<template>
  <aside class="pane sidebar" aria-label="视图导航">
    <div class="sidebar-header">
      <div class="brand">
        <svg class="brand-mark" viewBox="0 0 64 64" aria-hidden="true">
          <rect x="4" y="4" width="56" height="56" rx="14" fill="#1e293b" />
          <circle cx="32" cy="32" r="14" fill="none" stroke="#38bdf8" stroke-width="5" />
          <circle cx="32" cy="32" r="5.5" fill="#f8fafc" />
        </svg>
        <div class="brand-text">
          <span class="brand-name">Fovea</span>
          <span class="brand-ver mono">v{{ health?.data.shellVersion === '浏览器预览' ? '0.1.0' : (health?.data.coreVersion ?? '0.1.0') }}</span>
        </div>
      </div>
    </div>

    <nav class="nav-section" aria-label="内置视图">
      <p class="nav-heading">内置视图</p>
      <ul class="nav-list" role="list">
        <li v-for="(item, idx) in BUILT_IN_VIEWS" :key="item.id">
          <button
            :ref="(el) => setNavButtonRef(el, idx)"
            type="button"
            class="nav-item"
            :class="{ active: activeView === item.id }"
            :aria-current="activeView === item.id ? 'page' : undefined"
            :title="`${item.label} (${item.shortcut})`"
            @click="emit('select', item.id)"
            @keydown="handleNavKeydown($event, idx)"
          >
            <span class="nav-left">
              <svg
                v-if="item.id === 'inbox'"
                class="nav-icon"
                viewBox="0 0 20 20"
                fill="none"
                stroke="currentColor"
                stroke-width="1.6"
                aria-hidden="true"
              >
                <path
                  d="M3.5 11.5h3.4l1.3 2h3.6l1.3-2h3.4M4.8 4.5h10.4l1.3 7v3.5a1 1 0 0 1-1 1H4.5a1 1 0 0 1-1-1v-3.5l1.3-7Z"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                />
              </svg>
              <svg
                v-else-if="item.id === 'projects'"
                class="nav-icon"
                viewBox="0 0 20 20"
                fill="none"
                stroke="currentColor"
                stroke-width="1.6"
                aria-hidden="true"
              >
                <path
                  d="M3.5 5.5a1 1 0 0 1 1-1h4l1.5 1.8h5.5a1 1 0 0 1 1 1v7.2a1 1 0 0 1-1 1h-11a1 1 0 0 1-1-1V5.5Z"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                />
              </svg>
              <svg
                v-else-if="item.id === 'tags'"
                class="nav-icon"
                viewBox="0 0 20 20"
                fill="none"
                stroke="currentColor"
                stroke-width="1.6"
                aria-hidden="true"
              >
                <path
                  d="M4 9.6V4.8A.8.8 0 0 1 4.8 4h4.8l6.2 6.2a1.1 1.1 0 0 1 0 1.6l-4 4a1.1 1.1 0 0 1-1.6 0L4 9.6Z"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                />
                <circle cx="7.4" cy="7.4" r="1" fill="currentColor" stroke="none" />
              </svg>
              <svg
                v-else
                class="nav-icon"
                viewBox="0 0 20 20"
                fill="none"
                stroke="currentColor"
                stroke-width="1.6"
                aria-hidden="true"
              >
                <path
                  d="M5 16.5V4.2m0 0h9.2l-1.8 3.2 1.8 3.2H5"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                />
              </svg>
              <span class="nav-label">{{ item.label }}</span>
            </span>
            <span class="count-pill mono" :aria-label="`${item.label}计数 ${counts[item.countKey]}`">
              {{ counts[item.countKey] }}
            </span>
          </button>
        </li>
      </ul>
    </nav>

    <footer class="sidebar-footer" aria-label="引擎连接状态">
      <div class="engine-badge" :title="health?.detail">
        <span class="status-dot" :data-tone="statusTone" aria-hidden="true" />
        <div class="engine-meta">
          <div class="engine-title">
            <span class="mono">{{ health?.data.coreName ?? 'fovea-core' }}</span>
            <span class="engine-mode">
              {{ engineModeLabel }}
            </span>
          </div>
          <p class="engine-sub mono">{{ engineSubtitle }}</p>
        </div>
      </div>
    </footer>
  </aside>
</template>
