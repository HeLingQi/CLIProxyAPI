<script setup lang="ts">
import { useRouter } from 'vue-router'
import UiButton from './components/atoms/UiButton.vue'
import { useSession } from './stores/session'

const session = useSession()
const router = useRouter()
const links = [
  { to: '/usage', label: '用量' },
  { to: '/events', label: '请求记录' },
  { to: '/pricing', label: '价格' },
]
async function logout() {
  session.clear()
  await router.push('/login')
}
</script>

<template>
  <header v-if="session.key" class="border-b border-slate-200 bg-white">
    <nav class="mx-auto flex max-w-6xl items-center gap-6 px-4 py-3">
      <span class="font-semibold">CLIProxy</span>
      <RouterLink
        v-for="link in links"
        :key="link.to"
        :to="link.to"
        class="text-sm text-slate-500 hover:text-slate-900"
        active-class="!text-slate-900 font-medium"
      >
        {{ link.label }}
      </RouterLink>
      <UiButton class="ml-auto" variant="ghost" @click="logout">退出</UiButton>
    </nav>
  </header>
  <main class="mx-auto max-w-6xl px-4 py-6">
    <RouterView />
  </main>
</template>
