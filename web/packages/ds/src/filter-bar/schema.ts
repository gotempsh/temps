// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// A cycle with `codec.ts`, which needs `fieldParams`: both sides only call
// each other's function declarations, never at import time.
import { normalizeValue, sameValue } from './codec'
import type {
  AnyFilterValue,
  FilterField,
  FilterPreset,
  FilterSchema,
  FilterSearch,
} from './types'

/** Presets are a shortcut for the commonest narrowing, never a second filter UI. */
export const MAX_PRESETS = 3

/** Every URL parameter a field reads and writes. */
export function fieldParams(field: FilterField): string[] {
  switch (field.kind) {
    case 'text':
      return Object.values(field.operators).filter(
        (param): param is string => typeof param === 'string'
      )
    case 'number-range':
      return [field.minParam, field.maxParam]
    case 'enum':
    case 'number':
    case 'boolean':
    case 'flag':
      return [field.param ?? field.id]
  }
}

/**
 * Validates and freezes a filter schema. Throws on a programming error (a
 * duplicate id, two fields claiming one URL parameter, an unknown group, a
 * preset or search naming an unknown field, more than three presets), so a
 * page's schema test fails instead of the page misbehaving.
 */
export function defineFilters<
  const Fields extends readonly FilterField[],
>(config: {
  fields: Fields
  groups: readonly string[]
  presets?: readonly FilterPreset<Fields[number]['id']>[]
  search?: FilterSearch<Fields[number]['id']>
}): FilterSchema<Fields> {
  const { fields, groups, presets = [], search } = config
  const byId = new Map<string, Fields[number]>()
  const owners = new Map<string, string>()
  for (const field of fields) {
    if (byId.has(field.id)) {
      throw new Error(`defineFilters: duplicate field id "${field.id}"`)
    }
    byId.set(field.id, field)
    if (!groups.includes(field.group)) {
      throw new Error(
        `defineFilters: field "${field.id}" names group "${field.group}", which is not in groups`
      )
    }
    const params = fieldParams(field)
    if (params.length === 0) {
      throw new Error(
        `defineFilters: field "${field.id}" owns no URL parameter`
      )
    }
    if (field.kind === 'number-range' && field.units.length === 0) {
      throw new Error(`defineFilters: field "${field.id}" declares no unit`)
    }
    if (field.kind === 'number-range' && field.units[0].factor !== 1) {
      throw new Error(
        `defineFilters: the first unit of "${field.id}" must be the API's own (factor 1)`
      )
    }
    for (const param of params) {
      const owner = owners.get(param)
      if (owner !== undefined) {
        throw new Error(
          `defineFilters: fields "${owner}" and "${field.id}" both claim URL parameter "${param}"`
        )
      }
      owners.set(param, field.id)
    }
  }
  for (const field of fields) {
    for (const reset of field.resets ?? []) {
      if (!byId.has(reset)) {
        throw new Error(
          `defineFilters: field "${field.id}" resets unknown field "${reset}"`
        )
      }
    }
  }
  if (presets.length > MAX_PRESETS) {
    throw new Error(
      `defineFilters: ${presets.length} presets; at most ${MAX_PRESETS} are allowed`
    )
  }
  const presetIds = new Set<string>()
  for (const preset of presets) {
    if (presetIds.has(preset.id)) {
      throw new Error(`defineFilters: duplicate preset id "${preset.id}"`)
    }
    presetIds.add(preset.id)
    const field = byId.get(preset.field)
    if (!field) {
      throw new Error(
        `defineFilters: preset "${preset.id}" names unknown field "${preset.field}"`
      )
    }
    if (!presetValueFits(field, preset.value)) {
      throw new Error(
        `defineFilters: preset "${preset.id}" holds a value field "${field.id}" (${field.kind}) cannot take`
      )
    }
  }
  if (search) {
    const field = byId.get(search.field)
    if (!field) {
      throw new Error(
        `defineFilters: search names unknown field "${search.field}"`
      )
    }
    if (field.kind !== 'text' || !field.operators[search.operator]) {
      throw new Error(
        `defineFilters: search field "${search.field}" must be a text field with the "${search.operator}" operator`
      )
    }
  }
  return Object.freeze({
    fields,
    groups,
    presets,
    search,
    byId,
  })
}

/**
 * A preset's value is the right shape for its field and survives the codec
 * unchanged: an enum value outside its options, or a number outside its
 * bounds, would be dropped on write and the preset would never turn on.
 */
function presetValueFits(field: FilterField, value: AnyFilterValue): boolean {
  if (!presetShapeFits(field, value)) return false
  return sameValue(normalizeValue(field, value), value)
}

function presetShapeFits(field: FilterField, value: AnyFilterValue): boolean {
  switch (field.kind) {
    case 'enum':
      return field.multiple ? Array.isArray(value) : typeof value === 'string'
    case 'text':
      return (
        typeof value === 'object' &&
        !Array.isArray(value) &&
        'op' in value &&
        !!field.operators[value.op]
      )
    case 'number':
      return typeof value === 'number'
    case 'number-range':
      return (
        typeof value === 'object' && !Array.isArray(value) && !('op' in value)
      )
    case 'boolean':
      return typeof value === 'boolean'
    case 'flag':
      return value === true
  }
}
