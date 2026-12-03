import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * session-token-renewal — the agent stream's 401 path.
 *
 * The SSE stream is a hand-rolled authenticated `fetch` (EventSource cannot
 * set an `Authorization` header), so it never went through `callAsync`'s
 * 401/retry: after the access token expired, every reconnect used the SAME
 * expired bearer and the loop retried forever. The engine now runs the SAME
 * renewal the transport runs (`runUnauthorizedHandler` — the session store's
 * single-flight `renewSession`) on a 401 and retries the open ONCE with the
 * fresh token.
 *
 * The api-client transport is mocked (the loop's token/base URLs + the
 * renewal hook) — and `getAuthToken` is a REAL time-varying provider: 'old'
 * until the renewal runs, 'new' after, so the assertions prove the retry
 * carries the FRESH bearer rather than the provider's tautological value.
 * `sessionStorage` is stubbed for the engine's per-tab session id (node has
 * no DOM session storage); the 401 → renewal → 200 sequence is driven by a
 * mocked `fetch`.
 */

const tokenState = vi.hoisted(() => ({ token: 'old' as string }))

vi.mock('@txresbench/framework/api-client', () => ({
  getAuthToken: () => tokenState.token,
  getBaseUrl: async () => 'http://agent.test',
  getExtraHeaders: async () => ({}),
  callAsync: vi.fn(),
  runUnauthorizedHandler: vi.fn(async () => {
    tokenState.token = 'new'
    return true
  }),
}))
vi.mock('@txresbench/framework/sync', () => ({ isDocumentUnloading: () => false }))

const storage = new Map<string, string>()

beforeEach(() => {
  storage.clear()
  tokenState.token = 'old'
  vi.stubGlobal('sessionStorage', {
    getItem: (k: string) => storage.get(k) ?? null,
    setItem: (k: string, v: string) => void storage.set(k, v),
    removeItem: (k: string) => void storage.delete(k),
    clear: () => storage.clear(),
  })
})

afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

/** An SSE response whose body ends immediately (no frames — the stream
 *  just closes, which is all the reconnect path needs to observe). */
function closedStreamResponse(): Response {
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.close()
    },
  })
  return new Response(stream, {
    status: 200,
    headers: { 'Content-Type': 'text/event-stream' },
  })
}

describe('actions engine agent stream 401 (session-token-renewal)', () => {
  it('calls the renewal ONCE on a 401 and reconnects with the fresh token', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const renewMock = vi.mocked(
      (await import('@txresbench/framework/api-client')).runUnauthorizedHandler,
    )
    renewMock.mockClear()

    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(new Response(null, { status: 401 }))
      .mockResolvedValueOnce(closedStreamResponse())
      .mockRejectedValue(new TypeError('network error'))
    vi.stubGlobal('fetch', fetchMock)

    const { start, stop } = await import('./engine')
    start()
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))

    expect(renewMock).toHaveBeenCalledTimes(1)
    // The retry carries the FRESH bearer — 'new', not the 'old' the failed
    // open went out with.
    expect(String(fetchMock.mock.calls[0][1]?.headers?.Authorization)).toBe('Bearer old')
    const retryInit = fetchMock.mock.calls[1][1] as { headers: Record<string, string> }
    expect(String(retryInit.headers.Authorization)).toBe('Bearer new')
    expect(String(fetchMock.mock.calls[0][0])).toContain('/api/mcp/agent/stream?session_id=')
    stop()
    warn.mockRestore()
  })

  it('a 401 with a FAILED renewal gives up the open (no infinite loop)', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const renewMock = vi.mocked(
      (await import('@txresbench/framework/api-client')).runUnauthorizedHandler,
    )
    renewMock.mockClear()
    renewMock.mockResolvedValue(false)

    const fetchMock = vi.fn().mockResolvedValue(new Response(null, { status: 401 }))
    vi.stubGlobal('fetch', fetchMock)

    const { start, stop } = await import('./engine')
    start()
    await vi.waitFor(() => expect(warn).toHaveBeenCalled())
    expect(renewMock).toHaveBeenCalledTimes(1)
    // One open + the retry-attempt with the renewed-token guard: the fetch
    // sees exactly ONE 401 response (the renewal failure threw before a
    // second fetch).
    expect(fetchMock).toHaveBeenCalledTimes(1)
    stop()
    warn.mockRestore()
  })
})
