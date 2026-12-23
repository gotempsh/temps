// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReleaseImage, ReleaseImageUse } from '@/api/client/types.gen'

const USES: { usedAs: ReleaseImageUse; title: string }[] = [
  { usedAs: 'service', title: 'Managed services' },
  { usedAs: 'helper', title: 'Helpers' },
  { usedAs: 'connector', title: 'Connectors' },
  { usedAs: 'sandbox', title: 'Sandboxes' },
]

/** One section per use, in a fixed order, leaving out the empty ones. */
export function releaseImageSections(images: ReleaseImage[]) {
  return USES.map(({ usedAs, title }) => ({
    title,
    images: images.filter((image) => image.used_as === usedAs),
  })).filter((section) => section.images.length > 0)
}

/** `repo:tag@sha256:…` as the name a person reads and the digest beside it. */
export function splitReference(reference: string) {
  const [name, digest = ''] = reference.split('@')
  return { name, digest }
}
