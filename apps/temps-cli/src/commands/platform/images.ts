// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { requireAuth } from '../../config/store.js'
import { setupClient, client, getErrorMessage } from '../../lib/api-client.js'
import { listReleaseImages } from '../../api/sdk.gen.js'
import type { ReleaseImage, ReleaseImageUse } from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { colors, header, icons, json, newline } from '../../ui/output.js'

const USES: { used_as: ReleaseImageUse; title: string }[] = [
  { used_as: 'service', title: 'Managed services' },
  { used_as: 'helper', title: 'Helpers' },
  { used_as: 'connector', title: 'Connectors' },
  { used_as: 'sandbox', title: 'Sandboxes' },
]

/** One section per use, in a fixed order, leaving out the empty ones. */
export function imageSections(images: ReleaseImage[]): { title: string; images: ReleaseImage[] }[] {
  return USES.map(({ used_as, title }) => ({
    title,
    images: images.filter((image) => image.used_as === used_as),
  })).filter((section) => section.images.length > 0)
}

/** One reference per line and nothing else, to feed a mirroring script. */
export function plainReferences(images: ReleaseImage[]): string {
  return images.map((image) => image.reference).join('\n')
}

export async function platformImagesAction(options: {
  json?: boolean
  plain?: boolean
}): Promise<void> {
  await requireAuth()
  await setupClient()

  const list = await withSpinner('Fetching the images of this release...', async () => {
    const { data, error } = await listReleaseImages({ client })
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(list)
    return
  }
  if (options.plain) {
    console.log(plainReferences(list.images))
    return
  }

  newline()
  header(`${icons.globe} Images run by Temps ${list.version}`)
  for (const section of imageSections(list.images)) {
    newline()
    console.log(colors.bold(section.title))
    for (const image of section.images) {
      console.log(`  ${image.reference}`)
      console.log(`    ${colors.muted(image.purpose)}`)
    }
  }
  newline()
}
