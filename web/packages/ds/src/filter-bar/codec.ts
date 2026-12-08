// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { fieldParams } from './schema'
import type {
  AnyFilterValue,
  EnumField,
  FilterField,
  FilterSchema,
  FilterValues,
  RangeValue,
  TextOperator,
  TextValue,
} from './types'

/** Every URL parameter the schema owns, in field order. */
export function filterParams(schema: FilterSchema): string[] {
  return schema.fields.flatMap(fieldParams)
}

const INTEGER = /^-?\d+$/

function parseInteger(raw: string | null | undefined): number | undefined {
  const text = raw?.trim()
  if (!text || !INTEGER.test(text)) return undefined
  const value = Number(text)
  return Number.isSafeInteger(value) ? value : undefined
}

function enumValueFits(field: EnumField, value: string): boolean {
  if (field.integer) {
    const id = parseInteger(value)
    return id !== undefined && id > 0
  }
  if (field.allowCustom || !field.options) return true
  return field.options.some((option) => option.value === value)
}

function inBounds(value: number, min?: number, max?: number) {
  return (
    (min === undefined || value >= min) && (max === undefined || value <= max)
  )
}

/**
 * The value a field may hold, or `undefined` when it is empty or invalid. The
 * single place a value is checked, so the URL, the chip and the request never
 * disagree: whatever fails here is neither shown nor sent.
 */
export function normalizeValue(
  field: FilterField,
  value: unknown
): AnyFilterValue | undefined {
  if (value === undefined || value === null) return undefined
  switch (field.kind) {
    case 'enum': {
      if (field.multiple) {
        const list = (Array.isArray(value) ? value : [value])
          .filter((item): item is string => typeof item === 'string')
          .map((item) => item.trim())
          .filter((item) => item && enumValueFits(field, item))
        const unique = [...new Set(list)]
        return unique.length > 0 ? unique : undefined
      }
      if (typeof value !== 'string') return undefined
      const text = value.trim()
      return text && enumValueFits(field, text) ? text : undefined
    }
    case 'text': {
      if (typeof value !== 'object' || Array.isArray(value)) return undefined
      const { op, value: text } = value as Partial<TextValue>
      if (!op || !field.operators[op] || typeof text !== 'string')
        return undefined
      // Kept as typed: trimming would fight the search box's draft, which
      // must match the URL once the pause has passed.
      return text.trim() ? { op, value: text } : undefined
    }
    case 'number': {
      if (typeof value !== 'number' || !Number.isSafeInteger(value))
        return undefined
      return inBounds(value, field.min, field.max) ? value : undefined
    }
    case 'number-range': {
      if (typeof value !== 'object' || Array.isArray(value)) return undefined
      const { min, max } = value as RangeValue
      const valid = (n: unknown): n is number =>
        typeof n === 'number' && Number.isSafeInteger(n) && n >= 0
      const range: RangeValue = {}
      if (valid(min)) range.min = min
      if (valid(max)) range.max = max
      if (range.min === undefined && range.max === undefined) return undefined
      if (
        range.min !== undefined &&
        range.max !== undefined &&
        range.min > range.max
      )
        return undefined
      return range
    }
    case 'boolean':
      return typeof value === 'boolean' ? value : undefined
    case 'flag':
      return value === true ? true : undefined
  }
}

function readField(
  field: FilterField,
  params: URLSearchParams
): AnyFilterValue | undefined {
  switch (field.kind) {
    case 'enum': {
      const param = field.param ?? field.id
      return normalizeValue(
        field,
        field.multiple ? params.getAll(param) : params.get(param)
      )
    }
    case 'text': {
      // The first operator present, in declared order, wins; the request
      // uses only that one and the next write drops the others.
      for (const [op, param] of Object.entries(field.operators)) {
        if (!param) continue
        const value = normalizeValue(field, {
          op: op as TextOperator,
          value: params.get(param) ?? '',
        })
        if (value !== undefined) return value
      }
      return undefined
    }
    case 'number':
      return normalizeValue(
        field,
        parseInteger(params.get(field.param ?? field.id))
      )
    case 'number-range':
      return normalizeValue(field, {
        min: parseInteger(params.get(field.minParam)),
        max: parseInteger(params.get(field.maxParam)),
      })
    case 'boolean': {
      const raw = params.get(field.param ?? field.id)
      return raw === 'true' ? true : raw === 'false' ? false : undefined
    }
    case 'flag':
      return params.get(field.param ?? field.id) === (field.onValue ?? 'true')
        ? true
        : undefined
  }
}

/** Reads every field from the URL. Never throws: an invalid value is dropped. */
export function parseFilters<Fields extends readonly FilterField[]>(
  schema: FilterSchema<Fields>,
  params: URLSearchParams
): FilterValues<Fields> {
  const values: Record<string, AnyFilterValue> = {}
  for (const field of schema.fields) {
    const value = readField(field, params)
    if (value !== undefined) values[field.id] = value
  }
  return values as FilterValues<Fields>
}

/**
 * A copy of `params` with every parameter the schema owns replaced by
 * `values`. Parameters the schema does not own (paging, sorting, columns, the
 * time range) pass through untouched.
 */
export function writeFilters<Fields extends readonly FilterField[]>(
  schema: FilterSchema<Fields>,
  params: URLSearchParams,
  values: FilterValues<Fields>
): URLSearchParams {
  const next = new URLSearchParams(params)
  for (const param of filterParams(schema)) next.delete(param)
  const record = values as Record<string, unknown>
  for (const field of schema.fields) {
    const value = normalizeValue(field, record[field.id])
    if (value === undefined) continue
    switch (field.kind) {
      case 'enum': {
        const param = field.param ?? field.id
        for (const item of Array.isArray(value) ? value : [value as string]) {
          next.append(param, item)
        }
        break
      }
      case 'text': {
        const { op, value: text } = value as TextValue
        next.set(field.operators[op]!, text)
        break
      }
      case 'number':
        next.set(field.param ?? field.id, String(value))
        break
      case 'number-range': {
        const { min, max } = value as RangeValue
        if (min !== undefined) next.set(field.minParam, String(min))
        if (max !== undefined) next.set(field.maxParam, String(max))
        break
      }
      case 'boolean':
        next.set(field.param ?? field.id, String(value))
        break
      case 'flag':
        next.set(field.param ?? field.id, field.onValue ?? 'true')
        break
    }
  }
  return next
}

export type FilterQueryValue = string | number | boolean | string[] | number[]

/**
 * The request parameters for `values`, typed for the SDK: integers as numbers,
 * booleans as booleans, repeated enums as arrays. Keys are the URL names; a
 * page whose API names differ maps them itself.
 */
export function toQuery<Fields extends readonly FilterField[]>(
  schema: FilterSchema<Fields>,
  values: FilterValues<Fields>
): Record<string, FilterQueryValue> {
  const query: Record<string, FilterQueryValue> = {}
  const record = values as Record<string, unknown>
  for (const field of schema.fields) {
    const value = normalizeValue(field, record[field.id])
    if (value === undefined) continue
    switch (field.kind) {
      case 'enum': {
        const param = field.param ?? field.id
        if (Array.isArray(value)) {
          query[param] = field.integer ? value.map(Number) : value
        } else {
          query[param] = field.integer ? Number(value) : (value as string)
        }
        break
      }
      case 'text': {
        const { op, value: text } = value as TextValue
        query[field.operators[op]!] = text
        break
      }
      case 'number':
        query[field.param ?? field.id] = value as number
        break
      case 'number-range': {
        const { min, max } = value as RangeValue
        if (min !== undefined) query[field.minParam] = min
        if (max !== undefined) query[field.maxParam] = max
        break
      }
      case 'boolean':
        query[field.param ?? field.id] = value as boolean
        break
      case 'flag': {
        const on = field.onValue ?? 'true'
        query[field.param ?? field.id] = on === 'true' ? true : on
        break
      }
    }
  }
  return query
}

/** Structural equality for filter values (a preset against the current value). */
export function sameValue(a: unknown, b: unknown): boolean {
  if (a === b) return true
  if (Array.isArray(a) && Array.isArray(b)) {
    return a.length === b.length && a.every((item, i) => item === b[i])
  }
  if (a && b && typeof a === 'object' && typeof b === 'object') {
    const keys = new Set([...Object.keys(a), ...Object.keys(b)])
    for (const key of keys) {
      const left = (a as Record<string, unknown>)[key]
      const right = (b as Record<string, unknown>)[key]
      if (left !== right) return false
    }
    return true
  }
  return false
}
