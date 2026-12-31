// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

const CONTAINER_TABS = ['logs', 'terminal', 'configuration'] as const

export type ContainerTab = (typeof CONTAINER_TABS)[number]

export function resolveContainerTab(value: string | null): ContainerTab {
  return CONTAINER_TABS.find((tab) => tab === value) ?? 'logs'
}
