// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// The record scope of a DNS provider, where it is added or edited: which
// domains Temps may touch through it ("delegated subdomain").

import type { Control, FieldPath, FieldValues } from 'react-hook-form'
import {
  FormControl,
  FormDescription,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'

export function RecordScopeField<T extends FieldValues>({
  control,
  unsupportedReason,
}: {
  /** A form with a `record_scope` text field (`recordScopeSchema`). */
  control: Control<T>
  /** Why this provider cannot be scoped (`recordScopeUnsupportedReason`). */
  unsupportedReason?: string
}) {
  if (unsupportedReason) {
    return (
      <div className="space-y-1">
        <p className="text-sm font-medium">Only manage records under</p>
        <p className="text-sm text-muted-foreground">{unsupportedReason}</p>
      </div>
    )
  }
  return (
    <FormField
      control={control}
      name={'record_scope' as FieldPath<T>}
      render={({ field }) => (
        <FormItem>
          <FormLabel>
            Only manage records under
            <span className="ml-1 font-normal text-muted-foreground">
              (optional)
            </span>
          </FormLabel>
          <FormControl>
            <Input
              autoComplete="off"
              placeholder="apps.example.com"
              {...field}
              value={field.value ?? ''}
            />
          </FormControl>
          <FormDescription>
            With apps.example.com, Temps writes myapp.apps.example.com and its
            certificates&apos; records, and never adds, changes or removes
            anything else in example.com. Separate domains with commas; leave
            empty to manage every record in the zones.
          </FormDescription>
          <FormMessage />
        </FormItem>
      )}
    />
  )
}
