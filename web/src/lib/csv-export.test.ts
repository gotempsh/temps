// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  csvDownload,
  dispositionFileName,
  exportFailureMessage,
  isExportBusy,
} from './csv-export'

describe('csv export', () => {
  test('the file name comes from Content-Disposition', () => {
    expect(dispositionFileName('attachment; filename="funnel-3.csv"')).toBe(
      'funnel-3.csv'
    )
    expect(dispositionFileName(null)).toBeNull()
  })

  test('a truncated export is reported from its header', () => {
    const response = new Response('', {
      headers: {
        'content-disposition': 'attachment; filename="events.csv"',
        'X-Temps-Export-Truncated': 'true',
      },
    })
    const blob = new Blob(['id\n1\n'], { type: 'text/csv' })
    const download = csvDownload(blob, response, 'fallback.csv')
    expect(download).toEqual({ blob, fileName: 'events.csv', truncated: true })
  })

  test('a complete export without a file name uses the fallback', () => {
    const download = csvDownload('a,b\n', new Response(''), 'breakdown.csv')
    expect(download.fileName).toBe('breakdown.csv')
    expect(download.truncated).toBe(false)
    expect(download.blob).toBeInstanceOf(Blob)
  })

  test('429 says two exports run, a network failure says it was cut off', () => {
    const busy = { status: 429, title: 'Too Many Requests' }
    expect(isExportBusy(busy)).toBe(true)
    expect(exportFailureMessage(busy)).toContain(
      'Two exports are already running'
    )
    expect(exportFailureMessage(new TypeError('network'))).toBe(
      'The export was cut off. Try a shorter range.'
    )
    expect(
      exportFailureMessage({ status: 403, detail: 'Requires analytics:read' })
    ).toBe('Requires analytics:read')
  })
})
