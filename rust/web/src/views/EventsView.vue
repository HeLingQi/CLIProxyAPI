<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api, number, usd, type EventsPage, type UsageEvent } from '../api'
import UiBadge from '../components/atoms/UiBadge.vue'
import UiButton from '../components/atoms/UiButton.vue'
import InlineAlert from '../components/molecules/InlineAlert.vue'

const items = ref<UsageEvent[]>([])
const next = ref<number>()
const error = ref('')
const loading = ref(false)

async function load(before?: number) {
  loading.value = true
  error.value = ''
  try {
    const page = await api<EventsPage>(`/usage/events?limit=50${before ? `&before=${before}` : ''}`)
    items.value = before ? [...items.value, ...page.items] : page.items
    next.value = page.next_before
  } catch (e) {
    error.value = (e as Error).message
  } finally {
    loading.value = false
  }
}
onMounted(() => load())
</script>

<template>
  <div class="flex flex-col gap-5">
    <h1 class="page-title">请求记录</h1>
    <InlineAlert :message="error" />
    <section class="card overflow-x-auto">
      <table class="data-table">
        <thead>
          <tr><th>#</th><th>时间</th><th>模型</th><th>Key</th><th>状态</th><th>Tokens</th><th>延迟</th><th>费用</th></tr>
        </thead>
        <tbody>
          <tr v-for="e in items" :key="e.sequence">
            <td>{{ e.sequence }}</td>
            <td>{{ new Date(e.timestamp).toLocaleString('zh-CN') }}</td>
            <td>{{ e.provider }} / {{ e.model }}</td>
            <td class="font-mono">{{ e.api_key_masked ?? '—' }}</td>
            <td>
              <UiBadge :tone="e.failed ? 'error' : 'ok'">{{ e.failed ? (e.failure_status_code ?? '失败') : '成功' }}</UiBadge>
            </td>
            <td>{{ number(e.total_tokens) }}</td>
            <td>{{ number(e.latency_ms) }} ms</td>
            <td>{{ usd(e.effective_cost_usd_micros) }}</td>
          </tr>
          <tr v-if="!items.length && !loading"><td colspan="8" class="text-center text-slate-400">暂无记录</td></tr>
        </tbody>
      </table>
      <UiButton v-if="next" class="mt-3" variant="ghost" :loading="loading" @click="load(next)">加载更多</UiButton>
    </section>
  </div>
</template>
