// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getCloudflareProjectCapability,
  type CloudflareProjectCapability,
} from '@/api/client'
import { useQuery } from '@tanstack/react-query'
import type { DeliveryProviderChoiceValue } from './DeliveryProviderChoice'

export function useDeliveryProjectCapability() {
  return useQuery({
    queryKey: ['cloudflare-project-capability'],
    queryFn: async () => {
      const response = await getCloudflareProjectCapability()
      if (response.error || !response.data)
        throw new Error('Could not load Cloudflare availability')
      return response.data
    },
  })
}

/** The provider the server applies to a new project when no override is sent. */
export function defaultDeliveryChoice(
  capability: CloudflareProjectCapability | undefined
): DeliveryProviderChoiceValue {
  if (capability?.default_enabled) return 'cloudflare'
  if (capability?.bunny_default_enabled) return 'bunny'
  return 'none'
}

/**
 * Cloudflare DNS is connected and only the delivery profile is missing. A
 * Cloudflare profile has nothing to configure, so the project form can
 * offer to create it in place instead of sending the user away.
 */
export function onlyCloudflareProfileMissing(
  capability: CloudflareProjectCapability | undefined
): boolean {
  return (
    !!capability &&
    !capability.configured &&
    capability.setup_path === '/delivery-profiles'
  )
}

/**
 * The provider choice is locked while availability loads or failed to
 * load, and while the Cloudflare profile is being created: creating it
 * selects Cloudflare when it finishes, which must not overwrite a provider
 * the user picked in the meantime.
 */
export function deliveryChoiceLocked(state: {
  capabilityPending: boolean
  capabilityError: boolean
  creatingCloudflareProfile: boolean
}): boolean {
  return (
    state.capabilityPending ||
    state.capabilityError ||
    state.creatingCloudflareProfile
  )
}
