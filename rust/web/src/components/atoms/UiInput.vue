<script setup lang="ts">
const model = defineModel<string>({ required: true })
defineProps<{ type?: string; placeholder?: string; label: string }>()
</script>

<template>
  <label class="flex flex-col gap-1 text-sm text-slate-600">
    {{ label }}
    <input
      v-model="model"
      :type="type ?? 'text'"
      :placeholder="placeholder"
      class="rounded-lg border border-slate-300 px-3 py-1.5 text-slate-900 outline-none focus:border-slate-500"
    />
  </label>
</template>
