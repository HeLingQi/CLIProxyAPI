<script setup lang="ts">
withDefaults(defineProps<{ variant?: 'primary' | 'ghost'; loading?: boolean; type?: 'button' | 'submit' }>(), {
  variant: 'primary',
  loading: false,
  type: 'button',
})
</script>

<template>
  <button
    :type="type"
    :disabled="loading"
    class="rounded-lg px-3 py-1.5 text-sm font-medium transition disabled:cursor-wait disabled:opacity-60"
    :class="variant === 'primary' ? 'bg-slate-900 text-white hover:bg-slate-700' : 'text-slate-600 hover:bg-slate-100'"
  >
    <slot />
  </button>
</template>
