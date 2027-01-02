// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReactNode } from 'react'
import type { UserResponse } from '@/api/client'
import { AuthContext } from '@/contexts/AuthContext-shared'

/** Renders `children` as a signed-in user whose instance role is `role`. */
export function SignedInAs({
  role,
  children,
}: {
  role: string
  children: ReactNode
}) {
  const user = {
    id: 1,
    email: 'ada@example.com',
    role,
  } as unknown as UserResponse
  return (
    <AuthContext.Provider
      value={{
        user,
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
