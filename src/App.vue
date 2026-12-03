<script setup lang="ts">
import { onBeforeUnmount, onMounted, ref } from 'vue';
import { fetchAppHealth, fetchWorkspaceCounts } from './api/client';
import AppSidebar from './components/AppSidebar.vue';
import TaskInspector from './components/TaskInspector.vue';
import TaskStage from './components/TaskStage.vue';
import {
  BUILT_IN_VIEWS,
  type BuiltInView,
  type HealthState,
  type WorkspaceCounts,
} from './types/fovea';

const activeView = ref<BuiltInView>('inbox');
const loading = ref(true);
const health = ref<HealthState | null>(null);
const counts = ref<WorkspaceCounts>({
  inboxCount: 0,
  projectsCount: 0,
  tagsCount: 0,
  flaggedCount: 0,
  schemaVersion: 1,
});
const countsError = ref<string | undefined>(undefined);
let refreshSeq = 0;

async function refreshWorkspace(): Promise<void> {
  const seq = ++refreshSeq;
  loading.value = true;
  try {
    const [healthState, countsState] = await Promise.all([
      fetchAppHealth(),
      fetchWorkspaceCounts(),
    ]);
    if (seq !== refreshSeq) return;
    health.value = healthState;
    counts.value = countsState.data;
    countsError.value = countsState.error;
  } finally {
    if (seq === refreshSeq) {
      loading.value = false;
    }
  }
}

function handleGlobalKeydown(event: KeyboardEvent): void {
  if (!event.altKey || event.ctrlKey || event.metaKey) return;

  const indexMap: Record<string, number> = {
    '1': 0,
    '2': 1,
    '3': 2,
    '4': 3,
  };
  if (event.key in indexMap) {
    event.preventDefault();
    activeView.value = BUILT_IN_VIEWS[indexMap[event.key]].id;
    return;
  }

  if (event.key.toLowerCase() === 'r') {
    event.preventDefault();
    void refreshWorkspace();
  }
}

onMounted(() => {
  window.addEventListener('keydown', handleGlobalKeydown);
  void refreshWorkspace();
});

onBeforeUnmount(() => {
  refreshSeq += 1;
  window.removeEventListener('keydown', handleGlobalKeydown);
});
</script>

<template>
  <div class="desktop-shell">
    <AppSidebar
      :active-view="activeView"
      :counts="counts"
      :health="health"
      :loading="loading"
      @select="activeView = $event"
    />
    <TaskStage
      :active-view="activeView"
      :counts="counts"
      :loading="loading"
      :error-message="countsError"
      @refresh="refreshWorkspace"
    />
    <TaskInspector :health="health" />
  </div>
</template>
