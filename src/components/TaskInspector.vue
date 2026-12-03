<script setup lang="ts">
import type { HealthState } from '../types/fovea';

defineProps<{
  health: HealthState | null;
}>();

const v01Rules = [
  {
    title: '推迟日期（defer_at）',
    detail: '本地浮动时间，仅设日期默认补全为 00:00；v0.1 仅录入与保存，到期前自动隐藏留至 v0.2。',
  },
  {
    title: '截止日期（due_at）',
    detail: '本地浮动时间，仅设日期默认补全为 23:59；未终结任务支持即将到期与逾期高亮。',
  },
  {
    title: '项目属性向下继承',
    detail: '项目的截止日期（取较早者）与旗标（逻辑或）自动向下传导至所属任务，界面区分自身与继承旗标。',
  },
  {
    title: '轻量化托盘待机',
    detail: '关闭主窗口直接销毁 WebView2 释放内存，仅保留纯 Rust 后台与 SQLite WAL；点击托盘图标按需重建主窗。',
  },
] as const;
</script>

<template>
  <aside class="pane inspector" aria-label="任务检查器" tabindex="0">
    <header class="inspector-header">
      <h2>检查器</h2>
      <span class="inspector-badge mono">v0.1</span>
    </header>

    <div class="inspector-body">
      <section class="inspector-empty" aria-label="当前选中状态">
        <p class="inspector-empty-title">未选中条目</p>
        <p class="inspector-empty-desc">
          在中间列表选中任务或项目后，可在此编辑标题、备注、归属项目、标签、推迟/截止日期、旗标与预计时长。
        </p>
      </section>

      <section class="inspector-section" aria-labelledby="rules-heading">
        <h3 id="rules-heading">v0.1 核心规则说明</h3>
        <ul class="rule-list" role="list">
          <li v-for="rule in v01Rules" :key="rule.title" class="rule-item">
            <p class="rule-title">{{ rule.title }}</p>
            <p class="rule-desc">{{ rule.detail }}</p>
          </li>
        </ul>
      </section>

      <section v-if="health" class="inspector-section" aria-labelledby="runtime-heading">
        <h3 id="runtime-heading">运行诊断</h3>
        <dl class="diag-list">
          <div class="diag-row">
            <dt>运行模式</dt>
            <dd>{{ health.mode === 'tauri' ? 'Tauri 2 桌面端' : '浏览器预览' }}</dd>
          </div>
          <div class="diag-row">
            <dt>存储引擎</dt>
            <dd class="mono">SQLite {{ health.data.journalMode.toUpperCase() }}</dd>
          </div>
          <div class="diag-row">
            <dt>Schema</dt>
            <dd class="mono">v{{ health.data.schemaVersion }}</dd>
          </div>
        </dl>
      </section>
    </div>
  </aside>
</template>
