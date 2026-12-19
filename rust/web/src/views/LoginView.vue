<script setup lang="ts">
import { ref } from 'vue'
import { useRouter } from 'vue-router'
import { api } from '../api'
import UiButton from '../components/atoms/UiButton.vue'
import UiInput from '../components/atoms/UiInput.vue'
import InlineAlert from '../components/molecules/InlineAlert.vue'
import { useSession } from '../stores/session'

const key = ref('')
const error = ref('')
const loading = ref(false)
const router = useRouter()

async function submit() {
  loading.value = true
  error.value = ''
  try {
    await api('/pricing/models', key.value)
    useSession().save(key.value)
    await router.push('/usage')
  } catch (e) {
    error.value = (e as Error).message
  } finally {
    loading.value = false
  }
}
</script>

<template>
  <form class="card mx-auto mt-24 flex max-w-sm flex-col gap-4" @submit.prevent="submit">
    <h1 class="page-title">管理登录</h1>
    <UiInput v-model="key" type="password" label="管理密钥" />
    <InlineAlert :message="error" />
    <UiButton type="submit" :loading="loading">登录</UiButton>
  </form>
</template>
