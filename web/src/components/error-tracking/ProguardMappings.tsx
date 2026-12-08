// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Callout } from '@temps-sdk/ds'
import { useContext } from 'react'
import { Link, useSearchParams } from 'react-router'
import type { ProjectResponse } from '@/api/client'
import { listProguardMappingsOptions } from '@/api/client/@tanstack/react-query.gen'
import { CodeTabs } from '@/components/ui/code-tabs'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { canWriteErrorTracking } from '@/lib/instance-admin'
import { ProguardMappingList } from './ProguardMappingList'
import {
  PROGUARD_SECTION_ID,
  WAIT_POLL_MS,
  uploadCommands,
  waitingFor,
} from './proguard-mappings'

/**
 * Where ProGuard and R8 mappings are uploaded, and, when a crash linked here,
 * whether the mapping it needs has arrived yet.
 */
export function ProguardMappings({ project }: { project: ProjectResponse }) {
  const [params] = useSearchParams()
  const { uuid, fromGroupId } = waitingFor(params)
  const commands = uploadCommands(window.location.origin, project.slug, uuid)
  // The server deletes a mapping for `error_tracking:write`; readers only
  // list them.
  const canDelete = canWriteErrorTracking(useContext(AuthContext)?.user?.role)

  return (
    <section id={PROGUARD_SECTION_ID} className="space-y-4 scroll-mt-4">
      <div className="space-y-1">
        <h2 className="text-lg font-semibold">ProGuard and R8 mappings</h2>
        <p className="text-sm text-muted-foreground">
          Keeps the newest 100, up to 50 MiB each.
        </p>
      </div>
      {uuid && (
        <WaitingForMapping
          projectId={project.id}
          projectSlug={project.slug}
          uuid={uuid}
          fromGroupId={fromGroupId}
        />
      )}
      <CodeTabs
        examples={[
          {
            id: 'sentry-cli',
            label: 'sentry-cli',
            language: 'bash',
            code: commands.sentryCli,
          },
          {
            id: 'gradle',
            label: 'Gradle plugin',
            language: 'text',
            code: commands.gradle,
          },
        ]}
        showLineNumbers={false}
      />
      <Link
        className="text-sm underline"
        to={`/projects/${project.slug}/errors/source-maps/credentials`}
      >
        Manage build tokens
      </Link>
      <ProguardMappingList
        projectId={project.id}
        canDelete={canDelete}
        pollMs={uuid ? WAIT_POLL_MS : false}
      />
    </section>
  )
}

/**
 * Asks every 10 s whether the mapping a crash needs was uploaded, and says so
 * once it is. Polling stops when it arrives.
 */
function WaitingForMapping({
  projectId,
  projectSlug,
  uuid,
  fromGroupId,
}: {
  projectId: number
  projectSlug: string
  uuid: string
  fromGroupId: number | null
}) {
  const lookup = useQuery({
    ...listProguardMappingsOptions({
      path: { project_id: projectId },
      query: { uuid, page: 1, page_size: 1 },
    }),
    refetchInterval: (query) =>
      (query.state.data?.total_count ?? 0) > 0 ? false : WAIT_POLL_MS,
  })
  const back = fromGroupId ? (
    <Link
      className="font-medium underline"
      to={`/projects/${projectSlug}/errors/${fromGroupId}`}
    >
      Back to error
    </Link>
  ) : null

  if ((lookup.data?.total_count ?? 0) > 0) {
    return (
      <Callout tone="success" title="Mapping received">
        <p>
          <span className="font-mono [overflow-wrap:anywhere]">{uuid}</span> is
          stored. Crashes that need it are deobfuscated.
        </p>
        {back}
      </Callout>
    )
  }
  return (
    <Callout
      tone="warning"
      title={
        <>
          Waiting for mapping{' '}
          <span className="font-mono [overflow-wrap:anywhere]">{uuid}</span>
        </>
      }
    >
      <p>
        Upload the mapping.txt of the build that reported the crash; stored
        crashes are deobfuscated when it arrives.
      </p>
      {lookup.isError && (
        <p>Could not check whether it arrived. Checking again shortly.</p>
      )}
      {back}
    </Callout>
  )
}
