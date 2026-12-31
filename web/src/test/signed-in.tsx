// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReactNode } from 'react'
import type { UserResponse } from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'

/** Renders `children` for a signed-in user of the given role. */
export function SignedIn({
  role,
  children,
}: {
  role: string
  children: ReactNode
}) {
  return (
    <AuthContext.Provider
      value={{
        user: { id: 1, role } as unknown as UserResponse,
        isLoading: false,
        error: null,
        logout: async () => {},
        refetch: () => {},
      }}
    >
      {children}
    </AuthContext.Provider>
  )
}
