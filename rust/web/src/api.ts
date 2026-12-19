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
  models: { provider: string; model: string; base_prices: Record<'input' | 'output' | 'cache_read' | 'cache_write', number>; expression?: string; source?: string }[]
}

export async function api<T>(path: string, key = useSession().key, init: RequestInit = {}): Promise<T> {
  const res = await fetch(`/v8/management/observability${path}`, {
    ...init,
    headers: { Authorization: `Bearer ${key}`, 'Content-Type': 'application/json' },
    cache: 'no-store',
  })
  const body = await res.json().catch(() => ({}))
  if (res.status === 401 && key === useSession().key) {
    useSession().clear()
    await router.push('/login')
  }
  // Pricing errors are {error: {code, message}}; others are {error: string}.
  if (!res.ok) throw new Error(body.error?.message ?? body.error ?? `HTTP ${res.status}`)
  return body as T
}

export const number = (n: number) => n.toLocaleString('zh-CN')
export const usd = (micros: number) => `$${(micros / 1e6).toFixed(6)}`

export const send = <T>(method: string, path: string, body?: unknown) =>
  api<T>(path, useSession().key, { method, body: body === undefined ? undefined : JSON.stringify(body) })
