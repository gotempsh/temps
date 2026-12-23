// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation } from '@tanstack/react-query'
import { useNavigate } from 'react-router'
import { notify } from '@temps-sdk/ds'
import { duplicateExperimentMutation } from '@/api/client/@tanstack/react-query.gen'
import type {
  ExperimentResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import { experimentHref, runAgainToast } from './experiment-data'
import { useInvalidateExperiment } from './use-invalidate-experiment'

/**
 * Copy an experiment into a new draft and open the draft's edit form. A
 * stop is final, so running again is a new experiment.
 */
export function useRunAgain(
  project: ProjectResponse,
  experiment: ExperimentResponse
) {
  const navigate = useNavigate()
  const invalidate = useInvalidateExperiment(project.id)
  return useMutation({
    ...duplicateExperimentMutation(),
    meta: { errorTitle: 'Could not copy the experiment' },
    onSuccess: (copy) => {
      const toast = runAgainToast(experiment.name, copy.needs_fixing)
      notify.ok(toast.message, toast.description)
      invalidate()
      void navigate(`${experimentHref(project.slug, copy.experiment.id)}/edit`)
    },
  })
}
