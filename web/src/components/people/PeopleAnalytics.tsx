// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Route, Routes } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { PeopleList } from './PeopleList'
import { PersonDeletionDetail, PersonDeletionList } from './PersonDeletions'
import { PersonProfile } from './PersonProfile'

/** `analytics/people/*`: search, a person's profile, and deletion requests. */
export default function PeopleAnalytics({
  project,
}: {
  project: ProjectResponse
}) {
  return (
    <div className="w-full min-w-0">
      <Routes>
        <Route index element={<PeopleList project={project} />} />
        <Route path="person" element={<PersonProfile project={project} />} />
        <Route
          path="deletions"
          element={<PersonDeletionList project={project} />}
        />
        <Route
          path="deletions/:deletionId"
          element={<PersonDeletionDetail project={project} />}
        />
      </Routes>
    </div>
  )
}
