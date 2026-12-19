<script setup lang="ts">
import { computed, onMounted, ref } from 'vue'
import { api, number, usd, type Summary } from '../api'
import UiButton from '../components/atoms/UiButton.vue'
import DateRange from '../components/molecules/DateRange.vue'
import InlineAlert from '../components/molecules/InlineAlert.vue'
import StatCard from '../components/molecules/StatCard.vue'

const day = (offset: number) => new Date(Date.now() - offset * 86_400_000).toISOString().slice(0, 10)
const from = ref(day(6))
const to = ref(day(0))
const data = ref<Summary>()
const error = ref('')
const loading = ref(false)

const successRate = computed(() => {
  const t = data.value?.totals
  return t && t.requests ? `${((t.success / t.requests) * 100).toFixed(1)}%` : '—'
})

async function load() {
  loading.value = true
  error.value = ''
  try {
    data.value = await api<Summary>(`/usage/summary?from=${from.value}&to=${to.value}`)
  } catch (e) {
    error.value = (e as Error).message
  } finally {
    loading.value = false
  }
}
onMounted(load)
</script>

<template>
  <div class="flex flex-col gap-5">
    <div class="flex flex-wrap items-end justify-between gap-3">
      <h1 class="page-title">用量</h1>
      <DateRange v-model:from="from" v-model:to="to">
        <UiButton :loading="loading" @click="load">查询</UiButton>
      </DateRange>
    </div>
    <InlineAlert :message="error" />
    <template v-if="data">
      <div class="grid grid-cols-2 gap-3 md:grid-cols-4">
        <StatCard label="请求" :value="number(data.totals.requests)" :hint="`失败 ${number(data.totals.failed)}`" />
        <StatCard label="成功率" :value="successRate" />
        <StatCard label="Tokens" :value="number(data.totals.total_tokens)" />
        <StatCard label="费用" :value="usd(data.totals.effective_cost_usd_micros)" />
      </div>
      <section class="card overflow-x-auto">
        <h2 class="mb-2 font-medium">每日</h2>
        <table class="data-table">
          <thead>
            <tr><th>日期</th><th>请求</th><th>失败</th><th>输入</th><th>输出</th><th>Tokens</th><th>费用</th></tr>
          </thead>
          <tbody>
            <tr v-for="d in data.days" :key="d.date">
              <td>{{ d.date }}</td>
              <td>{{ number(d.requests) }}</td>
              <td>{{ number(d.failed) }}</td>
              <td>{{ number(d.input_tokens) }}</td>
              <td>{{ number(d.output_tokens) }}</td>
              <td>{{ number(d.total_tokens) }}</td>
              <td>{{ usd(d.effective_cost_usd_micros) }}</td>
            </tr>
          </tbody>
        </table>
      </section>
      <section v-if="data.api_keys?.length" class="card overflow-x-auto">
        <h2 class="mb-2 font-medium">按 API Key</h2>
        <table class="data-table">
          <thead>
            <tr><th>Key</th><th>请求</th><th>Tokens</th><th>费用</th></tr>
          </thead>
          <tbody>
            <tr v-for="k in data.api_keys" :key="k.api_key_fingerprint">
              <td class="font-mono">{{ k.api_key_masked || k.api_key_fingerprint }}</td>
              <td>{{ number(k.requests) }}</td>
              <td>{{ number(k.total_tokens) }}</td>
              <td>{{ usd(k.effective_cost_usd_micros) }}</td>
            </tr>
          </tbody>
        </table>
      </section>
    </template>
  </div>
</template>
