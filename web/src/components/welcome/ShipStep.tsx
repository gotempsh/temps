// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getAiHarnessStatusOptions,
  getProjectsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import {
  getEnvironments,
  getLastDeployment,
  getProjectBySlug,
  getProjects,
} from '@/api/client/sdk.gen'
import { SampleDeployCard } from '@/components/first-deploy/SampleDeployCard'
import { SampleDeployTracker } from '@/components/first-deploy/SampleDeployTracker'
import { Badge } from '@/components/ui/badge'
import { CopyButton } from '@/components/ui/copy-button'
import { problemDetail } from '@/lib/api-problem'
import { firstDeployPhase, sampleStartError } from '@/lib/first-deploy'
import { Button, Callout } from '@temps-sdk/ds'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import { useNavigate, useSearchParams } from 'react-router'
import { ChoiceList } from './ChoiceList'
import { LATER_REASONS, deployAppPrompt } from './onboarding'
import {
  hasLiveEnvironment,
  newProjects,
  projectsBaseline,
  type ProjectsBaseline,
} from './ship'
import { useUpdateOnboarding } from './useOnboarding'

type Source = 'sample' | 'agent' | 'project'

const QUESTION = 'What should go live first?'

/** The search parameter holding the sample being followed, across reloads. */
const SAMPLE_PARAM = 'sample'

/** How often the step checks whether the sample is live. */
const SAMPLE_LIVE_POLL_MS = 3000

/**
 * Step 1: something live before anything is configured, three ways. The
 * sample deploys in one click and is followed here until it is live; the
 * agent deploys your own app from a prompt that logs it in first, and the
 * step watches for the project it creates; or the New project page, which
 * already does repositories, templates and images, rather than a second copy
 * of it here.
 */
export function ShipStep({ onContinue }: { onContinue: () => void }) {
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const updateOnboarding = useUpdateOnboarding()
  const harness = useQuery(getAiHarnessStatusOptions())
  const agentConnected = harness.data?.status === 'connected'
  // The sample project once its deployment was asked for. Its slug is in
  // the URL, so a reload keeps following it instead of offering another;
  // why it did not start is only known to the visit that started it.
  const [searchParams, setSearchParams] = useSearchParams()
  const sampleSlug = searchParams.get(SAMPLE_PARAM)
  const [startError, setStartError] = useState<string | undefined>()
  const sample = sampleSlug ? { slug: sampleSlug, startError } : null
  const followSample = (slug: string, error: string | undefined) => {
    setStartError(error)
    setSearchParams(
      (params) => {
        params.set(SAMPLE_PARAM, slug)
        return params
      },
      { replace: true }
    )
  }

  // Until the user picks, the agent leads when one is connected, and the
  // sample otherwise (or when one is already being followed): one click to
  // something live.
  const [picked, setPicked] = useState<Source | null>(null)
  const source: Source =
    picked ?? (agentConnected && !sample ? 'agent' : 'sample')
  // Live once its deployment completed, the moment the tracker shows its
  // URL. Not the environment's current deployment: that is set before the
  // proxy confirms the route, and set back if it never does. Polling goes on
  // while it failed, so a retry from the tracker is followed too.
  const sampleLive = useQuery({
    queryKey: ['welcome', 'ship', 'sample-live', sample?.slug],
    enabled: sample !== null,
    queryFn: async ({ signal }) => {
      const slug = sample?.slug ?? ''
      const { data: project } = await getProjectBySlug({
        path: { slug },
        signal,
        throwOnError: true,
      })
      const { data } = await getLastDeployment({
        path: { id: project.id },
        signal,
        throwOnError: true,
      })
      return firstDeployPhase(data.deployment?.status) === 'succeeded'
    },
    refetchInterval: (query) =>
      query.state.data === true ? false : SAMPLE_LIVE_POLL_MS,
  })
  const finishSample = useMutation({
    mutationFn: () => updateOnboarding.mutateAsync({ done: ['app'] }),
    onSuccess: onContinue,
  })

  const origin = window.location.origin
  const prompt = deployAppPrompt(origin)

  // The projects created since the step opened. One is only new:
  // projects carry no creator, and another operator may create one
  // meanwhile, so the operator says which is their agent's and the step
  // keeps watching until they do.
  const [before, setBefore] = useState<ProjectsBaseline | null>(null)
  // When this visit began: a list cached by an earlier visit is no
  // baseline, or a project created between the two would count as new.
  const [openedAt] = useState(() => Date.now())
  const projects = useQuery({
    // Its own key: the value carries the response's Date header, the
    // server's clock, which the shared project list does not.
    queryKey: ['welcome', 'ship', 'projects'],
    queryFn: async ({ signal }) => {
      // Newest first: the agent's project has usually not deployed yet,
      // and the default order puts never-deployed projects last, past
      // the first page on an install with many deployed ones.
      const { data, response } = await getProjects({
        query: { page: 1, per_page: 20, sort: 'created' },
        signal,
        throwOnError: true,
      })
      return { list: data.projects, serverDate: response.headers.get('date') }
    },
    refetchInterval: source === 'agent' ? 3000 : false,
  })
  const list = projects.data?.list
  // Recorded once, during render: React's pattern for state derived from
  // the first value of something else, fetched during this visit.
  if (projects.data && projects.dataUpdatedAt >= openedAt && before === null)
    setBefore(projectsBaseline(projects.data.list, projects.data.serverDate))
  const appeared = newProjects(before, list)

  // The app step is done once the project is live; opening one whose
  // deployment failed or has not finished closes the wizard and leaves the
  // step open, as New project does.
  const openCreated = useMutation({
    mutationFn: async (project: { id: number; slug: string }) => {
      const { data } = await getEnvironments({
        path: { project_id: project.id },
        throwOnError: true,
      })
      const live = hasLiveEnvironment(data)
      await updateOnboarding.mutateAsync(
        live ? { done: ['app'], completed: true } : { completed: true }
      )
      await queryClient.invalidateQueries({ queryKey: getProjectsQueryKey() })
      navigate(`/projects/${project.slug}`)
    },
  })
  // Leaving for New project closes the wizard but leaves the step open:
  // nothing is live until that page deploys.
  const goToNewProject = useMutation({
    mutationFn: () => updateOnboarding.mutateAsync({ completed: true }),
    onSuccess: () => navigate('/projects/new'),
  })
  // The first step: putting it off goes on to the next one.
  const later = useMutation({
    mutationFn: () =>
      updateOnboarding.mutateAsync({
        later: [{ step: 'app', reason: LATER_REASONS.app }],
      }),
    onSuccess: onContinue,
  })

  const pending =
    openCreated.isPending ||
    goToNewProject.isPending ||
    later.isPending ||
    finishSample.isPending
  const error =
    openCreated.error ??
    goToNewProject.error ??
    later.error ??
    finishSample.error

  return (
    <div className="space-y-6">
      <h2 className="text-lg font-semibold">{QUESTION}</h2>
      <ChoiceList<Source>
        label={QUESTION}
        value={source}
        onChange={setPicked}
        choices={[
          {
            id: 'sample',
            label: 'A sample app',
            detail:
              'One click, no code: a small web page live at its own address in about a minute. Delete it whenever you like.',
            badge: agentConnected ? undefined : (
              <Badge variant="secondary">Fastest</Badge>
            ),
          },
          {
            id: 'agent',
            label: 'Ask your agent',
            detail:
              'It asks what you want to deploy or build, then creates the project and puts it live. You watch here.',
            badge: agentConnected ? (
              <Badge variant="secondary">Recommended</Badge>
            ) : undefined,
            note: agentConnected
              ? undefined
              : 'No agent is connected yet: the prompt connects yours first.',
          },
          {
            id: 'project',
            label: 'A new project',
            detail:
              'From a repository, a template or an image, on the New project page.',
          },
        ]}
      />

      {/* Hidden, not unmounted, while another choice is picked: the card
          owns the request that creates the sample, and a fresh one would
          offer a second sample while the first is still being made. */}
      <div hidden={source !== 'sample'}>
        {sample ? (
          <SampleDeployTracker
            projectSlug={sample.slug}
            startError={sample.startError}
          />
        ) : (
          <SampleDeployCard
            onStarted={(result) =>
              followSample(result.projectSlug, sampleStartError(result))
            }
          />
        )}
      </div>

      {source === 'agent' && (
        <div className="space-y-2">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <p className="text-sm font-medium">Paste this into your agent</p>
            <CopyButton
              value={prompt}
              minimal
              label="Copy prompt"
              className="h-8 rounded-md border px-3"
            >
              Copy prompt
            </CopyButton>
          </div>
          <pre
            role="region"
            aria-label="Prompt for your agent"
            tabIndex={0}
            className="max-h-72 overflow-y-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-3 font-mono text-xs [overflow-wrap:anywhere]"
          >
            {prompt}
          </pre>
          {appeared.length > 0 ? (
            <div className="space-y-2">
              <p className="text-sm font-medium" id="ship-agent-status">
                New since this step opened. Open the one your agent created.
              </p>
              <ul className="space-y-2" aria-label="New projects">
                {appeared.map((p) => (
                  <li
                    key={p.id}
                    className="flex flex-wrap items-center justify-between gap-2 rounded-md border p-3"
                  >
                    <span className="text-sm [overflow-wrap:anywhere]">
                      {p.name}
                    </span>
                    <Button
                      size="sm"
                      busy={
                        openCreated.isPending &&
                        openCreated.variables?.slug === p.slug
                      }
                      busyLabel="Opening…"
                      aria-disabled={pending || undefined}
                      onClick={() => !pending && openCreated.mutate(p)}
                      title={`Open ${p.name}`}
                      aria-label={`Open ${p.name}`}
                    >
                      Open
                    </Button>
                  </li>
                ))}
              </ul>
            </div>
          ) : (
            <p
              id="ship-agent-status"
              className="text-sm text-muted-foreground"
              role="status"
            >
              {projects.isError
                ? problemDetail(
                    projects.error,
                    'Could not check for a new project.'
                  )
                : 'Waiting for a new project…'}
            </p>
          )}
        </div>
      )}

      {error ? (
        <Callout tone="error" title="That didn’t work">
          {problemDetail(error, 'Try again.')}
        </Callout>
      ) : null}

      <div className="flex flex-col gap-2 sm:flex-row sm:items-center">
        {source === 'sample' && sample && (
          <>
            <Button
              busy={finishSample.isPending}
              busyLabel="Saving…"
              aria-disabled={pending || sampleLive.data !== true || undefined}
              aria-describedby="ship-sample-status"
              onClick={() =>
                !pending && sampleLive.data === true && finishSample.mutate()
              }
            >
              Continue
            </Button>
            <span
              id="ship-sample-status"
              role="status"
              className="text-sm text-muted-foreground"
            >
              {sampleLive.data === true
                ? 'The sample is live.'
                : sampleLive.isError
                  ? problemDetail(
                      sampleLive.error,
                      'Could not check whether the sample is live.'
                    )
                  : 'Continue opens once the sample is live.'}
            </span>
            {sampleLive.isError && sampleLive.data !== true && (
              <Button
                variant="outline"
                busy={sampleLive.isFetching}
                busyLabel="Checking…"
                onClick={() => void sampleLive.refetch()}
              >
                Check again
              </Button>
            )}
          </>
        )}
        {source === 'agent' && appeared.length === 0 && (
          <Button aria-disabled aria-describedby="ship-agent-status">
            Open the project
          </Button>
        )}
        {source === 'project' && (
          <Button
            busy={goToNewProject.isPending}
            busyLabel="Opening…"
            aria-disabled={pending || undefined}
            onClick={() => !pending && goToNewProject.mutate()}
          >
            Go to New project
          </Button>
        )}
        <Button
          variant="ghost"
          busy={later.isPending}
          busyLabel="Saving…"
          aria-disabled={pending || undefined}
          onClick={() => !pending && later.mutate()}
        >
          Do this later
        </Button>
      </div>
    </div>
  )
}
