<script setup lang="ts">
defineProps<{ tone: 'ok' | 'error' }>()
</script>

<template>
  <span
    class="rounded px-1.5 py-0.5 text-xs font-medium"
    :class="tone === 'ok' ? 'bg-emerald-50 text-emerald-700' : 'bg-rose-50 text-rose-700'"
  >
    <slot />
  </span>
</template>
