import { defineStore } from 'pinia'
import { ref } from 'vue'

// Session storage: the key is dropped when the tab closes.
const storageKey = 'cpa-management-key'

export const useSession = defineStore('session', () => {
  const key = ref(sessionStorage.getItem(storageKey) ?? '')
  function save(value: string) {
    key.value = value
    sessionStorage.setItem(storageKey, value)
  }
  function clear() {
    key.value = ''
    sessionStorage.removeItem(storageKey)
  }
  return { key, save, clear }
})
