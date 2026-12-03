<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import { fetchAppHealth, type HealthViewModel } from './lib/health';

const loading = ref(true);
const health = ref<HealthViewModel | null>(null);

const layers = [
  { name: '界面层', tech: 'Vue 3 + TypeScript', note: '展示与交互，轻量化 WebView' },
  { name: '外壳与命令层', tech: 'Tauri 2 (src-tauri)', note: '薄桥转发与桌面系统能力' },
  { name: '领域层', tech: 'fovea-core::domain', note: '纯 Rust GTD 规则，零外壳依赖' },
  { name: '数据层', tech: 'fovea-core::storage', note: '本地 SQLite (WAL) 与离线备份' },
] as const;

const statusLabel = computed(() => {
  if (loading.value) return '检测中';
  if (!health.value) return '未就绪';
  if (health.value.status === 'ok') return '运行正常';
  if (health.value.status === 'degraded') return '浏览器降级';
  return '检测异常';
});

const statusTone = computed(() => {
  if (loading.value || !health.value) return 'neutral';
  if (health.value.status === 'ok') return 'ok';
  if (health.value.status === 'degraded') return 'warn';
  return 'error';
});

async function refreshHealth(): Promise<void> {
  loading.value = true;
  health.value = await fetchAppHealth();
  loading.value = false;
}

onMounted(() => {
  void refreshHealth();
});
</script>

<template>
  <main class="page">
    <section class="shell">
      <header class="hero">
        <div class="brand">
          <svg class="brand-mark" viewBox="0 0 64 64" aria-hidden="true">
            <rect x="4" y="4" width="56" height="56" rx="14" fill="#1e293b" />
            <circle cx="32" cy="32" r="14" fill="none" stroke="#38bdf8" stroke-width="4.5" />
            <circle cx="32" cy="32" r="5.5" fill="#f8fafc" />
          </svg>
          <div>
            <h1>Fovea</h1>
            <p class="subtitle">开源、本地优先、轻量的 GTD 任务管理软件</p>
          </div>
        </div>
        <span class="badge" :data-tone="statusTone">{{ statusLabel }}</span>
      </header>

      <section class="card" aria-labelledby="health-heading">
        <div class="card-header">
          <h2 id="health-heading">系统健康状态</h2>
          <button
            type="button"
            class="refresh-btn"
            :disabled="loading"
            @click="refreshHealth"
          >
            {{ loading ? '检测中…' : '重新检测' }}
          </button>
        </div>

        <dl class="metrics">
          <div class="metric">
            <dt>运行环境</dt>
            <dd>{{ health ? (health.mode === 'tauri' ? 'Tauri 2 桌面端' : '普通浏览器') : '—' }}</dd>
          </div>
          <div class="metric">
            <dt>核心模块</dt>
            <dd class="mono">{{ health?.coreName ?? '—' }}</dd>
          </div>
          <div class="metric">
            <dt>核心版本</dt>
            <dd class="mono">{{ health?.coreVersion ?? '—' }}</dd>
          </div>
          <div class="metric">
            <dt>外壳版本</dt>
            <dd class="mono">{{ health?.shellVersion ?? '—' }}</dd>
          </div>
        </dl>

        <p class="detail">
          {{ loading ? '正在检测核心服务连接状态…' : health?.detail }}
        </p>
      </section>

      <section class="card" aria-labelledby="arch-heading">
        <h2 id="arch-heading">四层单向依赖架构</h2>
        <ol class="layers">
          <li v-for="(layer, index) in layers" :key="layer.name" class="layer-item">
            <span class="layer-index">{{ index + 1 }}</span>
            <div class="layer-body">
              <div class="layer-title">
                <strong>{{ layer.name }}</strong>
                <span class="mono layer-tech">{{ layer.tech }}</span>
              </div>
              <p class="layer-note">{{ layer.note }}</p>
            </div>
          </li>
        </ol>
      </section>
    </section>
  </main>
</template>
