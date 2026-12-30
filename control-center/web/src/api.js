import { useEffect, useState } from 'react'

export function trafficUrl(endpoint, params = {}) {
  const query = new URLSearchParams(params).toString()
  return '/api/traffic/' + endpoint + (query ? '?' + query : '')
}

export async function getJson(path, signal) {
  const res = await fetch(path, { signal, headers: { Accept: 'application/json' }, cache: 'no-store' })
  if (!res.ok) {
    const body = await res.json().catch(() => ({}))
    throw Object.assign(new Error(), {
      status: res.status, code: body.code, requestId: res.headers.get('X-Request-Id') ?? body.requestId,
    })
  }
  return JSON.parse(await res.text(), (_, value, context) => {
    if (typeof value === 'number' && Number.isInteger(value) && !Number.isSafeInteger(value)) {
      // Window ids and packet counts originate as PostgreSQL bigint.
      return BigInt(context.source)
    }
    return value
  })
}

export function useRead(load, pollMs = 0) {
  const [state, setState] = useState(null)
  const [revision, setRevision] = useState(0)
  useEffect(() => {
    if (!load) return
    const controller = new AbortController()
    let timeout
    async function run() {
      try {
        const data = await load(controller.signal)
        if (!controller.signal.aborted) setState({ load, data })
      } catch (error) {
        if (!controller.signal.aborted) setState(previous => ({
          load, error, data: previous?.load === load ? previous.data : undefined,
        }))
      } finally {
        if (pollMs && !controller.signal.aborted) timeout = setTimeout(run, pollMs)
      }
    }
    run()
    return () => {
      controller.abort()
      clearTimeout(timeout)
    }
  }, [load, pollMs, revision])
  const result = state?.load === load ? state : null
  return { ...result, loading: !!load && !result, refresh: () => setRevision(value => value + 1) }
}
