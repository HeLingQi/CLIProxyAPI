<script setup lang="ts">
defineProps<{ message: string }>()
</script>

<template>
  <div v-if="message" role="alert" class="rounded-lg border border-rose-200 bg-rose-50 px-3 py-2 text-sm text-rose-700">
    {{ message }}
  </div>
</template>
