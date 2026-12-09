// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link, useSearchParams } from 'react-router'
import {
  Detail,
  Status,
  fmtDateTime,
  fmtDuration,
  fmtRelativeTime,
} from '@temps-sdk/ds'
import { getAnalyticsPersonOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  PersonProfile as Profile,
  ProjectResponse,
} from '@/api/client/types.gen'
import { CopyButton } from '@/components/ui/copy-button'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { identitySourceLabel } from '@/lib/visitor-identity'
import { PersonMenu, UnlinkDeviceButton } from './PersonActions'
import { PersonGone } from './PersonGone'
import { PersonTimeline } from './PersonTimeline'
import { isNotFound, personName, personSelector } from './person-timeline'

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="space-y-2 rounded-md border p-4">
      <h2 className="text-sm font-semibold">{title}</h2>
      {children}
    </section>
  )
}

function FirstTouch({ profile }: { profile: Profile }) {
  const touch = profile.first_touch
  const rows: [string, string | null | undefined][] = [
    ['Channel', touch.channel],
    ['Referrer', touch.referrer_hostname ?? touch.referrer],
    ['Campaign', touch.utm_campaign],
    ['Source', touch.utm_source],
  ]
  return (
    <Section title="First touch">
      <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-sm">
        {rows
          .filter(([, value]) => !!value)
          .map(([label, value]) => (
            <div key={label} className="contents">
              <dt className="text-muted-foreground">{label}</dt>
              <dd className="[overflow-wrap:anywhere]">{value}</dd>
            </div>
          ))}
        <dt className="text-muted-foreground">First seen</dt>
        <dd>{fmtDateTime(touch.first_seen)}</dd>
      </dl>
      {touch.first_conversion ? (
        <p className="text-sm text-muted-foreground">
          First converted on {touch.first_conversion.goal_name}
          {touch.seconds_to_first_conversion
            ? ` after ${fmtDuration(touch.seconds_to_first_conversion * 1000)}`
            : ''}
          .
        </p>
      ) : null}
    </Section>
  )
}

/** A person: who they are, what devices they used, and what they did. */
export function PersonProfile({ project }: { project: ProjectResponse }) {
  const [params] = useSearchParams()
  const selector = personSelector(params)
  const profile = useQuery({
    ...getAnalyticsPersonOptions({
      path: { project_id: project.id },
      query: selector ?? {},
    }),
    enabled: !!selector,
  })
  const base = `/projects/${project.slug}/analytics`

  if (!selector || isNotFound(profile.error)) {
    return <PersonGone projectSlug={project.slug} />
  }
  if (profile.error) {
    return (
      <ReadFailure
        resource="Person"
        error={profile.error}
        onRetry={() => void profile.refetch()}
        retrying={profile.isFetching}
      />
    )
  }
  if (!profile.data) {
    return (
      <div className="space-y-4" aria-busy>
        <Skeleton className="h-8 w-64" />
        <Skeleton className="h-20 w-full" />
        <Skeleton className="h-64 w-full" />
      </div>
    )
  }

  const data = profile.data
  const person = data.person
  const identified = !!person.user_id
  return (
    <Detail
      embedded
      title={personName(person)}
      verdict={
        <Status
          tone={identified ? 'ok' : 'idle'}
          label={identified ? 'Identified' : 'Anonymous'}
        />
      }
      actions={<PersonMenu project={project} profile={data} />}
      facts={[
        {
          label: 'User ID',
          value: person.user_id ? (
            <span className="inline-flex items-center gap-1">
              <span className="truncate">{person.user_id}</span>
              <CopyButton value={person.user_id} />
            </span>
          ) : (
            '—'
          ),
        },
        { label: 'Email', value: person.email || '—' },
        { label: 'Plan', value: person.plan || '—' },
        { label: 'Customer ID', value: person.customer_ref || '—' },
        { label: 'First seen', value: fmtDateTime(person.first_seen) },
        { label: 'Last seen', value: fmtRelativeTime(person.last_seen) },
      ]}
      main={
        <PersonTimeline
          project={project}
          selector={selector}
          multipleDevices={data.devices.length > 1}
        />
      }
      aside={
        <>
          <FirstTouch profile={data} />
          <Section title="Devices">
            <ul className="divide-y text-sm">
              {data.devices.map((device) => {
                const source = identitySourceLabel(device.identity_source)
                return (
                  <li
                    key={device.visitor_id}
                    className="flex items-start gap-2 py-2"
                  >
                    <div className="min-w-0 flex-1">
                      <Link
                        to={`${base}/visitors/${device.visitor_id}`}
                        className="font-medium hover:text-primary [overflow-wrap:anywhere]"
                      >
                        {device.label}
                      </Link>
                      <p className="text-xs text-muted-foreground">
                        {[
                          source?.label,
                          `seen ${fmtRelativeTime(device.last_seen)}`,
                        ]
                          .filter(Boolean)
                          .join(' · ')}
                      </p>
                    </div>
                    <UnlinkDeviceButton
                      project={project}
                      visitorId={device.visitor_id}
                      label={device.label}
                      profile={data}
                    />
                  </li>
                )
              })}
            </ul>
            {data.devices_truncated ? (
              <p className="text-xs text-muted-foreground">
                Showing the 100 most recent devices.
              </p>
            ) : null}
          </Section>
          {Object.keys(data.traits).length > 0 ? (
            <Section title="Traits">
              <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-sm">
                {Object.entries(data.traits).map(([key, value]) => (
                  <div key={key} className="contents">
                    <dt className="font-mono text-xs text-muted-foreground">
                      {key}
                    </dt>
                    <dd className="[overflow-wrap:anywhere]">{value}</dd>
                  </div>
                ))}
              </dl>
            </Section>
          ) : null}
        </>
      }
    />
  )
}
