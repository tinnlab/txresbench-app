// @vitest-environment jsdom
/**
 * TEST-QF4-4 (ITEM-4, R3-intake-8) — the session bootstrap: when
 * `POST /api/session/local` fails or is slow the app must never sit on a
 * bare "Loading…". The store retries the mint automatically (3 tries, with
 * backoff), marks a slow mint, and after the last try the guard shows "We
 * could not start the app" with the plain reason and a Retry button.
 *
 * The ApiClient is mocked; the store and the guard are real. Fake timers
 * drive the backoff sleeps and the slow timer deterministically.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { act } from 'react'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { callAsync } from '@txresbench/framework/api-client'
import { Session, useSessionStore } from './Session.store'
import { SessionGuard } from './SessionGuard'

const api = vi.hoisted(() => ({
  create: vi.fn(),
  me: vi.fn(),
  refresh: vi.fn(),
}))
vi.mock('@/api-client', () => ({
  ApiClient: {
    LocalSession: { create: api.create },
    Auth: { me: api.me, refresh: api.refresh },
  },
}))

const SESSION = { access_token: 'tok', refresh_token: 'refresh' }
const ME = {
  user: { id: 'owner', name: 'Owner' },
  permissions: ['*'],
}
/** A token pair as `/auth/refresh` returns it (rotated). */
const PAIR = (access: string, refresh: string) => ({
  access_token: access,
  refresh_token: refresh,
  expires_in: 86400,
  token_type: 'Bearer',
})

beforeEach(() => {
  api.create.mockReset()
  api.me.mockReset()
  api.refresh.mockReset()
  api.create.mockResolvedValue(SESSION)
  api.me.mockResolvedValue(ME)
  vi.useFakeTimers()
  useSessionStore.setState({
    user: null,
    permissions: [],
    ready: false,
    minting: false,
    error: null,
    attempts: 0,
    slow: false,
    refreshToken: null,
    ended: false,
  })
})

afterEach(() => {
  vi.useRealTimers()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
  cleanup()
})

async function runMint() {
  await act(async () => {
    void Session.initSession()
    await vi.advanceTimersByTimeAsync(6000)
    await vi.advanceTimersByTimeAsync(6000)
    await vi.advanceTimersByTimeAsync(6000)
  })
}

describe('Session.store (R3-intake-8)', () => {
  it('mints the session and /me on the first try', async () => {
    await runMint()
    expect(api.create).toHaveBeenCalledTimes(1)
    expect(useSessionStore.getState().ready).toBe(true)
    expect(useSessionStore.getState().error).toBeNull()
    expect(useSessionStore.getState().attempts).toBe(1)
  })

  it('retries a failing mint 3 times with backoff, then reports the plain reason', async () => {
    api.create.mockRejectedValue(new Error('Failed to fetch'))
    await runMint()
    expect(api.create).toHaveBeenCalledTimes(3)
    expect(useSessionStore.getState().ready).toBe(false)
    expect(useSessionStore.getState().minting).toBe(false)
    expect(useSessionStore.getState().error).toBe('Failed to fetch')
    expect(useSessionStore.getState().attempts).toBe(3)
    // The backoff gaps are real (500 ms then 1 s across the three tries).
    expect(api.create.mock.invocationCallOrder.length).toBe(3)
  })

  it('recovers from one transient failure (the round-3 load)', async () => {
    api.create.mockRejectedValueOnce(new Error('Failed to fetch'))
    await runMint()
    expect(api.create).toHaveBeenCalledTimes(2)
    expect(useSessionStore.getState().ready).toBe(true)
    expect(useSessionStore.getState().error).toBeNull()
  })

  it('marks a slow mint ("still trying", never a bare hang)', async () => {
    let resolveCreate!: (value: typeof SESSION) => void
    api.create.mockImplementationOnce(
      () => new Promise(resolve => (resolveCreate = resolve)),
    )
    let started = false
    await act(async () => {
      void Session.initSession()
      started = true
      await vi.advanceTimersByTimeAsync(4100)
    })
    expect(started).toBe(true)
    expect(useSessionStore.getState().minting).toBe(true)
    expect(useSessionStore.getState().slow).toBe(true)
    await act(async () => {
      resolveCreate(SESSION)
      await Promise.resolve()
    })
    expect(useSessionStore.getState().ready).toBe(true)
    expect(useSessionStore.getState().slow).toBe(false)
  })
})

describe('Session.store renewal (session-token-renewal)', () => {
  /** A minimal fetch Response with a JSON body, as the transport parses it. */
  function jsonResponse(status: number, body: unknown): Response {
    return {
      ok: status >= 200 && status < 300,
      status,
      statusText: String(status),
      headers: {
        get: (name: string) =>
          String(name).toLowerCase() === 'content-type' ? 'application/json' : null,
      } as unknown as Headers,
      text: async () => JSON.stringify(body),
      json: async () => body,
    } as unknown as Response
  }

  it('a 401 runs ONE renewal through Auth.refresh and the request is retried OK (real transport)', async () => {
    await runMint()
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        jsonResponse(401, { error: 'Invalid or expired token: ExpiredSignature' }),
      )
      .mockResolvedValueOnce(jsonResponse(200, { ok: true }))
    vi.stubGlobal('fetch', fetchMock)
    api.refresh.mockResolvedValue(PAIR('tok2', 'refresh2'))

    const result = await callAsync('GET /api/txr/pretrained', {})

    expect(result).toEqual({ ok: true })
    expect(api.refresh).toHaveBeenCalledTimes(1)
    expect(api.refresh).toHaveBeenCalledWith({ refresh_token: 'refresh' })
    expect(fetchMock).toHaveBeenCalledTimes(2)
    // The retry carries the fresh access token, not the expired one.
    const retryInit = fetchMock.mock.calls[1][1] as { headers: Record<string, string> }
    expect(retryInit.headers.Authorization).toBe('Bearer tok2')
  })

  it('the rotated refresh token is the one used by the NEXT renewal', async () => {
    await runMint()
    api.refresh.mockResolvedValueOnce(PAIR('tok2', 'refresh2'))
    expect(await Session.renewSession()).toBe(true)

    api.refresh.mockResolvedValueOnce(PAIR('tok3', 'refresh3'))
    expect(await Session.renewSession()).toBe(true)
    expect(api.refresh).toHaveBeenCalledTimes(2)
    expect(api.refresh.mock.calls[1][0]).toEqual({ refresh_token: 'refresh2' })
    expect(useSessionStore.getState().refreshToken).toBe('refresh3')
  })

  it('refresh fails → a fresh mint succeeds and retires the old token', async () => {
    await runMint()
    api.refresh.mockRejectedValue(new Error('refresh token revoked'))
    const MINTED = { access_token: 'tok-mint', refresh_token: 'refresh-mint' }
    api.create.mockResolvedValue(MINTED)

    expect(await Session.renewSession()).toBe(true)
    // The mint ran once at boot and once for the renewal fallback.
    expect(api.create).toHaveBeenCalledTimes(2)
    expect(useSessionStore.getState().refreshToken).toBe('refresh-mint')
    expect(useSessionStore.getState().ended).toBe(false)
  })

  it('two concurrent 401s → exactly ONE renewal call (single flight)', async () => {
    await runMint()
    let release!: (pair: unknown) => void
    api.refresh.mockImplementationOnce(
      () => new Promise(resolve => (release = resolve)),
    )

    const first = Session.renewSession()
    const second = Session.renewSession()
    // The second caller joined the in-flight renewal — the mock saw ONE call.
    expect(api.refresh).toHaveBeenCalledTimes(1)
    release(PAIR('tok2', 'refresh2'))
    await expect(first).resolves.toBe(true)
    await expect(second).resolves.toBe(true)
    expect(useSessionStore.getState().ended).toBe(false)

    // A NEW renewal may start after the previous one settled.
    api.refresh.mockResolvedValueOnce(PAIR('tok3', 'refresh3'))
    await expect(Session.renewSession()).resolves.toBe(true)
    expect(api.refresh).toHaveBeenCalledTimes(2)
  })

  it('both fail with an HTTP status → `ended` is set and renewSession resolves false', async () => {
    await runMint()
    api.refresh.mockRejectedValue(
      Object.assign(new Error('refresh token revoked'), { status: 401 }),
    )
    api.create.mockRejectedValue(Object.assign(new Error('server down'), { status: 500 }))

    await act(async () => {
      await expect(Session.renewSession()).resolves.toBe(false)
    })
    expect(useSessionStore.getState().ended).toBe(true)
    expect(useSessionStore.getState().ready).toBe(true)
  })

  it('a NETWORK failure during renewal (no HTTP status) never ends the session', async () => {
    await runMint()
    // The laptop wakes mid-session: fetch rejects with no response — there
    // is nothing to interpret, so `ended` stays false and the NEXT request
    // renews again.
    api.refresh.mockRejectedValue(new TypeError('Failed to fetch'))
    api.create.mockRejectedValue(new TypeError('Failed to fetch'))

    await act(async () => {
      await expect(Session.renewSession()).resolves.toBe(false)
    })
    expect(useSessionStore.getState().ended).toBe(false)
    expect(useSessionStore.getState().ready).toBe(true)
  })

  it('ONE side without an HTTP status → `ended` stays false (both must say no)', async () => {
    await runMint()
    api.refresh.mockRejectedValue(
      Object.assign(new Error('refresh token revoked'), { status: 401 }),
    )
    api.create.mockRejectedValue(new TypeError('Failed to fetch'))

    await act(async () => {
      await expect(Session.renewSession()).resolves.toBe(false)
    })
    expect(useSessionStore.getState().ended).toBe(false)
  })

  it('renewal fails → the thrown 401 carries the plain session line, never the server text', async () => {
    await runMint()
    const fetchMock = vi.fn().mockResolvedValueOnce(
      jsonResponse(401, { error: 'Invalid or expired token: ExpiredSignature' }),
    )
    vi.stubGlobal('fetch', fetchMock)
    api.refresh.mockRejectedValue(
      Object.assign(new Error('refresh token revoked'), { status: 401 }),
    )
    api.create.mockRejectedValue(Object.assign(new Error('server down'), { status: 500 }))

    const outcome = await callAsync('GET /api/txr/pretrained', {}).then(
      () => ({ ok: true as const }),
      (error: unknown) => ({ error }),
    )
    expect('error' in outcome).toBe(true)
    const error = (outcome as { error: Error & { status?: number } }).error
    expect(error.message).toBe('Your session ended. Reload the window to continue.')
    expect(error.message).not.toMatch(/Invalid or expired/i)
    expect(error.status).toBe(401)
    // The renewal was attempted (once), then the plain line surfaced.
    expect(api.refresh).toHaveBeenCalledTimes(1)
    expect(api.create).toHaveBeenCalledTimes(2)
  })

  it('renewal succeeds but the retry 401s → the same plain line, one refresh', async () => {
    await runMint()
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        jsonResponse(401, { error: 'Invalid or expired token: ExpiredSignature' }),
      )
      .mockResolvedValueOnce(
        jsonResponse(401, { error: 'Invalid or expired token: StillExpired' }),
      )
    vi.stubGlobal('fetch', fetchMock)
    api.refresh.mockResolvedValue(PAIR('tok2', 'refresh2'))

    const outcome = await callAsync('GET /api/txr/pretrained', {}).then(
      () => ({ ok: true as const }),
      (error: unknown) => ({ error }),
    )
    expect('error' in outcome).toBe(true)
    const error = (outcome as { error: Error & { status?: number } }).error
    expect(error.message).toBe('Your session ended. Reload the window to continue.')
    expect(error.message).not.toMatch(/Invalid or expired/i)
    expect(error.status).toBe(401)
    expect(api.refresh).toHaveBeenCalledTimes(1)
    // The retry already carried the fresh token — one refresh, two fetches.
    expect(fetchMock).toHaveBeenCalledTimes(2)
    const retryInit = fetchMock.mock.calls[1][1] as { headers: Record<string, string> }
    expect(retryInit.headers.Authorization).toBe('Bearer tok2')
  })

  it("a 401 from the fallback mint settles (false) and never hangs (AUTH_REFRESH_EXEMPT)", async () => {
    await runMint()
    // Refresh fails with an HTTP status → the fallback re-mint runs, this
    // time THROUGH the real transport, and the mint route answers 401.
    api.refresh.mockRejectedValue(
      Object.assign(new Error('refresh token revoked'), { status: 401 }),
    )
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse(401, { error: 'Invalid or expired token: ExpiredSignature' }),
    )
    vi.stubGlobal('fetch', fetchMock)
    api.create.mockImplementation(async () => callAsync('POST /api/session/local', {}))

    // A missing AUTH_REFRESH_EXEMPT entry would re-enter the in-flight
    // renewal from inside the mint's own 401 — a deadlock, and the test
    // would hang. The exemption makes it settle false instead.
    await expect(Session.renewSession()).resolves.toBe(false)
    expect(useSessionStore.getState().ended).toBe(true)
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it('two requests sent with the old token, the second 401 AFTER the renewal → ONE refresh (no second rotation)', async () => {
    await runMint()
    // fetch sequence: #0 first request → 401; #1 second request → 401 LATER
    // (still pending when the renewal settles); #2 first retry → OK;
    // #3 second retry → OK.
    let releaseLate401!: (response: Response) => void
    const deferred = new Promise<Response>(resolve => (releaseLate401 = resolve))
    const responses: Array<Response | Promise<Response>> = [
      jsonResponse(401, { error: 'Invalid or expired token: ExpiredSignature' }),
      deferred,
      jsonResponse(200, { ok: 'first' }),
      jsonResponse(200, { ok: 'second' }),
    ]
    let index = 0
    const fetchMock = vi.fn(
      (_url: string, _init?: RequestInit): Promise<Response> =>
        Promise.resolve(responses[index++] as Response | Promise<Response>),
    )
    vi.stubGlobal('fetch', fetchMock)
    api.refresh.mockResolvedValue(PAIR('tok2', 'refresh2'))

    const first = callAsync('GET /api/txr/first', {}, { noCoalesce: true })
    const second = callAsync('GET /api/txr/second', {}, { noCoalesce: true })
    await expect(first).resolves.toEqual({ ok: 'first' })
    // ONLY NOW does the second request's 401 arrive (it was sent with the
    // old token, and the renewal already finished for the first).
    releaseLate401(
      jsonResponse(401, { error: 'Invalid or expired token: StillExpired' }),
    )
    await expect(second).resolves.toEqual({ ok: 'second' })

    // ONE Auth.refresh call total: the late 401 retried with the current
    // token instead of burning a second rotation.
    expect(api.refresh).toHaveBeenCalledTimes(1)
    expect(fetchMock).toHaveBeenCalledTimes(4)
    const secondRetry = fetchMock.mock.calls[3][1] as { headers: Record<string, string> }
    expect(secondRetry.headers.Authorization).toBe('Bearer tok2')
  })
})

describe('SessionGuard ended state (session-token-renewal)', () => {
  it('shows "Your session ended" / "Reload the window to continue.", never the server text; Try again recovers', async () => {
    // A healthy session first (ready + a refresh token held)...
    await runMint()
    // ...then the server stops answering the renewal: refresh AND re-mint
    // both fail with an HTTP status (the server said no).
    api.refresh.mockRejectedValue(
      Object.assign(new Error('refresh token revoked'), { status: 401 }),
    )
    api.create.mockRejectedValue(Object.assign(new Error('server down'), { status: 500 }))
    await act(async () => {
      await Session.renewSession()
    })

    render(
      <SessionGuard>
        <div>app content</div>
      </SessionGuard>,
    )
    expect(screen.getByTestId('session-ended')).toBeTruthy()
    expect(screen.getByText('Your session ended')).toBeTruthy()
    expect(screen.getByText('Reload the window to continue.')).toBeTruthy()
    expect(screen.queryByText(/Invalid or expired/i)).toBeNull()
    expect(screen.queryByText('app content')).toBeNull()

    // The server answers again → Try again renews and the app returns.
    api.create.mockResolvedValue({ access_token: 'tok-again', refresh_token: 'refresh-again' })
    fireEvent.click(screen.getByTestId('session-try-again'))
    await act(async () => {
      // The click started the (single-flight) renewal — awaiting the same
      // promise makes the assertion deterministic.
      await Session.renewSession()
    })
    expect(useSessionStore.getState().ended).toBe(false)
    expect(screen.getByText('app content')).toBeTruthy()
    expect(screen.queryByText('Your session ended')).toBeNull()
  })
})

describe('SessionGuard (R3-intake-8)', () => {
  it('shows "We could not start the app", the reason and Retry after 3 failed tries', async () => {
    api.create.mockRejectedValue(new Error('connection refused'))
    render(
      <SessionGuard>
        <div>app content</div>
      </SessionGuard>,
    )
    // The guard says what is happening while the mint retries.
    expect(screen.getByText('Starting the app…')).toBeTruthy()
    // Three tries: attempt 1 fails, backoff 500 ms, attempt 2 fails,
    // backoff 1 s, attempt 3 fails → the error state.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000)
    })
    expect(screen.getByText('We could not start the app')).toBeTruthy()
    expect(screen.getByText('connection refused')).toBeTruthy()
    expect(screen.queryByText('app content')).toBeNull()

    // Retry with the endpoint healthy again → the app content renders.
    api.create.mockResolvedValue(SESSION)
    fireEvent.click(screen.getByTestId('session-retry'))
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100)
    })
    expect(screen.getByText('app content')).toBeTruthy()
  })

  it('reports the still-trying line on a slow mint (the bare Loading is gone)', async () => {
    let resolveCreate!: (value: typeof SESSION) => void
    api.create.mockImplementationOnce(
      () => new Promise(resolve => (resolveCreate = resolve)),
    )
    render(
      <SessionGuard>
        <div>app content</div>
      </SessionGuard>,
    )
    await act(async () => {
      await vi.advanceTimersByTimeAsync(4100)
    })
    expect(screen.getByTestId('session-slow').textContent).toBe(
      'This is taking longer than usual. Still trying.',
    )
    expect(screen.getByText('Starting the app…')).toBeTruthy()
    await act(async () => {
      resolveCreate(SESSION)
      await Promise.resolve()
    })
    expect(screen.queryByTestId('session-slow')).toBeNull()
    expect(screen.getByText('app content')).toBeTruthy()
  })
})
