// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { listReleaseImagesOptions } from '@/api/client/@tanstack/react-query.gen'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { CopyButton } from '@/components/ui/copy-button'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { releaseImageSections, splitReference } from '@/lib/release-images'

/** The images this release downloads on its own account, by digest. */
export function ReleaseImagesCard() {
  const { data, isPending, error, refetch, isFetching } = useQuery(
    listReleaseImagesOptions()
  )

  return (
    <Card>
      <CardHeader className="gap-2 sm:flex-row sm:items-start sm:justify-between">
        <div className="min-w-0 space-y-1.5">
          <CardTitle>Images Temps downloads</CardTitle>
          {data && <CardDescription>Release {data.version}</CardDescription>}
        </div>
        {data && (
          <CopyButton
            variant="outline"
            size="sm"
            className="shrink-0 self-start"
            label="Copy every image reference, one per line"
            value={data.images.map((image) => image.reference).join('\n')}
          >
            Copy list
          </CopyButton>
        )}
      </CardHeader>
      <CardContent>
        {isPending ? (
          <div className="space-y-2">
            <Skeleton className="h-4 w-full max-w-72" />
            <Skeleton className="h-4 w-full max-w-64" />
            <Skeleton className="h-4 w-full max-w-80" />
          </div>
        ) : !data ? (
          <ReadFailure
            embedded
            resource="Images of this release"
            error={error}
            onRetry={() => void refetch()}
            retrying={isFetching}
          />
        ) : (
          <div className="space-y-6">
            {error && (
              <ReadFailure
                embedded
                cached
                resource="Images of this release"
                error={error}
                onRetry={() => void refetch()}
                retrying={isFetching}
              />
            )}
            {releaseImageSections(data.images).map((section) => (
              <section key={section.title} className="space-y-2">
                <h3 className="text-sm font-medium">{section.title}</h3>
                <ul className="divide-y rounded-md border">
                  {section.images.map((image) => {
                    const { name, digest } = splitReference(image.reference)
                    return (
                      <li
                        key={image.reference}
                        className="flex items-center gap-2 px-3 py-2"
                      >
                        <div className="min-w-0 flex-1">
                          <p className="break-all font-mono text-xs">{name}</p>
                          <p
                            className="truncate font-mono text-xs text-muted-foreground"
                            title={digest}
                          >
                            {digest}
                          </p>
                          <p className="text-xs text-muted-foreground">
                            {image.purpose}
                          </p>
                        </div>
                        <CopyButton
                          minimal
                          value={image.reference}
                          label={`Copy ${name}`}
                        />
                      </li>
                    )
                  })}
                </ul>
              </section>
            ))}
          </div>
        )}
      </CardContent>
    </Card>
  )
}
