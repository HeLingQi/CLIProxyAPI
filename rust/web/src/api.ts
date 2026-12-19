import router from './router'
import { useSession } from './stores/session'

export type Counters = {
  requests: number
  success: number
  failed: number
  input_tokens: number
  output_tokens: number
  reasoning_tokens: number
  cache_read_tokens: number
  cache_write_tokens: number
  total_tokens: number
  reported_cost_usd_micros: number
  estimated_cost_usd_micros: number
  effective_cost_usd_micros: number
  latency_total_ms: number
  ttft_total_ms: number
}
export type Summary = {
  from: string
  to: string
  totals: Counters
  days: (Counters & { date: string })[]
  api_keys?: (Counters & { api_key_fingerprint: string; api_key_masked: string })[]
}
export type UsageEvent = {
  sequence: number
  timestamp: string
  provider: string
  model: string
  api_key_masked?: string
  failed: boolean
  failure_status_code?: number
  latency_ms: number
  total_tokens: number
  effective_cost_usd_micros: number
}
export type EventsPage = { items: UsageEvent[]; next_before?: number }
export type Pricing = {
  revision: number
  models: { provider: string; model: string; base_prices: Record<'input' | 'output' | 'cache_read' | 'cache_write', number>; source?: string }[]
}

export async function api<T>(path: string, key = useSession().key): Promise<T> {
  const res = await fetch(`/v8/management/observability${path}`, {
    headers: { Authorization: `Bearer ${key}` },
    cache: 'no-store',
  })
  const body = await res.json().catch(() => ({}))
  if (res.status === 401 && key === useSession().key) {
    useSession().clear()
    await router.push('/login')
  }
  if (!res.ok) throw new Error(body.error ?? `HTTP ${res.status}`)
  return body as T
}

export const number = (n: number) => n.toLocaleString('zh-CN')
export const usd = (micros: number) => `$${(micros / 1e6).toFixed(6)}`
