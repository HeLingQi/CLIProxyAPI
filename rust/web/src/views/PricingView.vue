<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api, type Pricing } from '../api'
import InlineAlert from '../components/molecules/InlineAlert.vue'

const data = ref<Pricing>()
const error = ref('')
onMounted(async () => {
  try {
    data.value = await api<Pricing>('/pricing/models')
  } catch (e) {
    error.value = (e as Error).message
  }
})
</script>

<template>
  <div class="flex flex-col gap-5">
    <h1 class="page-title">价格 <span v-if="data" class="text-sm font-normal text-slate-400">版本 {{ data.revision }}</span></h1>
    <InlineAlert :message="error" />
    <section v-if="data" class="card overflow-x-auto">
      <p class="mb-2 text-xs text-slate-400">单位：美元 / 百万 Tokens</p>
      <table class="data-table">
        <thead>
          <tr><th>提供商</th><th>模型</th><th>输入</th><th>输出</th><th>缓存读</th><th>缓存写</th><th>来源</th></tr>
        </thead>
        <tbody>
          <tr v-for="m in data.models" :key="`${m.provider}/${m.model}`">
            <td>{{ m.provider }}</td>
            <td>{{ m.model }}</td>
            <td>{{ m.base_prices.input }}</td>
            <td>{{ m.base_prices.output }}</td>
            <td>{{ m.base_prices.cache_read }}</td>
            <td>{{ m.base_prices.cache_write }}</td>
            <td>{{ m.source ?? '—' }}</td>
          </tr>
          <tr v-if="!data.models.length"><td colspan="7" class="text-center text-slate-400">暂无价格</td></tr>
        </tbody>
      </table>
    </section>
  </div>
</template>
