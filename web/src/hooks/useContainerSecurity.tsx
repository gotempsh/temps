// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  updateContainerSecurity,
  updateReadOnlyRoot,
  updateRefuseRootImages,
  type ContainerCapability,
  type ContainerSecurityResponse,
} from '@/api/client'
import { getContainerSecurityOptions } from '@/api/client/@tanstack/react-query.gen'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'

export interface ContainerSecurityChange {
  allowed: ContainerCapability[]
  /** The value the editor loaded; the save fails with 409 if it changed. */
  expected: ContainerCapability[]
  /** Required when the change allows a capability that was not allowed. */
  acknowledgeRisks: boolean
}

/** `current` with `capabilities` added, sorted and without duplicates. */
export function withCapabilities(
  current: readonly ContainerCapability[],
  capabilities: readonly ContainerCapability[]
): ContainerCapability[] {
  return [...new Set([...current, ...capabilities])].sort()
}

/** Whether every one of `capabilities` is already allowed. */
export function allowsAll(
  current: readonly ContainerCapability[],
  capabilities: readonly ContainerCapability[]
): boolean {
  return capabilities.every((capability) => current.includes(capability))
}

/**
 * The project's container security setting and a save that keeps the
 * server's answer in the cache. Widening may need recent MFA: callers pass a
 * rejected save to `handleSensitiveActionError` with a retry, and render
 * `verificationDialog`.
 */
export function useContainerSecurity(projectId: number) {
  const queryClient = useQueryClient()
  const options = getContainerSecurityOptions({ path: { id: projectId } })
  const query = useQuery(options)
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const save = useMutation({
    retry: false,
    mutationFn: async (
      change: ContainerSecurityChange
    ): Promise<ContainerSecurityResponse> => {
      const { data } = await updateContainerSecurity({
        path: { id: projectId },
        body: {
          allowed_capabilities: change.allowed,
          expected_allowed_capabilities: change.expected,
          acknowledge_risks: change.acknowledgeRisks,
        },
        throwOnError: true,
      })
      return data
    },
    onSuccess: async (data) => {
      // A read started before the save must not overwrite what it saved.
      await queryClient.cancelQueries({ queryKey: options.queryKey })
      // Only what this saved: the read-only root filesystem can have been
      // saved at the same time, and its answer can be the newer one.
      queryClient.setQueryData(options.queryKey, (old) => ({
        ...(old ?? data),
        allowed_capabilities: data.allowed_capabilities,
      }))
    },
    onError: (error) => {
      // A stale editor refreshes to the saved value before trying again.
      if ((error as { status?: number })?.status === 409) {
        void query.refetch()
      }
    },
  })
  return { query, save, handleSensitiveActionError, verificationDialog }
}

export interface ReadOnlyRootChange {
  /** Folders that stay writable; `null` is a writable root filesystem. */
  paths: string[] | null
  /** The value the editor loaded; the save fails with 409 if it changed. */
  expected: string[] | null
}

/** Saves the read-only root filesystem and keeps the answer in the cache. */
export function useSaveReadOnlyRoot(projectId: number) {
  const queryClient = useQueryClient()
  const options = getContainerSecurityOptions({ path: { id: projectId } })
  const { queryKey } = options
  const save = useMutation({
    retry: false,
    mutationFn: async (
      change: ReadOnlyRootChange
    ): Promise<ContainerSecurityResponse> => {
      const { data } = await updateReadOnlyRoot({
        path: { id: projectId },
        body: {
          writable_paths: change.paths,
          expected_writable_paths: change.expected,
        },
        throwOnError: true,
      })
      return data
    },
    onSuccess: async (data) => {
      await queryClient.cancelQueries({ queryKey })
      queryClient.setQueryData(queryKey, (old) => ({
        ...(old ?? data),
        read_only_root_paths: data.read_only_root_paths,
      }))
    },
  })
  /**
   * The setting as the server has it now, after a save it refused.
   * `undefined` when it could not be read, never an older copy.
   */
  const reload = () =>
    queryClient
      .fetchQuery({ ...options, staleTime: 0 })
      .catch((): undefined => undefined)
  return { save, reload }
}

/** Saves whether root images are refused and keeps the answer in the cache. */
export function useSaveRefuseRootImages(projectId: number) {
  const queryClient = useQueryClient()
  const { queryKey } = getContainerSecurityOptions({ path: { id: projectId } })
  return useMutation({
    retry: false,
    mutationFn: async (
      refuse_root_images: boolean
    ): Promise<ContainerSecurityResponse> => {
      const { data } = await updateRefuseRootImages({
        path: { id: projectId },
        body: { refuse_root_images },
        throwOnError: true,
      })
      return data
    },
    onSuccess: async (data) => {
      await queryClient.cancelQueries({ queryKey })
      queryClient.setQueryData(queryKey, (old) => ({
        ...(old ?? data),
        refuse_root_images: data.refuse_root_images,
      }))
    },
  })
}
