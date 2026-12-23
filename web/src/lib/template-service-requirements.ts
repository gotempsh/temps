// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { CreatableServiceTypeRoute } from '@/api/client/types.gen'
import { ADD_SERVICE_TYPES } from '@/lib/addServiceTypes'

export interface TemplateServiceReference {
  id: number
  name: string
  service_type: string
}

export interface TemplateServiceRequirement {
  key: string
  label: string
  serviceType?: CreatableServiceTypeRoute
  availableServices: TemplateServiceReference[]
  selectedServices: TemplateServiceReference[]
  isSatisfied: boolean
}

export interface DatabaseSelectionResult {
  selectedServiceIds: number[]
  conflictingService?: TemplateServiceReference
}

const SERVICE_TYPE_ALIASES: Record<string, string> = {
  postgresql: 'postgres',
  mysql: 'mariadb',
  object_storage: 's3',
  'object-storage': 's3',
  rustfs: 's3',
}

export function normalizeTemplateServiceType(serviceType: string): string {
  const normalized = serviceType.trim().toLowerCase()
  return SERVICE_TYPE_ALIASES[normalized] ?? normalized
}

/**
 * Toggle a database while keeping one provider per environment-variable
 * namespace. Two services of the same normalized type would both publish keys
 * such as POSTGRES_URL, leaving the winner dependent on backend query order.
 */
export function toggleDatabaseSelection(
  selectedServiceIds: number[],
  serviceId: number,
  availableServices: TemplateServiceReference[]
): DatabaseSelectionResult {
  if (selectedServiceIds.includes(serviceId)) {
    return {
      selectedServiceIds: selectedServiceIds.filter((id) => id !== serviceId),
    }
  }

  const serviceToSelect = availableServices.find(
    (service) => service.id === serviceId
  )
  if (!serviceToSelect) {
    return { selectedServiceIds }
  }

  const normalizedType = normalizeTemplateServiceType(
    serviceToSelect.service_type
  )
  const conflictingService = availableServices.find(
    (service) =>
      selectedServiceIds.includes(service.id) &&
      normalizeTemplateServiceType(service.service_type) === normalizedType
  )
  if (conflictingService) {
    return { selectedServiceIds, conflictingService }
  }

  return {
    selectedServiceIds: [...selectedServiceIds, serviceId],
  }
}

export interface CreatedDatabaseSelection {
  selectedServiceIds: number[]
  /** Selected databases of the same type the new one takes the place of. */
  replaced: TemplateServiceReference[]
}

/**
 * Select a database the user just created. It takes the place of any
 * selected database of the same type: the user created it for this project,
 * and two of one type would publish the same variables (see
 * `toggleDatabaseSelection`).
 */
export function selectCreatedDatabase(
  selectedServiceIds: number[],
  created: TemplateServiceReference,
  availableServices: TemplateServiceReference[]
): CreatedDatabaseSelection {
  const createdType = normalizeTemplateServiceType(created.service_type)
  const replaced = availableServices.filter(
    (service) =>
      service.id !== created.id &&
      selectedServiceIds.includes(service.id) &&
      normalizeTemplateServiceType(service.service_type) === createdType
  )
  const replacedIds = new Set(replaced.map((service) => service.id))
  const kept = selectedServiceIds.filter(
    (id) => id !== created.id && !replacedIds.has(id)
  )
  return { selectedServiceIds: [...kept, created.id], replaced }
}

export function getTemplateServiceRequirements(
  requiredServiceTypes: string[],
  availableServices: TemplateServiceReference[],
  selectedServiceIds: number[]
): TemplateServiceRequirement[] {
  const selectedIds = new Set(selectedServiceIds)
  const uniqueRequirements = Array.from(
    new Set(requiredServiceTypes.map(normalizeTemplateServiceType))
  ).filter(Boolean)

  return uniqueRequirements.map((key) => {
    const serviceOption = ADD_SERVICE_TYPES.find((option) => option.id === key)
    const matchingServices = availableServices.filter(
      (service) => normalizeTemplateServiceType(service.service_type) === key
    )
    const selectedServices = matchingServices.filter((service) =>
      selectedIds.has(service.id)
    )

    return {
      key,
      label: serviceOption?.name ?? key,
      serviceType: serviceOption?.id,
      availableServices: matchingServices,
      selectedServices,
      isSatisfied: selectedServices.length > 0,
    }
  })
}
