// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// The edit form of a DNS provider's detail page: name, description, active
// and record scope, kept in step with the provider while it is not being
// edited.

import { useEffect } from 'react'
import { useForm } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { z } from 'zod'
import type {
  DnsProviderResponse,
  UpdateDnsProviderRequest,
} from '@/api/client'
import {
  formatRecordScope,
  parseRecordScope,
  recordScopeSchema,
  sameRecordScope,
} from '@/lib/record-scope'

export const providerEditFormSchema = z.object({
  name: z.string().min(1, 'Name is required'),
  description: z.string().optional(),
  is_active: z.boolean(),
  record_scope: recordScopeSchema,
})

export type ProviderEditFormData = z.infer<typeof providerEditFormSchema>

type EditableProvider = Pick<
  DnsProviderResponse,
  'name' | 'description' | 'is_active' | 'record_scope'
>

export function providerEditValues(
  provider: EditableProvider | undefined
): ProviderEditFormData {
  return {
    name: provider?.name ?? '',
    description: provider?.description ?? '',
    is_active: provider?.is_active ?? true,
    record_scope: formatRecordScope(provider?.record_scope),
  }
}

/**
 * The form, reset to the provider whenever it changes while `editing` is
 * false. A refetch while it is open (window focus, a save in another tab)
 * leaves what is being typed alone; closing it discards a cancelled draft.
 */
export function useProviderEditForm(
  provider: EditableProvider | undefined,
  editing: boolean
) {
  const form = useForm<ProviderEditFormData>({
    resolver: zodResolver(providerEditFormSchema),
    defaultValues: providerEditValues(provider),
  })
  useEffect(() => {
    if (provider && !editing) form.reset(providerEditValues(provider))
  }, [provider, editing, form])
  return form
}

/**
 * The update a save sends. The record scope goes only when the draft differs
 * from the scope the dialog opened with (`openedScope`, the form's reset
 * baseline), never from the provider as refetched since: a scope set in
 * another tab while this dialog was open is not overwritten by a draft that
 * never touched it, and an edit of the name is not audited as a change of
 * what the provider may touch.
 */
export function providerUpdateBody(
  draft: ProviderEditFormData,
  openedScope: string | undefined
): UpdateDnsProviderRequest {
  const scope = parseRecordScope(draft.record_scope).entries
  const opened = parseRecordScope(openedScope ?? '').entries
  return {
    name: draft.name,
    description: draft.description,
    is_active: draft.is_active,
    record_scope: sameRecordScope(scope, opened) ? undefined : scope,
  }
}
