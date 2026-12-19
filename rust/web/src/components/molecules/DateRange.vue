<script setup lang="ts">
import UiInput from '../atoms/UiInput.vue'

const from = defineModel<string>('from', { required: true })
const to = defineModel<string>('to', { required: true })
</script>

<template>
  <div class="flex items-end gap-3">
    <UiInput v-model="from" type="date" label="开始（UTC）" />
    <UiInput v-model="to" type="date" label="结束（UTC）" />
    <slot />
  </div>
</template>
