// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Fingerprint } from 'lucide-react'
import type { DeploymentResponse } from '@/api/client'
import { CopyButton } from '@/components/ui/copy-button'

/**
 * The exact registry image a deployment runs. A tag can be moved; the digest
 * recorded here is what every restart, replica and rollback uses. Nothing for
 * an image built or uploaded here, or while the image is not pulled yet.
 */
export function DeployedImage({
  deployment,
}: {
  deployment: Pick<
    DeploymentResponse,
    'resolved_image' | 'image_digest' | 'metadata'
  >
}) {
  const { resolved_image: image, image_digest: digest } = deployment
  if (!image || !digest) return null
  const requested = deployment.metadata?.externalImageRef
  return (
    <div className="flex min-w-0 items-start gap-2 text-sm text-muted-foreground">
      <Fingerprint className="mt-0.5 h-4 w-4 shrink-0" aria-hidden="true" />
      <p className="min-w-0 [overflow-wrap:anywhere]">
        {requested && requested !== image && (
          <span className="mr-2 text-foreground">{requested}</span>
        )}
        <span className="font-mono text-xs">
          {requested && requested !== image ? digest : image}
        </span>
      </p>
      <CopyButton
        value={image}
        minimal
        label="Copy the image with its digest"
        className="h-6 w-6 shrink-0 rounded-md"
      />
    </div>
  )
}
