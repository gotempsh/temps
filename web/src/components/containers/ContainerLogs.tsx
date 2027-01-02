// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useCallback } from 'react'
import { checkContainerStreamAccess } from '@/lib/container-stream-access'
import { ContainerLogsViewer } from './ContainerLogsViewer'

interface ContainerLogsProps {
  projectId: string
  environmentId: string
  containerId: string
  serviceName?: string | null
}

export function ContainerLogs({
  projectId,
  environmentId,
  containerId,
  serviceName,
}: ContainerLogsProps) {
  const fetchUrl = `/api/projects/${projectId}/environments/${environmentId}/containers/${containerId}/logs`
  const checkAccess = useCallback(
    (signal: AbortSignal) =>
      checkContainerStreamAccess(
        {
          projectId: Number(projectId),
          environmentId: Number(environmentId),
          containerId,
        },
        signal
      ),
    [projectId, environmentId, containerId]
  )

  return (
    <ContainerLogsViewer
      fetchUrl={fetchUrl}
      containerId={containerId}
      serviceName={serviceName}
      checkAccess={checkAccess}
    />
  )
}
