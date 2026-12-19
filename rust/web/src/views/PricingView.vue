<script setup lang="ts">
import { onMounted, reactive, ref } from 'vue'
import { api, send, type Pricing } from '../api'
import UiButton from '../components/atoms/UiButton.vue'
import UiInput from '../components/atoms/UiInput.vue'
import InlineAlert from '../components/molecules/InlineAlert.vue'

type Model = Pricing['models'][number]
const data = ref<Pricing>()
const error = ref('')
const saving = ref(false)
const synced = ref('')
const form = reactive({ provider: '', model: '', input: '0', output: '0', cache_read: '0', cache_write: '0', expression: '' })

async function load() {
  try {
    data.value = await api<Pricing>('/pricing/models')
  } catch (e) {
    error.value = (e as Error).message
  }
}

function edit(m: Model) {
  Object.assign(form, {
    provider: m.provider, model: m.model, expression: m.expression ?? '',
    input: String(m.base_prices.input), output: String(m.base_prices.output),
    cache_read: String(m.base_prices.cache_read), cache_write: String(m.base_prices.cache_write),
  })
}

// Prices are sent as JSON numbers; the server rejects more than six decimals.
async function run(change: () => Promise<Pricing>) {
  saving.value = true
  error.value = ''
  try {
    data.value = await change()
  } catch (e) {
    error.value = (e as Error).message
    await load()
  } finally {
    saving.value = false
  }
}

const save = () =>
  run(() =>
    send<Pricing>('PUT', '/pricing/models', {
      revision: data.value?.revision ?? 0,
      provider: form.provider,
      model: form.model,
      expression: form.expression,
      base_prices: { input: Number(form.input), output: Number(form.output), cache_read: Number(form.cache_read), cache_write: Number(form.cache_write) },
    }),
  )

const remove = (m: Model) =>
  run(() => send<Pricing>('DELETE', `/pricing/models?revision=${data.value?.revision ?? 0}&provider=${encodeURIComponent(m.provider)}&model=${encodeURIComponent(m.model)}`))

// Matched models are replaced by the BaseLLM expression; unmatched ones keep their prices.
const sync = () =>
  run(async () => {
    type Sync = { matched: number; configured_models: number; unmatched: { model: string }[] }
    const r = await send<Pricing & { sync: Sync }>('POST', '/pricing/models/sync', { revision: data.value?.revision ?? 0 })
    const missing = r.sync.unmatched.map((u) => u.model).join('、')
    synced.value = `已从 BaseLLM 同步 ${r.sync.matched} / ${r.sync.configured_models} 个模型` + (missing ? `；未匹配：${missing}` : '')
    return r
  })

onMounted(load)
</script>

<template>
  <div class="flex flex-col gap-5">
    <h1 class="page-title">价格 <span v-if="data" class="text-sm font-normal text-slate-400">版本 {{ data.revision }}</span></h1>
    <InlineAlert :message="error" />
    <form class="card grid grid-cols-2 gap-3 md:grid-cols-4" @submit.prevent="save">
      <UiInput v-model="form.provider" label="提供商" />
      <UiInput v-model="form.model" label="模型" />
      <UiInput v-model="form.input" label="输入" />
      <UiInput v-model="form.output" label="输出" />
      <UiInput v-model="form.cache_read" label="缓存读" />
      <UiInput v-model="form.cache_write" label="缓存写" />
      <div class="col-span-2"><UiInput v-model="form.expression" label="表达式（可选）" placeholder='len > 200000 ? tier("long", p*2.5 + c*15) : p*1.25 + c*10' /></div>
      <div class="col-span-2 flex items-end gap-2 md:col-span-4">
        <UiButton type="submit" :loading="saving">保存</UiButton>
        <UiButton variant="ghost" :loading="saving" @click="sync">从 BaseLLM 同步</UiButton>
      </div>
    </form>
    <p v-if="synced" class="text-xs text-slate-500">{{ synced }}</p>
    <section v-if="data" class="card overflow-x-auto">
      <p class="mb-2 text-xs text-slate-400">单位：美元 / 百万 Tokens</p>
      <table class="data-table">
        <thead>
          <tr><th>提供商</th><th>模型</th><th>输入</th><th>输出</th><th>缓存读</th><th>缓存写</th><th>表达式</th><th></th></tr>
        </thead>
        <tbody>
          <tr v-for="m in data.models" :key="`${m.provider}/${m.model}`">
            <td>{{ m.provider }}</td>
            <td>{{ m.model }}</td>
            <td>{{ m.base_prices.input }}</td>
            <td>{{ m.base_prices.output }}</td>
            <td>{{ m.base_prices.cache_read }}</td>
            <td>{{ m.base_prices.cache_write }}</td>
            <td class="max-w-xs truncate font-mono text-xs" :title="m.expression">{{ m.expression ?? '—' }}</td>
            <td class="whitespace-nowrap">
              <UiButton variant="ghost" @click="edit(m)">编辑</UiButton>
              <UiButton variant="ghost" :loading="saving" @click="remove(m)">删除</UiButton>
            </td>
          </tr>
          <tr v-if="!data.models.length"><td colspan="8" class="text-center text-slate-400">暂无价格</td></tr>
        </tbody>
      </table>
    </section>
  </div>
</template>
