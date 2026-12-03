import { defineStore, registerLazyStore } from '@txresbench/framework/store-kit'
import { setAuthView } from '@txresbench/framework/permissions'
import {
  setAuthToken,
  setUnauthorizedHandler,
  setUnauthorizedMessage,
} from '@txresbench/framework/api-client/core'
import { ApiClient } from '@/api-client'
import type { User } from '@/api-client/types'

/**
 * Session — TxResBench's single-user session store.
 *
 * The app has no login screen: the local server (or the desktop shell's
 * auto_login command) mints a session for the one owner. This store
 * replaces the framework's multi-user Auth store with that single mint:
 *
 *   1. `POST /api/session/local` → access + refresh token (and the owner record);
 *   2. The access token is handed to the shared api-client transport
 *      (`setAuthToken`), so every request carries the bearer.
 *   3. `GET /api/auth/me` → permissions (the owner holds `"*"`, so every gate
 *      passes; `/me` is still the server's word on the live user).
 *
 * The mint retries automatically (R3-intake-8): a transient failure under
 * load — "POST /api/session/local Failed to fetch" — retries up to 3 times
 * with backoff, and a slow endpoint is reported as "still trying" rather
 * than an endless bare "Loading…" (the guard's `slow` line). After the last
 * try the guard shows the honest error state with a manual Retry.
 *
 * The access token lives for the configured hours
 * (`access_token_expiry_hours: 24`) and EXPIRES mid-session. `renewSession`
 * rotates it with the session's refresh token (`POST /api/auth/refresh`,
 * which the server rotates too, so the new refresh token is kept) and falls
 * back to a fresh `POST /api/session/local` mint when the refresh fails. It
 * is single-flight — concurrent callers (the transport's 401 handler, the
 * agent engine's stream reconnect, the guard's Try again) share ONE
 * in-flight renewal. It registers itself as the transport's
 * `setUnauthorizedHandler` on the first successful mint, so every
 * `callAsync` request that comes back 401 is retried once with the fresh
 * token (see `sdk/packages/framework/src/api-client/core.ts`). It also
 * registers the ONE plain line the transport throws for a 401 that
 * survives the renewal (`setUnauthorizedMessage`) — never the server's raw
 * body text. When the REFRESH and the RE-MINT both fail with an HTTP
 * status (the server said no), the store flips `ended` and the guard
 * replaces the app with the plain "Your session ended" state; a network
 * failure (no HTTP status — offline, laptop waking) is transient and ends
 * nothing.
 *
 * The store registers itself as the permission system's auth view
 * (`setAuthView`) at module scope, exactly like the old Auth store did.
 */

interface SessionState {
  user: User | null
  permissions: string[]
  ready: boolean
  minting: boolean
  error: string | null
  /** The attempt currently running (1-based; 0 before the first try).
   *  R3-intake-8: the guard reads it so the user sees the retry, not a
   *  bare endless "Loading…" while the mint retries. */
  attempts: number
  /**
   * The mint has taken longer than the slow threshold (R3-intake-8 — a
   * "slow" session endpoint must not look like a hang; the guard says it
   * is still trying).
   */
  slow: boolean
  /** The live refresh token of the owner session (rotated on every
   *  successful `/api/auth/refresh`). Held IN MEMORY ONLY: the store has no
   *  `persist` config, so this never touches localStorage — the same
   *  in-memory contract the access token already has via `setAuthToken`. */
  refreshToken: string | null
  /** The refresh attempt and the re-mint have BOTH failed with an HTTP
   *  status (the server said no — not a transient network failure). The
   *  session is over: the guard replaces the whole app with the plain
   *  ended state ("Your session ended" + Reload/Try again), never the
   *  server's raw 401 body. Cleared by any successful renewal or re-mint. */
  ended: boolean
  /** Mint + verify the local session (idempotent; re-runs are no-ops). */
  initSession: () => Promise<void>
  /** Renew the expired access token: `POST /api/auth/refresh` first (the
   *  server ROTATES the refresh token, so the returned one is kept), a fresh
   *  `POST /api/session/local` mint as the fallback. Single-flight. Resolves
   *  true when a new access token landed, false after both failed (`ended`
   *  is set when BOTH failed with an HTTP status; a network failure only
   *  returns false). */
  renewSession: () => Promise<boolean>
  clearError: () => void
}

const defaultState = {
  user: null as User | null,
  permissions: [] as string[],
  ready: false,
  minting: false,
  error: null as string | null,
  attempts: 0,
  slow: false,
  refreshToken: null as string | null,
  ended: false,
}

/**
 * How many tries the automatic boot makes before giving up (R3-intake-8:
 * "retry automatically with backoff (3 tries)"). A transient failure under
 * load (the round-3 report's "Failed to fetch" five times in one run) is
 * absorbed; a real outage ends in the guard's error state.
 */
const SESSION_ATTEMPTS = 3

/** The backoff between tries, in ms (500 ms then 1 s — seconds-scale). */
const SESSION_BACKOFF_MS = [500, 1000] as const

/** A try in flight longer than this marks the mint "slow" (the guard says
 *  it is still trying — never a bare Loading with no progress facts). */
const SESSION_SLOW_MS = 4000

// The ONE final line a request whose renewal failed shows. The transport
// throws it (with `status` 401) instead of the server's raw "Invalid or
// expired token: …" body text, and the guard shows the same words split
// into its heading ("Your session ended") and line ("Reload the window to
// continue.") — one place, app-wide.
const SESSION_ENDED_MESSAGE = 'Your session ended. Reload the window to continue.'
setUnauthorizedMessage(SESSION_ENDED_MESSAGE)

const SessionDef = defineStore('Session', {
  state: defaultState,
  actions: (set, get) => {
    // Single-flight latch: concurrent callers of `renewSession` share ONE
    // in-flight promise (no stampede on a mass of 401s), and it is cleared
    // when the renewal settles so a LATER expiry starts a fresh one.
    let renewalInFlight: Promise<boolean> | null = null

    const performRenewal = async (): Promise<boolean> => {
      // The transport's HTTP errors carry `status`; a pre-HTTP failure
      // (fetch rejected — offline, laptop waking, server gone) is a plain
      // TypeError with NO status. Only the former means the SERVER said no
      // and the session is truly over.
      const failedWithStatus = (error: unknown): boolean =>
        typeof error === 'object' &&
        error !== null &&
        'status' in (error as { status?: unknown })

      const refreshToken = get().refreshToken
      let refreshFailedWithStatus = false
      if (refreshToken) {
        try {
          // `POST /api/auth/refresh` (exempt from the transport's own
          // 401/refresh recursion) — the server ROTATES the pair, so the
          // returned refresh token replaces the held one.
          const pair = await ApiClient.Auth.refresh({ refresh_token: refreshToken })
          setAuthToken(pair.access_token)
          set({ refreshToken: pair.refresh_token, ended: false })
          return true
        } catch (error) {
          // Refresh failed (expired/revoked refresh token, transient server
          // error) → fall back to a fresh mint below.
          refreshFailedWithStatus = failedWithStatus(error)
        }
      }
      try {
        // `POST /api/session/local` mints a brand-new pair for the owner
        // (idempotent — the owner already exists on second run; exempt from
        // the transport's 401 machinery, see core.ts AUTH_REFRESH_EXEMPT).
        const session = await ApiClient.LocalSession.create(undefined, undefined)
        setAuthToken(session.access_token)
        set({ refreshToken: session.refresh_token, ended: false })
        return true
      } catch (error) {
        // Both paths failed. `ended` flips ONLY when the server itself said
        // no on both (HTTP-status errors both times) — a network failure
        // (no status: fetch failed / offline, e.g. just after the laptop
        // wakes) is transient: the request's own error stands, `ended`
        // stays false, and the NEXT request renews again.
        if (refreshFailedWithStatus && failedWithStatus(error)) {
          set({ ended: true })
        }
        return false
      }
    }

    const renewSession = (): Promise<boolean> => {
      if (renewalInFlight) return renewalInFlight
      renewalInFlight = performRenewal().finally(() => {
        renewalInFlight = null
      })
      return renewalInFlight
    }

    return {
      initSession: async () => {
        if (get().ready || get().minting) return
        set({ minting: true, error: null, attempts: 0, slow: false })
        const slowTimer = setTimeout(() => set({ slow: true }), SESSION_SLOW_MS)
        let lastError: unknown = null
        try {
          for (let attempt = 1; attempt <= SESSION_ATTEMPTS; attempt += 1) {
            set({ attempts: attempt })
            try {
              const session = await ApiClient.LocalSession.create(undefined, undefined)
              setAuthToken(session.access_token)
              // The first successful mint is the point of no return: from
              // here on the transport retries a 401 through this store's
              // renewal before surfacing it. Demo mode mints through the
              // same route (its allowlist already permits `/session/local`
              // and `/auth/refresh`), so the handler works there too.
              setUnauthorizedHandler(() => renewSession())
              const me = await ApiClient.Auth.me(undefined, undefined)
              clearTimeout(slowTimer)
              set({
                user: me.user,
                permissions: me.permissions,
                ready: true,
                minting: false,
                slow: false,
                refreshToken: session.refresh_token,
                ended: false,
              })
              return
            } catch (error) {
              // The next try waits out the backoff; the last failure is the
              // one reported (its message is the guard's plain reason).
              lastError = error
              if (attempt < SESSION_ATTEMPTS) {
                await new Promise(resolve => setTimeout(resolve, SESSION_BACKOFF_MS[attempt - 1]))
              }
            }
          }
          clearTimeout(slowTimer)
          const message =
            lastError instanceof Error ? lastError.message : 'Unable to start the local session.'
          set({ minting: false, ready: false, error: message, slow: false })
        } catch (unexpected) {
          // The retry ladder itself failing (an AbortError out of the
          // backoff sleep) still ends in the error state, never a hang.
          clearTimeout(slowTimer)
          const message =
            unexpected instanceof Error ? unexpected.message : 'Unable to start the local session.'
          set({ minting: false, ready: false, error: message, slow: false })
        }
      },
      renewSession,
      clearError: () => set({ error: null }),
    }
  },
})

export const useSessionStore = SessionDef.store

/**
 * The reactive store PROXY — the direct handle consumers import.
 * `registerLazyStore` builds it ONCE and self-registers under `'Session'`, so a
 * `stores: [...]` entry (if any remains) REUSES this instance.
 */
export const Session = registerLazyStore(SessionDef)

// Register the permission seam the SDK reads (user + permissions). Module scope,
// once — the proxy exists right after `registerLazyStore` above.
setAuthView(Session as never)
