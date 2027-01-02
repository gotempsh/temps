// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { LucideIcon } from 'lucide-react'
import type { ReactNode } from 'react'

/** One value an enum or number field can take. */
export type FilterOption = {
  value: string
  /** Defaults to `value`. */
  label?: string
  /** Right-aligned and compact ("12.3k") in the editor. */
  count?: number
  /** A flag, a provider logo, a service icon. */
  icon?: ReactNode
  /** Extra words the type-ahead matches. */
  keywords?: readonly string[]
  /** A sub-heading inside the editor ("Server error (5xx)"). */
  group?: string
}

type FieldBase = {
  /** Key in `FilterValues`; also the URL parameter unless `param` is set. */
  id: string
  /** Sentence case: "Response time". */
  label: string
  /** Must be listed in the schema's `groups`. */
  group: string
  /** Extra type-ahead words: `['ua']` for "User agent". */
  keywords?: readonly string[]
  /** Identifiers, IPs, paths: shown in a monospace face. */
  mono?: boolean
  /** Field ids cleared whenever this one changes. */
  resets?: readonly string[]
}

export type TextOperator = 'is' | 'contains' | 'is_not' | 'not_contains'

export type EnumField = FieldBase & {
  kind: 'enum'
  param?: string
  /** Static options. Omit when the page passes `optionSources[id]`. */
  options?: readonly FilterOption[]
  /** Repeated URL parameter; only when the endpoint takes several values. */
  multiple?: boolean
  /** Offers `Use "<typed>"` for a value missing from the options. */
  allowCustom?: boolean
  /** The value is a positive integer id (a service, an environment). */
  integer?: boolean
}

export type TextField = FieldBase & {
  kind: 'text'
  /** Operator -> URL parameter, in display order. */
  operators: Partial<Record<TextOperator, string>>
  placeholder?: string
}

/** Integer-valued: every number parameter the console filters on is one. */
export type NumberField = FieldBase & {
  kind: 'number'
  param?: string
  min?: number
  max?: number
  /** Common values offered under the input. */
  options?: readonly FilterOption[]
  placeholder?: string
}

export type NumberRangeField = FieldBase & {
  kind: 'number-range'
  minParam: string
  maxParam: string
  /** The first is the API's unit, with factor 1. */
  units: readonly { label: string; factor: number }[]
}

export type BooleanField = FieldBase & {
  kind: 'boolean'
  param?: string
  trueLabel: string
  falseLabel: string
}

export type FlagField = FieldBase & {
  kind: 'flag'
  param?: string
  /** The URL value meaning "on". Defaults to `"true"`. */
  onValue?: string
  /** Chip text; defaults to `label`. */
  activeLabel?: string
}

export type FilterField =
  | EnumField
  | TextField
  | NumberField
  | NumberRangeField
  | BooleanField
  | FlagField

export type FilterKind = FilterField['kind']

export type TextValue = { op: TextOperator; value: string }
export type RangeValue = { min?: number; max?: number }

/** What a field of each kind holds. */
export type FilterValue<F extends FilterField = FilterField> = F extends {
  kind: 'enum'
}
  ? F extends { multiple: true }
    ? string[]
    : string
  : F extends { kind: 'text' }
    ? TextValue
    : F extends { kind: 'number' }
      ? number
      : F extends { kind: 'number-range' }
        ? RangeValue
        : F extends { kind: 'boolean' }
          ? boolean
          : F extends { kind: 'flag' }
            ? true
            : never

/** Any value a field can hold, before it is narrowed by kind. */
export type AnyFilterValue =
  string | string[] | number | boolean | TextValue | RangeValue

export type FilterValues<Fields extends readonly FilterField[]> = {
  [F in Fields[number] as F['id']]?: FilterValue<F>
}

export type FilterPreset<Id extends string = string> = {
  id: string
  label: string
  icon?: LucideIcon
  /** Tooltip: the longer explanation a label of one to three words leaves out. */
  title?: string
  field: Id
  value: AnyFilterValue
}

export type FilterSearch<Id extends string = string> = {
  field: Id
  operator: TextOperator
  placeholder: string
  /** The longest text the endpoint accepts; the box stops there. */
  maxLength?: number
}

export type FilterSchema<
  Fields extends readonly FilterField[] = readonly FilterField[],
> = {
  readonly fields: Fields
  readonly groups: readonly string[]
  readonly presets: readonly FilterPreset<Fields[number]['id']>[]
  readonly search?: FilterSearch<Fields[number]['id']>
  /** Field lookup by id. */
  readonly byId: ReadonlyMap<string, Fields[number]>
}

/** Options a page's own query provides for a field, keyed by field id. */
export type FilterOptionSource = {
  options?: readonly FilterOption[]
  isLoading?: boolean
  isError?: boolean
  onRetry?: () => void
  /**
   * Called with the typed text when the page can search its options on the
   * server, because `options` holds only the first page of them. The list
   * keeps filtering what it has while the answer loads.
   */
  onSearch?: (query: string) => void
}

/** How the bar shows an active filter: a chip, a pressed preset, or the search box. */
export type FilterShownBy = 'chip' | 'preset' | 'search'

export type ActiveFilter = {
  field: FilterField
  value: AnyFilterValue
  /** Chip text, split so the label and the value can be styled apart. */
  text: ChipText
  shownBy: FilterShownBy
}

export type ChipText = {
  /** "Country:", "Path is", "Response time"; empty for booleans and flags. */
  prefix: string
  /** "Spain", "/api/orders", "≥ 500 ms", "Bots only". */
  value: string
}
