// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { createDeliveryProfile } from '@/api/client'
import { Button } from '@/components/ui/button'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Loader2 } from 'lucide-react'
import { Link } from 'react-router'
import { toast } from 'sonner'
import {
  defaultDeliveryChoice,
  deliveryChoiceLocked,
  onlyCloudflareProfileMissing,
  useDeliveryProjectCapability,
} from './delivery-capability'
import { deliveryError, requireDeliveryData } from './delivery-errors'
import { DELIVERY_PROFILES_QUERY_ROOT } from './delivery-queries'
import {
  DeliveryProviderChoice,
  type DeliveryProviderChoiceValue,
} from './DeliveryProviderChoice'

/** An omitted override lets the server apply the current future-project default. */
export function DeliveryProjectOption({
  value,
  onChange,
}: {
  value: DeliveryProviderChoiceValue | undefined
  onChange: (value: DeliveryProviderChoiceValue) => void
}) {
  const queryClient = useQueryClient()
  const capability = useDeliveryProjectCapability()
  const selected = value ?? defaultDeliveryChoice(capability.data)
  const canCreateCloudflareProfile = onlyCloudflareProfileMissing(
    capability.data
  )
  // A Cloudflare profile has no settings of its own (zone access comes from
  // the connected DNS provider), so creating it is one explicit click here.
  const createCloudflareProfile = useMutation({
    mutationFn: async () =>
      requireDeliveryData(
        await createDeliveryProfile({
          body: { name: 'Cloudflare', provider_kind: 'cloudflare' },
        })
      ),
    onSuccess: async () => {
      await queryClient.invalidateQueries({
        queryKey: ['cloudflare-project-capability'],
      })
      queryClient.invalidateQueries({
        queryKey: [DELIVERY_PROFILES_QUERY_ROOT],
      })
      onChange('cloudflare')
      toast.success('Cloudflare delivery profile created and selected')
    },
    onError: (error: Error) =>
      toast.error(
        `Could not create the Cloudflare delivery profile: ${deliveryError(error)}`
      ),
  })
  return (
    <div className="space-y-3">
      <div>
        <p className="font-medium">Delivery provider</p>
        <p className="text-sm text-muted-foreground">
          Choose the default for this project. You can change it later in
          Domains; existing domain bindings keep their applied configuration.
        </p>
        {canCreateCloudflareProfile ? (
          <div className="mt-1 flex flex-col gap-2 text-sm text-muted-foreground sm:flex-row sm:items-center">
            <span>
              Cloudflare DNS is connected. Cloudflare delivery also needs a
              delivery profile, which has nothing else to configure.
            </span>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={createCloudflareProfile.isPending}
              onClick={() => createCloudflareProfile.mutate()}
            >
              {createCloudflareProfile.isPending && (
                <Loader2 className="mr-2 h-3 w-3 animate-spin" />
              )}
              Create Cloudflare profile
            </Button>
          </div>
        ) : (
          !capability.data?.configured &&
          capability.data?.reason && (
            <p className="text-sm text-muted-foreground">
              {capability.data.reason}{' '}
              <Link
                to={capability.data.setup_path ?? '/delivery-profiles'}
                className="underline"
              >
                Set up Cloudflare
              </Link>
            </p>
          )
        )}
        {!capability.data?.bunny_configured &&
          capability.data?.bunny_reason && (
            <p className="text-sm text-muted-foreground">
              {capability.data.bunny_reason}{' '}
              <Link to="/delivery-profiles" className="underline">
                Set up bunny.net
              </Link>
            </p>
          )}
        {capability.isError && (
          <p className="text-sm text-destructive">
            Could not load delivery availability.
          </p>
        )}
      </div>
      <DeliveryProviderChoice
        value={selected}
        onChange={onChange}
        cloudflareConfigured={capability.data?.configured ?? false}
        cloudflareHint={
          canCreateCloudflareProfile
            ? 'DNS connected. Create the profile above to use it.'
            : undefined
        }
        bunnyConfigured={capability.data?.bunny_configured ?? false}
        disabled={deliveryChoiceLocked({
          capabilityPending: capability.isPending,
          capabilityError: capability.isError,
          creatingCloudflareProfile: createCloudflareProfile.isPending,
        })}
      />
    </div>
  )
}
