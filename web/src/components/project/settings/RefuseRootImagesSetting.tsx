// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ContainerSecurityResponse } from '@/api/client'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { useSaveRefuseRootImages } from '@/hooks/useContainerSecurity'
import { problemDetail } from '@/lib/api-problem'
import { toast } from 'sonner'

/** Whether a service's deployments fail when their image runs as root. */
export function RefuseRootImagesSetting({
  projectId,
  data,
}: {
  projectId: number
  data: ContainerSecurityResponse
}) {
  const save = useSaveRefuseRootImages(projectId)
  return (
    <div className="flex items-start gap-3 rounded-lg border p-3">
      <div className="min-w-0 flex-1 space-y-1">
        <Label htmlFor="refuse-root-images">
          Refuse images that run as root
        </Label>
        <p className="text-xs text-muted-foreground">
          A deployment fails before its containers start when the image has no
          non-root USER, or when Temps cannot tell which user it runs as. The
          running deployment stays up. While this is off, you only get a
          warning.
        </p>
        {save.isError && (
          <p className="text-sm text-destructive" role="alert">
            Could not save: {problemDetail(save.error, 'Try again.')}
          </p>
        )}
      </div>
      <Switch
        id="refuse-root-images"
        checked={data.refuse_root_images}
        disabled={!data.can_edit_read_only_root || save.isPending}
        onCheckedChange={(refuse) =>
          save.mutate(refuse, {
            onSuccess: () =>
              toast.success(
                refuse
                  ? 'Images that run as root are refused from the next deployment.'
                  : 'Images that run as root are deployed again, with a warning.'
              ),
          })
        }
      />
    </div>
  )
}
