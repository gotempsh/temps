// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery, useQueryClient } from '@tanstack/react-query'
import { ArrowLeft } from 'lucide-react'
import { useNavigate, useParams } from 'react-router'
import { PageHeader } from '@temps-sdk/ds'
import type { ProjectResponse, SurveyResponse } from '@/api/client'
import {
  getSurveyOptions,
  getSurveyQueryKey,
  getSurveyResultsQueryKey,
  listSurveyResponsesQueryKey,
  listSurveysQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { useGoBack } from '@/hooks/useGoBack'
import { SurveyEditorForm } from './SurveyEditorForm'
import { surveyHref, surveysHref } from './survey-form'

/** `analytics/surveys/new` and `analytics/surveys/:surveyId/edit` */
export function SurveyFormPage({ project }: { project: ProjectResponse }) {
  const { surveyId: rawId } = useParams<{ surveyId?: string }>()
  const editing = rawId !== undefined
  const surveyId = Number(rawId)
  const valid = !editing || (Number.isSafeInteger(surveyId) && surveyId > 0)
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const back = editing && valid ? surveyHref(project.slug, surveyId) : null
  const goBack = useGoBack(back ?? surveysHref(project.slug))
  const path = { project_id: project.id, survey_id: surveyId }
  const survey = useQuery({
    ...getSurveyOptions({ path }),
    enabled: editing && valid,
    // The draft is taken from the survey once; a refetch under it would
    // not change what is saved, only the revision checked.
    refetchOnWindowFocus: false,
  })

  const saved = (next: SurveyResponse) => {
    // Everything derived from the definition is stale: the list, the
    // survey, and its results and responses (shaped by the questions).
    const savedPath = { project_id: project.id, survey_id: next.id }
    for (const queryKey of [
      listSurveysQueryKey({ path: { project_id: project.id } }),
      getSurveyQueryKey({ path: savedPath }),
      getSurveyResultsQueryKey({ path: savedPath }),
      listSurveyResponsesQueryKey({ path: savedPath }),
    ])
      void queryClient.invalidateQueries({ queryKey })
    void navigate(surveyHref(project.slug, next.id))
  }

  const title = editing
    ? survey.data
      ? `Edit ${survey.data.name}`
      : 'Edit survey'
    : 'New survey'
  let body: React.ReactNode
  if (!valid || (survey.error && !survey.data)) {
    body = (
      <ReadFailure
        resource="Survey"
        error={survey.error ?? { status: 404, detail: `No survey ${rawId}` }}
        onRetry={() => void survey.refetch()}
        retrying={survey.isFetching}
        embedded
      />
    )
  } else if (editing && !survey.data) {
    body = (
      <div className="space-y-4" aria-busy>
        <Skeleton className="h-10 w-full" />
        <Skeleton className="h-10 w-full" />
        <Skeleton className="h-40 w-full" />
        <Skeleton className="h-32 w-full" />
      </div>
    )
  } else {
    body = (
      <SurveyEditorForm
        projectId={project.id}
        survey={survey.data}
        onCancel={goBack}
        onSaved={saved}
      />
    )
  }
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        headingLevel="h2"
        title={title}
        actions={
          <Button variant="ghost" size="sm" onClick={goBack}>
            <ArrowLeft className="mr-2 size-4" aria-hidden="true" />
            {editing ? 'Back' : 'All surveys'}
          </Button>
        }
      />
      {body}
    </div>
  )
}
