<script setup lang="ts">
import { computed, ref } from 'vue';
import { BUILT_IN_VIEWS, type BuiltInView, type WorkspaceCounts } from '../types/fovea';

const props = defineProps<{
  activeView: BuiltInView;
  counts: WorkspaceCounts;
  loading: boolean;
  errorMessage?: string;
}>();

const emit = defineEmits<{
  refresh: [];
}>();

const draftTitle = ref('');
const captureNotice = ref('');

const currentMeta = computed(
  () => BUILT_IN_VIEWS.find((view) => view.id === props.activeView) ?? BUILT_IN_VIEWS[0],
);

const currentCount = computed(() => props.counts[currentMeta.value.countKey]);

function handleQuickCaptureSubmit(): void {
  const trimmed = draftTitle.value.trim();
  if (!trimmed) {
    captureNotice.value = '快速收集输入框已就位（F-01 预留），下一阶段接入任务 CRUD 后回车将直接写入收件箱。';
    return;
  }
  captureNotice.value = `已预留快速收集入口：“${trimmed}” 将在下一阶段接入 SQLite 持久化写入。`;
  draftTitle.value = '';
}
</script>

<template>
  <main class="pane stage" aria-label="任务舞台" tabindex="-1">
    <header class="stage-header">
      <div class="stage-title-group">
        <div class="stage-title-row">
          <h1>{{ currentMeta.label }}</h1>
          <span class="stage-count mono">{{ currentCount }}</span>
        </div>
        <p class="stage-subtitle">{{ currentMeta.subtitle }}</p>
      </div>
      <div class="stage-actions">
        <button
          type="button"
          class="toolbar-btn"
          :disabled="loading"
          title="重新同步工作区计数与数据库状态 (Alt+R)"
          @click="emit('refresh')"
        >
          {{ loading ? '刷新中…' : '刷新' }}
        </button>
      </div>
    </header>

    <section class="quick-capture" aria-label="快速收集入口占位">
      <form class="capture-form" @submit.prevent="handleQuickCaptureSubmit">
        <span class="capture-plus" aria-hidden="true">+</span>
        <input
          v-model="draftTitle"
          type="text"
          class="capture-input"
          placeholder="快速收集到收件箱…（回车预览占位，即将接入 CRUD）"
          aria-label="快速收集任务标题"
          autocomplete="off"
        />
        <span class="capture-tag mono">F-01 预留</span>
      </form>
      <p v-if="captureNotice" class="capture-notice" role="status">{{ captureNotice }}</p>
    </section>

    <section v-if="errorMessage" class="stage-alert" role="alert">
      <strong>数据读取异常：</strong>{{ errorMessage }}
    </section>

    <section class="stage-content" aria-label="任务列表区域">
      <div class="empty-state">
        <div class="empty-icon" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5">
            <circle cx="12" cy="12" r="8" />
            <circle cx="12" cy="12" r="2.5" fill="currentColor" stroke="none" />
          </svg>
        </div>
        <h2>{{ currentMeta.emptyTitle }}</h2>
        <p>{{ currentMeta.emptyDescription }}</p>
        <p class="empty-hint mono">
          快捷键：Alt+1~4 切换内置视图 · Alt+R 刷新计数
        </p>
      </div>
    </section>
  </main>
</template>
