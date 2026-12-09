// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation } from '@tanstack/react-query'
import { Download } from 'lucide-react'
import { notify } from '@temps-sdk/ds'
import { Button } from '@/components/ui/button'
import { saveBlobInBrowser } from '@/pages/service-object-download'
import { csvDownload, exportFailureMessage } from '@/lib/csv-export'

/**
 * "Export CSV": runs an export call, saves the file, and says when the
 * server stopped at its row limit or two exports already run.
 */
export function ExportCsvButton({
  run,
  fallbackName,
  label = 'Export CSV',
  disabled,
}: {
  /** The generated SDK call, with `parseAs: 'blob'` and `throwOnError: true`. */
  run: () => Promise<{ data: unknown; response: Response }>
  fallbackName: string
  label?: string
  disabled?: boolean
}) {
  const exportCsv = useMutation({
    mutationFn: async () => {
      const { data, response } = await run()
      const file = csvDownload(data, response, fallbackName)
      saveBlobInBrowser(file.blob, file.fileName)
      return file
    },
    onSuccess: (file) => {
      if (file.truncated)
        notify.ok(
          `Saved ${file.fileName}, up to the row limit`,
          'The last row says where to continue. Export again from there.'
        )
      else notify.ok(`Saved ${file.fileName}`)
    },
    onError: (error) =>
      notify.fail('Could not export', exportFailureMessage(error)),
  })
  return (
    <Button
      variant="outline"
      size="sm"
      onClick={() => exportCsv.mutate()}
      disabled={disabled || exportCsv.isPending}
    >
      <Download className="mr-2 size-4" aria-hidden />
      {exportCsv.isPending ? 'Exporting…' : label}
    </Button>
  )
}
