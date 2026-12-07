// @vitest-environment jsdom
/**
 * TEST — `TxrDownloadState`'s download line (bug-download-messages 4,
 * PLAN item 4's UI half): `bytesLine` renders "N of M MB" only when the
 * total is a real, positive number and the bytes are not over it — the
 * bytes alone otherwise, so a "0 of 0 MB" or an over-100 "30 of 20 MB"
 * never reaches the board. The percent stays hidden while the total is
 * unknown or 0 (the widget's own `progressPct` rule, unchanged — it
 * already clamps at 100 and returns null for a no-total download).
 */
import { afterEach, describe, expect, it } from 'vitest'
import { cleanup, render, screen } from '@testing-library/react'
import type { PretrainedDownloadStatus } from '@/api-client/types'
import type { TxrModelDownloadState } from '../types'
import { TxrDownloadState } from './TxrDownloadState'

const entry = (status: Partial<PretrainedDownloadStatus>): TxrModelDownloadState => ({
  status: {
    id: 'ps-1',
    version: '1.0.0',
    state: 'downloading',
    bytes_downloaded: 0,
    bundled: false,
    cached: false,
    ...status,
  },
  error: null,
})

function bytesText(over: Partial<PretrainedDownloadStatus>): string | null {
  render(
    <TxrDownloadState
      id="ps-1"
      label="ps-1"
      entry={entry(over)}
      retrying={false}
      onRetry={() => undefined}
    />,
  )
  return screen.getByTestId('txr-models-download-ps-1-bytes').textContent
}

afterEach(() => {
  cleanup()
})

describe('TxrDownloadState bytes line (bug-download-messages 4)', () => {
  it('renders "N of M MB" for a real total under the bytes', () => {
    expect(bytesText({ bytes_downloaded: 10_000_000, bytes_total: 20_000_000 })).toBe(
      'downloading · 9.5 MB of 19 MB',
    )
  })

  it('renders the bytes alone when the total is missing or 0', () => {
    expect(bytesText({ bytes_downloaded: 24_000_000 })).toBe('downloading · 23 MB')
    cleanup()
    expect(bytesText({ bytes_downloaded: 24_000_000, bytes_total: 0 })).toBe(
      'downloading · 23 MB',
    )
  })

  it('keeps the percent hidden for a zero or missing total', () => {
    cleanup()
    render(
      <TxrDownloadState
        id="ps-2"
        label="ps-2"
        entry={entry({ id: 'ps-2', bytes_downloaded: 24_000_000, bytes_total: 0 })}
        retrying={false}
        onRetry={() => undefined}
      />,
    )
    expect(screen.getByTestId('txr-models-download-ps-2-pct').textContent).toBe('')
  })

  it('renders the bytes alone when the bytes are over the total (a counter reset, never "N of M MB" over 100)', () => {
    expect(bytesText({ bytes_downloaded: 30_000_000, bytes_total: 20_000_000 })).toBe(
      'downloading · 29 MB',
    )
  })

  it('treats a total that rounds to 0 MB as unknown and shows no bytes line when both are 0 (audit 7)', () => {
    // A sub-MB total is no denominator: the bytes alone (in the board's own
    // unit), never "0.3 MB of 0.4 MB".
    expect(bytesText({ bytes_downloaded: 300_000, bytes_total: 400_000 })).toBe(
      'downloading · 0.3 MB',
    )
    cleanup()
    expect(bytesText({ bytes_downloaded: 0, bytes_total: 400_000 })).toBe('downloading')
    cleanup()
    expect(bytesText({ bytes_downloaded: 0, bytes_total: 0 })).toBe('downloading')
  })
})
