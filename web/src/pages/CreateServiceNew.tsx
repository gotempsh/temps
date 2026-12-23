// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { createAndLinkDescription } from '@/lib/service-link-copy'
import {
  adminListNodesOptions,
  createServiceMutation,
  startRestoreMutation,
  listS3SourcesOptions,
  getProjectOptions,
  getProviderMetadataOptions,
  getProvidersMetadataOptions,
  getServiceTypeParametersOptions,
} from '@/api/client/@tanstack/react-query.gen'
import {
  ClusterMemberRequest,
  CreatableServiceTypeRoute,
  NodeInfoResponse,
  ServiceTypeRoute,
  SourceBackupEntry,
} from '@/api/client/types.gen'
import { PageHeader } from '@/components/layout/PageContainer'
import { usePageTitle } from '@/hooks/usePageTitle'
import { Button } from '@/components/ui/button'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import {
  JsonSchemaForm,
  type SubmittedValue,
} from '@/components/forms/JsonSchemaForm'
import { envOverridesUnavailableReason } from '@/components/storage/edit-service-payload'
import { useServiceTypePreset } from '@/components/forms/ServiceTypePresets'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { RadioGroup, RadioGroupItem } from '@/components/ui/radio-group'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { serviceCreationDefaults } from '@/lib/service-creation-defaults'
import { handleServiceCreateError } from '@/lib/service-create-error'
import { placementNeedsClusterDns } from '@/lib/cluster-dns'
import {
  CONTROL_PLANE_PLACEMENT,
  clusterPlacementAvailable,
  placementNodeId,
  standalonePlacement,
} from '@/lib/service-placement'
import { useNodeCapability } from '@/hooks/useNodeCapability'
import { ClusterDnsOffNotice } from '@/components/settings/ClusterDnsOffNotice'
import {
  serviceCreateHref,
  serviceProjectId,
  serviceProjectLink,
} from '@/lib/service-project-link'
import {
  keepPreviousData,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import {
  ArchiveRestore,
  ArrowLeft,
  CheckCircle2,
  Database,
  Link2,
  Plus,
  Server,
  Trash2,
} from 'lucide-react'
import { type ReactNode, useEffect, useMemo, useRef, useState } from 'react'
import { Link, useNavigate, useSearchParams } from 'react-router'
import { toast } from 'sonner'
import { creationBackupHref } from '@/lib/creation-backup-schedule'
import { CreationBackupSetup } from '@/components/storage/CreationBackupSetup'
import { CreationBackupSource } from '@/components/storage/CreationBackupSource'
import {
  createFromBackupRestore,
  restoreRunHref,
  restoreSelectionHref,
} from '@/lib/create-from-backup'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { restoreRunQuery } from '@/pages/service-restore/restore-queries'
import { restoreRequestFailure } from '@/pages/service-restore/restore-state'

/** Service types that support HA cluster topology */
const CLUSTER_SERVICE_TYPES: ServiceTypeRoute[] = ['postgres']
const CREATABLE_SERVICE_TYPES: CreatableServiceTypeRoute[] = [
  'mariadb',
  'mongodb',
  'postgres',
  'redis',
  's3',
  'kv',
  'blob',
  'rustfs',
]

/** Cluster roles the operator chooses at provisioning time.
 *
 * "Primary" used to be in this list, but pg_auto_failover *elects* the
 * primary at runtime — the operator doesn't pick one. Storing one row
 * as `primary` produced lag bugs after every failover (UI showed two
 * primaries until the reconciler caught up). The new model: every data
 * node is a `replica` at config time, and the live primary comes from
 * the monitor's FSM state (`live_state` on `ServiceMemberInfo`).
 */
/** Service types a new service can be restored into from a backup. */
const RESTORABLE_SERVICE_TYPES: CreatableServiceTypeRoute[] = [
  'mariadb',
  'mongodb',
  'postgres',
  'redis',
  's3',
  'blob',
  'rustfs',
]

type StartFrom = 'empty' | 'backup'

/** A service created to restore `backup` from storage source `sourceId` into. */
interface RestoreTarget {
  id: number
  name: string
  backup: SourceBackupEntry
  sourceId: number
}

const DEFAULT_CLUSTER_ROLES: Record<string, string[]> = {
  postgres: ['monitor', 'replica'],
}

const ROLE_DESCRIPTIONS: Record<string, string> = {
  monitor: 'pg_auto_failover monitor — coordinates failover',
  replica: 'Data node — pg_auto_failover elects one as primary at runtime',
}

function ClusterMemberConfig({
  members,
  onMembersChange,
  nodes,
  serviceType,
}: {
  members: ClusterMemberRequest[]
  onMembersChange: (members: ClusterMemberRequest[]) => void
  nodes: NodeInfoResponse[]
  serviceType: string
}) {
  const roles = DEFAULT_CLUSTER_ROLES[serviceType] || []

  const addMember = () => {
    // First member is the singleton monitor; everything after is a
    // replica (one of which pg_auto_failover will elect as primary).
    const hasMonitor = members.some((m) => m.role === 'monitor')
    const defaultRole = hasMonitor ? 'replica' : 'monitor'
    onMembersChange([...members, { role: defaultRole, node_id: null }])
  }

  const removeMember = (index: number) => {
    onMembersChange(members.filter((_, i) => i !== index))
  }

  const updateMember = (
    index: number,
    field: keyof ClusterMemberRequest,
    value: string | number | null
  ) => {
    const updated = [...members]
    if (field === 'node_id') {
      updated[index] = {
        ...updated[index],
        node_id: value === null ? null : Number(value),
      }
    } else {
      updated[index] = { ...updated[index], [field]: value as string }
    }
    onMembersChange(updated)
  }

  // Validation: a viable HA cluster needs the monitor + at least 2
  // replicas. With only one replica there's nothing for failover to
  // promote to.
  const hasMonitor = members.some((m) => m.role === 'monitor')
  const replicaCount = members.filter((m) => m.role === 'replica').length
  const hasEnoughReplicas = replicaCount >= 2
  const allHaveNodes = members.every((m) => m.node_id !== null)

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between">
        <div>
          <Label>Cluster members</Label>
          <p className="text-sm text-muted-foreground">
            Assign each member to a different node for true HA
          </p>
        </div>
        <Button type="button" variant="outline" size="sm" onClick={addMember}>
          <Plus className="h-4 w-4 mr-1" />
          Add member
        </Button>
      </div>

      {members.length === 0 && (
        <div className="text-sm text-muted-foreground text-center py-4 border border-dashed rounded-md">
          No members configured. Add a monitor and at least two replicas
          (pg_auto_failover elects one as primary at runtime).
        </div>
      )}

      <div className="space-y-3">
        {members.map((member, index) => (
          <div
            key={index}
            className="flex items-start gap-3 p-3 border rounded-lg bg-muted/30"
          >
            <div className="flex items-center justify-center h-8 w-8 rounded-full bg-primary/10 text-primary text-xs font-medium flex-shrink-0 mt-1">
              {index + 1}
            </div>

            <div className="flex-1 grid grid-cols-1 sm:grid-cols-2 gap-3">
              <div className="space-y-1.5">
                <Label className="text-xs">Role</Label>
                <Select
                  value={member.role}
                  onValueChange={(v) => updateMember(index, 'role', v)}
                >
                  <SelectTrigger>
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {roles.map((role) => (
                      <SelectItem key={role} value={role}>
                        <span className="capitalize">{role}</span>
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                {ROLE_DESCRIPTIONS[member.role] && (
                  <p className="text-xs text-muted-foreground">
                    {ROLE_DESCRIPTIONS[member.role]}
                  </p>
                )}
              </div>

              <div className="space-y-1.5">
                <Label className="text-xs">Node</Label>
                <Select
                  value={
                    member.node_id !== null && member.node_id !== undefined
                      ? String(member.node_id)
                      : 'control-plane'
                  }
                  onValueChange={(v) =>
                    updateMember(
                      index,
                      'node_id',
                      v === 'control-plane' ? null : Number(v)
                    )
                  }
                >
                  <SelectTrigger>
                    <SelectValue placeholder="Select node..." />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="control-plane">
                      <div className="flex items-center gap-2">
                        <Server className="h-3 w-3" />
                        Control plane
                      </div>
                    </SelectItem>
                    {nodes.map((node) => (
                      <SelectItem key={node.id} value={String(node.id)}>
                        <div className="flex items-center gap-2">
                          <Server className="h-3 w-3" />
                          {node.name}
                          <span className="text-muted-foreground text-xs">
                            ({node.private_address})
                          </span>
                        </div>
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
            </div>

            <Button
              aria-label="Remove member"
              type="button"
              variant="ghost"
              size="icon"
              className="h-8 w-8 flex-shrink-0 mt-1 text-muted-foreground hover:text-destructive"
              onClick={() => removeMember(index)}
            >
              <Trash2 className="h-4 w-4" />
            </Button>
          </div>
        ))}
      </div>

      {members.length > 0 && (!hasMonitor || !hasEnoughReplicas) && (
        <div className="rounded-lg border border-amber-500/20 bg-amber-500/10 p-3 text-sm text-amber-800 dark:text-amber-200">
          A PostgreSQL cluster requires at least:{' '}
          <span
            className={hasMonitor ? 'line-through opacity-50' : 'font-medium'}
          >
            1 monitor
          </span>
          ,{' '}
          <span
            className={
              hasEnoughReplicas ? 'line-through opacity-50' : 'font-medium'
            }
          >
            2 replicas
          </span>{' '}
          (pg_auto_failover elects one as primary at runtime).
        </div>
      )}

      {hasMonitor && hasEnoughReplicas && !allHaveNodes && (
        <div className="rounded-lg border border-amber-500/20 bg-amber-500/10 p-3 text-sm text-amber-800 dark:text-amber-200">
          For true high availability, assign each member to a different node.
          Members on the control plane share the same machine.
        </div>
      )}

      {hasMonitor && hasEnoughReplicas && allHaveNodes && (
        <div className="rounded-lg border border-emerald-500/20 bg-emerald-500/10 p-3 text-sm text-emerald-800 dark:text-emerald-200">
          Cluster configuration looks good. Members will communicate via their
          private addresses.
        </div>
      )}
    </div>
  )
}

export function CreateService() {
  usePageTitle('Create database')
  const navigate = useNavigate()
  const [backupDestination, setBackupDestination] = useState('later')
  const destinations = useQuery({ ...listS3SourcesOptions(), retry: false })
  const [searchParams] = useSearchParams()
  const queryClient = useQueryClient()
  const requestedServiceType = searchParams.get('type')
  const projectId = serviceProjectId(searchParams.get('project_id'))
  const serviceType = CREATABLE_SERVICE_TYPES.includes(
    requestedServiceType as CreatableServiceTypeRoute
  )
    ? (requestedServiceType as CreatableServiceTypeRoute)
    : null
  const { setBreadcrumbs } = useBreadcrumbs()

  const projectQuery = useQuery({
    ...getProjectOptions({ path: { id: projectId ?? 0 } }),
    enabled: projectId !== null,
    retry: false,
  })

  const [serviceNameOverride, setServiceNameOverride] = useState<string | null>(
    null
  )
  const [nameError, setNameError] = useState<string | null>(null)
  const nameInput = useRef<HTMLInputElement>(null)
  const supportsCluster = useMemo(
    () =>
      serviceType !== null &&
      CLUSTER_SERVICE_TYPES.includes(serviceType as ServiceTypeRoute),
    [serviceType]
  )
  const [topology, setTopology] = useState<'standalone' | 'cluster'>(
    'standalone'
  )
  // A cluster refuses environment overrides: show the field read-only with
  // the reason, and never send it.
  const clusterEnvReason = envOverridesUnavailableReason({
    topology: supportsCluster ? topology : 'standalone',
  })
  const clusterEnvUnavailable = useMemo(
    () => (clusterEnvReason ? { env: clusterEnvReason } : undefined),
    [clusterEnvReason]
  )
  // What the user picked; `null` until they pick, so the default can follow
  // the capability and the worker list once they load.
  const [chosenNodeId, setChosenNodeId] = useState<string | null>(null)
  const [clusterMembers, setClusterMembers] = useState<ClusterMemberRequest[]>(
    []
  )

  const preset = useServiceTypePreset(serviceType)

  // Starting from a backup: the service is created, then the backup is
  // restored into it (see lib/create-from-backup.ts). `?from=backup` opens
  // the page with it chosen.
  const supportsRestore =
    serviceType !== null && RESTORABLE_SERVICE_TYPES.includes(serviceType)
  const [chosenStartFrom, setStartFrom] = useState<StartFrom>(
    searchParams.get('from') === 'backup' ? 'backup' : 'empty'
  )
  const startFrom: StartFrom = supportsRestore ? chosenStartFrom : 'empty'
  const [chosenRestoreSourceId, setRestoreSourceId] = useState<number>()
  const restoreSourceId =
    chosenRestoreSourceId ??
    (
      destinations.data?.find((source) => source.is_default) ??
      destinations.data?.[0]
    )?.id
  // The pick is kept with its engine and source. Choosing another source
  // clears it, and so does opening the page for another engine.
  const [restorePick, setRestorePick] = useState<{
    engine: string
    sourceId: number
    backup: SourceBackupEntry
  } | null>(null)
  if (restorePick && restorePick.engine !== serviceType) {
    setRestorePick(null)
  }
  const restoreBackup =
    restorePick &&
    restorePick.engine === serviceType &&
    restorePick.sourceId === restoreSourceId
      ? restorePick.backup
      : null
  // A service created for a restore that has not started yet (verification
  // dismissed): the restore is retried for it, never a second service.
  const [createdForRestore, setCreatedForRestore] =
    useState<RestoreTarget | null>(null)
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()

  // Standalone services can be placed on any active worker. PostgreSQL also
  // uses this list to configure its optional HA topology.
  const { data: nodesResponse } = useQuery({
    ...adminListNodesOptions(),
    enabled: !!serviceType,
  })
  const nodes = useMemo(
    () =>
      (nodesResponse?.nodes ?? []).filter(
        (n: NodeInfoResponse) => n.status === 'active' && n.role === 'worker'
      ),
    [nodesResponse]
  )
  const hasWorkerNodes = useMemo(() => nodes.length > 0, [nodes])
  const capability = useNodeCapability()
  const placement = useMemo(
    () =>
      standalonePlacement(
        chosenNodeId,
        capability.data?.local_workloads,
        nodes.map((node: NodeInfoResponse) => node.id)
      ),
    [chosenNodeId, capability.data?.local_workloads, nodes]
  )
  const standaloneNodeId = placement.value
  const clusterUnavailable =
    topology === 'cluster' &&
    (!supportsCluster ||
      !clusterPlacementAvailable(
        clusterMembers.map((member) => member.node_id),
        nodes.map((node) => node.id),
        placement.offerControlPlane
      ))

  // When switching to cluster topology, pre-populate default members:
  //   - 1 monitor on the control plane (node_id = null)
  //   - 1 replica per active worker node, pinned to that node
  //
  // Operators can still tweak afterward, but the default lays out a
  // true-HA cluster with one data member per machine. We require at
  // least 2 replicas for a viable failover quorum; with 0 or 1 worker
  // nodes we fall back to the previous single-replica scaffold and
  // surface the warning blocks below.
  const selectTopology = (nextTopology: 'standalone' | 'cluster') => {
    setTopology(nextTopology)
    if (nextTopology === 'standalone') {
      setClusterMembers([])
      return
    }

    if (clusterMembers.length > 0 || !serviceType) return
    if (!DEFAULT_CLUSTER_ROLES[serviceType]) return

    // A control plane that runs no containers cannot hold the monitor.
    const monitorNodeId = placement.offerControlPlane
      ? null
      : (nodes[0]?.id ?? null)
    const seeded: ClusterMemberRequest[] = [
      { role: 'monitor', node_id: monitorNodeId },
      ...nodes.map((node) => ({ role: 'replica', node_id: node.id })),
    ]
    setClusterMembers(seeded)
  }

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Databases', href: '/storage' },
      { label: 'Create database', href: '/storage/create' },
    ])
  }, [setBreadcrumbs])

  // Fetch provider metadata for display
  const { data: providerMetadata } = useQuery({
    ...getProviderMetadataOptions({
      path: {
        service_type: serviceType || '',
      },
    }),
    enabled: !!serviceType,
  })

  // Fetch JSON Schema for the selected service type
  const { data: jsonSchema, isLoading: isLoadingSchema } = useQuery({
    ...getServiceTypeParametersOptions({
      path: {
        service_type: serviceType || '',
      },
      // The parameters depend on the storage engine picked in the preset.
      query: preset.backend ? { backend: preset.backend } : undefined,
    }),
    enabled: !!serviceType,
    // Keep the form on screen while the other engine's schema loads.
    placeholderData: keepPreviousData,
  })

  const creationDefaults = useMemo(
    () => serviceCreationDefaults(jsonSchema),
    [jsonSchema]
  )
  const serviceName = serviceNameOverride ?? creationDefaults?.name ?? ''

  const startRestoreMut = useMutation({
    ...startRestoreMutation(),
    retry: false,
  })

  // Every value the restore uses is the one submitted, carried in `target`,
  // never read from a later render.
  const startRestoreInto = (target: RestoreTarget) => {
    startRestoreMut.mutate(
      {
        path: { id: target.id },
        body: createFromBackupRestore(target.backup, target.sourceId),
      },
      {
        onSuccess: (run) => {
          queryClient.setQueryData(restoreRunQuery(run.id).queryKey, run)
          setCreatedForRestore(null)
          toast.success('Restoring the backup into the new service')
          navigate(restoreRunHref(target.id, run.id))
        },
        onError: (error, variables) => {
          if (handleSensitiveActionError(error, () => startRestoreInto(target)))
            return
          toast.error(
            'The service was created, but the restore did not start',
            {
              description: restoreRequestFailure(
                error,
                'start',
                !!variables.body.backup_location
              ),
            }
          )
          setCreatedForRestore(null)
          navigate(
            restoreSelectionHref(target.id, target.sourceId, target.backup)
          )
        },
      }
    )
  }

  const createServiceMut = useMutation({
    ...createServiceMutation(),
    meta: {
      errorTitle: 'Failed to create service',
    },
    onError: (error, _variables, _onMutateResult, context) =>
      handleServiceCreateError(error, context, (message) => {
        setNameError(message)
        nameInput.current?.focus()
      }),
  })
  const submitting = createServiceMut.isPending || startRestoreMut.isPending

  const handleSubmit = async (
    parameterValues: Record<string, SubmittedValue>
  ) => {
    if (!serviceName.trim()) {
      toast.error('Service name is required')
      return
    }
    if (!serviceType) {
      toast.error('Select a supported service type')
      return
    }
    if (createdForRestore) {
      startRestoreInto(createdForRestore)
      return
    }
    if (startFrom === 'backup' && !restoreBackup) {
      toast.error('Choose the backup to restore')
      return
    }
    if (clusterUnavailable) {
      toast.error('Update cluster placement or choose standalone.')
      return
    }
    if (topology === 'standalone' && standaloneNodeId === null) {
      // Never fall back to another machine than the one chosen.
      toast.error(
        placement.chosenUnavailable
          ? 'The machine you chose is no longer available. Choose another deployment node.'
          : 'Choose the machine that will run this service.'
      )
      return
    }

    // Keep numbers as numbers, convert null to empty strings
    const cleanedParameters: Record<string, any> = {}
    Object.entries(parameterValues).forEach(([key, value]) => {
      if (value === null) {
        cleanedParameters[key] = ''
      } else {
        // Keep the original type (string or number)
        cleanedParameters[key] = value
      }
    })

    // For cluster topology, remove standalone-only params so the backend uses HA defaults
    if (topology === 'cluster') {
      delete cleanedParameters['docker_image']
      delete cleanedParameters['host']
      delete cleanedParameters['port']
    }

    // What was submitted: the choices on screen may change while the service
    // is being created.
    const submittedBackup = startFrom === 'backup' ? restoreBackup : null
    const submittedSourceId = restoreSourceId
    const submittedDestination = backupDestination

    let data
    try {
      data = await createServiceMut.mutateAsync({
        body: {
          service_type: serviceType,
          name: serviceName,
          parameters: cleanedParameters,
          ...serviceProjectLink(projectId),
          ...(topology === 'standalone' && {
            node_id: placementNodeId(standaloneNodeId),
          }),
          ...(topology === 'cluster' && {
            topology: 'cluster',
            members: clusterMembers,
          }),
        },
      })
    } catch {
      // Reported by the mutation's onError.
      return
    }

    if (submittedBackup && submittedSourceId !== undefined) {
      const target: RestoreTarget = {
        id: data.id,
        name: data.name,
        backup: submittedBackup,
        sourceId: submittedSourceId,
      }
      setCreatedForRestore(target)
      startRestoreInto(target)
      return
    }
    if (data.status === 'creating') {
      toast.success('Cluster creation started — tracking progress...')
    } else {
      toast.success('Service created successfully')
    }
    navigate(creationBackupHref(data.id, submittedDestination))
  }

  const { data: providers, isLoading: isLoadingProviders } = useQuery({
    ...getProvidersMetadataOptions(),
    enabled: !serviceType,
  })

  if (!serviceType) {
    return (
      <div className="flex-1 overflow-auto">
        <div className="w-full space-y-6 px-4 py-6 sm:px-6 lg:px-8">
          <div className="space-y-1">
            <Link to="/storage">
              <Button variant="ghost" size="sm" className="gap-2 -ml-2 mb-2">
                <ArrowLeft className="h-4 w-4" />
                Back to databases
              </Button>
            </Link>
            <PageHeader
              title="Create database"
              description="Choose a service type to get started."
            />
          </div>
          {isLoadingProviders ? (
            <div className="grid grid-cols-1 sm:grid-cols-2 md:grid-cols-3 gap-4">
              {[...Array(6)].map((_, i) => (
                <div
                  key={i}
                  className="h-24 bg-muted animate-pulse rounded-lg"
                />
              ))}
            </div>
          ) : (
            <div className="grid grid-cols-1 sm:grid-cols-2 md:grid-cols-3 gap-4">
              {providers?.map((provider) => (
                <button
                  key={provider.service_type}
                  type="button"
                  onClick={() =>
                    navigate(
                      serviceCreateHref(provider.service_type, projectId)
                    )
                  }
                  className="flex items-center gap-4 rounded-lg border p-4 text-left hover:bg-accent transition-colors"
                >
                  <div
                    className="flex items-center justify-center rounded-md p-2 shrink-0"
                    style={{ backgroundColor: provider.color }}
                  >
                    <img
                      src={provider.icon_url}
                      alt={provider.display_name}
                      width={28}
                      height={28}
                      className="brightness-0 invert"
                    />
                  </div>
                  <div className="min-w-0">
                    <p className="font-medium">{provider.display_name}</p>
                    <p className="text-xs text-muted-foreground truncate">
                      {provider.description}
                    </p>
                  </div>
                </button>
              ))}
            </div>
          )}
        </div>
      </div>
    )
  }

  if (isLoadingSchema) {
    return (
      <div className="flex-1 overflow-auto">
        <div className="w-full space-y-6 px-4 py-6 sm:px-6 lg:px-8">
          <div className="space-y-4">
            <div className="h-8 w-1/3 bg-muted animate-pulse rounded" />
            <div className="space-y-3">
              {[...Array(5)].map((_, i) => (
                <div key={i} className="space-y-2">
                  <div className="h-4 w-1/4 bg-muted animate-pulse rounded" />
                  <div className="h-10 bg-muted animate-pulse rounded" />
                </div>
              ))}
            </div>
          </div>
        </div>
      </div>
    )
  }

  if (!jsonSchema) {
    return null
  }

  return (
    <div className="flex-1 overflow-auto">
      <div className="w-full space-y-6 px-4 py-6 sm:px-6 lg:px-8">
        {/* Header with provider info */}
        <div className="space-y-4">
          <Link to="/storage">
            <Button variant="ghost" size="sm" className="gap-2">
              <ArrowLeft className="h-4 w-4" />
              Back to databases
            </Button>
          </Link>

          {providerMetadata && (
            <div className="flex items-center gap-4">
              <div
                className="flex items-center justify-center rounded-md p-3"
                style={{ backgroundColor: providerMetadata.color }}
              >
                <img
                  src={providerMetadata.icon_url}
                  alt={`${providerMetadata.display_name} logo`}
                  width={40}
                  height={40}
                  className="rounded-md brightness-0 invert"
                />
              </div>
              <PageHeader
                className="min-w-0 flex-1"
                title={`Create ${providerMetadata.display_name} service`}
                description={providerMetadata.description}
              />
            </div>
          )}
        </div>

        {projectId !== null && (
          <Alert>
            <Link2 className="size-4" />
            <AlertTitle>
              Create and link to{' '}
              {projectQuery.data?.name ?? `service ${projectId}`}
            </AlertTitle>
            <AlertDescription>
              {createAndLinkDescription(serviceType ?? '')}
            </AlertDescription>
          </Alert>
        )}

        <div className="space-y-2">
          <Label htmlFor="serviceName">
            Service name
            <span className="text-destructive ml-1">*</span>
          </Label>
          <Input
            id="serviceName"
            ref={nameInput}
            value={serviceName}
            onChange={(e) => {
              setServiceNameOverride(e.target.value)
              setNameError(null)
            }}
            placeholder={`my-${serviceType}`}
            disabled={createdForRestore !== null}
            aria-invalid={!!nameError || !serviceName.trim()}
            aria-describedby="serviceName-description"
          />
          {nameError ? (
            <p
              id="serviceName-description"
              role="alert"
              className="text-sm text-destructive"
            >
              {nameError}
            </p>
          ) : !serviceName.trim() ? (
            <p
              id="serviceName-description"
              className="text-sm text-destructive"
            >
              Service name is required
            </p>
          ) : null}
        </div>

        {supportsRestore && (
          <StartFromChoice
            value={startFrom}
            disabled={submitting || createdForRestore !== null}
            onChange={(next) => {
              setStartFrom(next)
              if (next === 'backup') {
                // A restore lands on one server; the backup schedule is
                // set up from the service page once its data is back.
                selectTopology('standalone')
                setBackupDestination('later')
              }
            }}
          />
        )}

        {startFrom === 'backup' && (
          <CreationBackupSource
            engine={serviceType}
            engineName={providerMetadata?.display_name ?? serviceType}
            sources={destinations}
            sourceId={restoreSourceId}
            onSourceChange={(id) => {
              setRestoreSourceId(id)
              setRestorePick(null)
            }}
            disabled={submitting || createdForRestore !== null}
            selected={restoreBackup}
            onSelect={(backup) =>
              restoreSourceId !== undefined &&
              setRestorePick({
                engine: serviceType,
                sourceId: restoreSourceId,
                backup,
              })
            }
          />
        )}

        {createdForRestore && (
          <Alert>
            <AlertTitle>
              {createdForRestore.name} was created; its restore has not started
            </AlertTitle>
            <AlertDescription>
              Confirm your identity to restore the backup into it, or{' '}
              <Link
                to={`/storage/${createdForRestore.id}/restore`}
                className="underline"
              >
                open its restore page
              </Link>
              .
            </AlertDescription>
          </Alert>
        )}

        {/* Type-specific preset (version/engine pills) */}
        {topology === 'standalone' && preset.ui}

        {clusterUnavailable && (
          <Alert variant="destructive">
            <AlertTitle>Cluster placement unavailable</AlertTitle>
            <AlertDescription>
              Update the cluster members or choose standalone under Advanced
              settings.
            </AlertDescription>
          </Alert>
        )}

        {topology === 'standalone' &&
          placement.chosenUnavailable &&
          !placement.noTarget && (
            <Alert variant="destructive">
              <AlertTitle>
                The machine you chose is no longer available
              </AlertTitle>
              <AlertDescription>
                It went offline, started draining or can no longer run services.
                Choose another deployment node under Advanced settings; the
                service is not moved to another machine without your choice.
              </AlertDescription>
            </Alert>
          )}
        {topology === 'standalone' && placement.noTarget && (
          <Alert variant="destructive">
            <AlertTitle>No machine can run this service</AlertTitle>
            <AlertDescription>
              This control plane runs no services itself, and no worker node is
              active.{' '}
              <Link to="/settings/nodes" className="underline">
                Join a worker node
              </Link>{' '}
              to create one.
            </AlertDescription>
          </Alert>
        )}

        <ServicePreviewCard
          serviceName={serviceName}
          serviceType={serviceType}
          topology={supportsCluster ? topology : 'standalone'}
          schema={jsonSchema as any}
          dockerImageOverride={preset.overrides.docker_image}
          presetOwnsImage={preset.ownedFields.includes('docker_image')}
          nodeLabel={
            topology === 'cluster'
              ? null
              : standaloneNodeId === CONTROL_PLANE_PLACEMENT
                ? 'Control plane'
                : (nodes.find((node) => String(node.id) === standaloneNodeId)
                    ?.name ?? null)
          }
          backup={startFrom === 'backup' ? restoreBackup : undefined}
        />

        <JsonSchemaForm
          schema={jsonSchema as any}
          onSubmit={handleSubmit}
          onCancel={() => navigate('/storage')}
          submitText={
            createdForRestore
              ? 'Restore the backup'
              : startFrom === 'backup'
                ? 'Create and restore'
                : serviceName.trim()
                  ? `Create ${serviceName.trim()}`
                  : 'Create database'
          }
          submitDisabled={
            (backupDestination !== 'later' &&
              !destinations.data?.some(
                (source) => String(source.id) === backupDestination
              )) ||
            !serviceName.trim() ||
            !!preset.error ||
            (startFrom === 'backup' && !restoreBackup) ||
            clusterUnavailable ||
            (topology === 'standalone' && standaloneNodeId === null)
          }
          isSubmitting={submitting}
          serviceType={serviceType}
          managedByTemps
          allFieldsAdvanced
          advancedLabel="Advanced settings"
          advancedContent={
            <AdvancedPlacement
              showTopology={
                topology === 'cluster' ||
                (supportsCluster && hasWorkerNodes && startFrom === 'empty')
              }
              topology={topology}
              onTopologyChange={selectTopology}
              clusterMembers={clusterMembers}
              onClusterMembersChange={setClusterMembers}
              nodes={nodes}
              serviceType={serviceType}
              standaloneNodeId={standaloneNodeId}
              onNodeChange={setChosenNodeId}
              offerControlPlane={placement.offerControlPlane}
              showClusterDnsNotice={
                hasWorkerNodes &&
                placementNeedsClusterDns(
                  topology === 'cluster'
                    ? {
                        topology: 'cluster',
                        memberNodeIds: clusterMembers.map((m) => m.node_id),
                      }
                    : {
                        topology: 'standalone',
                        nodeId: placementNodeId(standaloneNodeId),
                      }
                )
              }
              backups={
                startFrom === 'empty' ? (
                  <CreationBackupSetup
                    query={destinations}
                    destination={backupDestination}
                    onDestinationChange={setBackupDestination}
                  />
                ) : null
              }
            />
          }
          fieldOverrides={
            topology === 'standalone' ? preset.overrides : undefined
          }
          presetOwnedFields={
            topology === 'standalone' ? preset.ownedFields : undefined
          }
          hiddenFields={
            topology === 'cluster' ? ['host', 'port', 'docker_image'] : []
          }
          unavailableFields={clusterEnvUnavailable}
        />
        {verificationDialog}
      </div>
    </div>
  )
}

const START_FROM_OPTIONS: {
  value: StartFrom
  label: string
  detail: string
  icon: typeof Database
}[] = [
  {
    value: 'empty',
    label: 'Empty database',
    detail: 'A new, empty service',
    icon: Database,
  },
  {
    value: 'backup',
    label: 'From a backup',
    detail:
      'Restore a backup from your storage, including one another server made',
    icon: ArchiveRestore,
  },
]

function StartFromChoice({
  value,
  disabled,
  onChange,
}: {
  value: StartFrom
  disabled: boolean
  onChange: (value: StartFrom) => void
}) {
  return (
    <div className="space-y-2">
      <Label id="start-from-label">Start from</Label>
      <RadioGroup
        aria-labelledby="start-from-label"
        value={value}
        onValueChange={(next) => onChange(next as StartFrom)}
        disabled={disabled}
        className="grid grid-cols-1 gap-3 sm:grid-cols-2"
      >
        {START_FROM_OPTIONS.map((option) => {
          const Icon = option.icon
          const id = `start-from-${option.value}`
          return (
            <label
              key={option.value}
              htmlFor={id}
              className={`flex cursor-pointer items-start gap-3 rounded-lg border-2 p-4 transition-colors has-[:disabled]:cursor-not-allowed has-[:disabled]:opacity-60 ${
                option.value === value
                  ? 'border-primary bg-primary/5'
                  : 'border-border hover:border-muted-foreground/50'
              }`}
            >
              <RadioGroupItem id={id} value={option.value} className="mt-0.5" />
              <Icon className="mt-0.5 h-4 w-4 shrink-0 text-muted-foreground" />
              <span className="space-y-1">
                <span className="block text-sm font-medium">
                  {option.label}
                </span>
                <span className="block text-xs text-muted-foreground">
                  {option.detail}
                </span>
              </span>
            </label>
          )
        })}
      </RadioGroup>
    </div>
  )
}

function AdvancedPlacement({
  showTopology,
  topology,
  onTopologyChange,
  clusterMembers,
  onClusterMembersChange,
  nodes,
  serviceType,
  standaloneNodeId,
  onNodeChange,
  offerControlPlane,
  showClusterDnsNotice,
  backups,
}: {
  showTopology: boolean
  topology: 'standalone' | 'cluster'
  onTopologyChange: (topology: 'standalone' | 'cluster') => void
  clusterMembers: ClusterMemberRequest[]
  onClusterMembersChange: (members: ClusterMemberRequest[]) => void
  nodes: NodeInfoResponse[]
  serviceType: ServiceTypeRoute
  standaloneNodeId: string | null
  onNodeChange: (nodeId: string) => void
  offerControlPlane: boolean
  showClusterDnsNotice: boolean
  backups: ReactNode
}) {
  return (
    <>
      {showTopology && (
        <div className="space-y-3">
          <Label>Topology</Label>
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <button
              type="button"
              onClick={() => onTopologyChange('standalone')}
              className={`flex flex-col gap-1.5 rounded-lg border-2 p-4 text-left transition-colors ${
                topology === 'standalone'
                  ? 'border-primary bg-primary/5'
                  : 'border-border hover:border-muted-foreground/50'
              }`}
            >
              <span className="text-sm font-medium">Standalone</span>
              <span className="text-xs text-muted-foreground">
                Single container. Simple, fast. No failover.
              </span>
            </button>
            <button
              type="button"
              onClick={() => onTopologyChange('cluster')}
              className={`flex flex-col gap-1.5 rounded-lg border-2 p-4 text-left transition-colors ${
                topology === 'cluster'
                  ? 'border-primary bg-primary/5'
                  : 'border-border hover:border-muted-foreground/50'
              }`}
            >
              <span className="text-sm font-medium">Cluster (HA)</span>
              <span className="text-xs text-muted-foreground">
                Multi-node with pg_auto_failover. Requires 3+ nodes.
              </span>
            </button>
          </div>
          {topology === 'cluster' && (
            <ClusterMemberConfig
              members={clusterMembers}
              onMembersChange={onClusterMembersChange}
              nodes={nodes}
              serviceType={serviceType}
            />
          )}
        </div>
      )}

      {topology === 'standalone' && (
        <div className="space-y-2">
          <Label htmlFor="deployment-node">Deployment node</Label>
          <Select
            value={standaloneNodeId ?? undefined}
            onValueChange={onNodeChange}
          >
            <SelectTrigger id="deployment-node">
              <SelectValue placeholder="Select node..." />
            </SelectTrigger>
            <SelectContent>
              {offerControlPlane && (
                <SelectItem value={CONTROL_PLANE_PLACEMENT}>
                  <div className="flex items-center gap-2">
                    <Server className="h-3 w-3" />
                    Control plane
                  </div>
                </SelectItem>
              )}
              {nodes.map((node) => (
                <SelectItem key={node.id} value={String(node.id)}>
                  <div className="flex items-center gap-2">
                    <Server className="h-3 w-3" />
                    {node.name}
                    <span className="text-muted-foreground text-xs">
                      ({node.private_address})
                    </span>
                  </div>
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
      )}

      {showClusterDnsNotice && (
        <ClusterDnsOffNotice title="Apps on other nodes won't reach it">
          {topology === 'cluster'
            ? 'Members on different machines are reached through *.temps.local names, which resolve only with Cluster DNS on.'
            : 'Apps on other nodes reach a service on a worker through its *.temps.local name, which resolves only with Cluster DNS on. Apps on the same node are unaffected.'}
        </ClusterDnsOffNotice>
      )}

      {backups}
    </>
  )
}

interface ServicePreviewCardProps {
  serviceName: string
  serviceType: ServiceTypeRoute
  topology: 'standalone' | 'cluster'
  schema: {
    properties: Record<string, { default?: string | null }>
  } | null
  dockerImageOverride?: string
  presetOwnsImage?: boolean
  /** The machine it runs on; `null` when not decided or a cluster. */
  nodeLabel: string | null
  /** Starting from a backup: the one chosen, `null` while none is. */
  backup?: SourceBackupEntry | null
}

function ServicePreviewCard({
  serviceName,
  serviceType,
  topology,
  schema,
  dockerImageOverride,
  presetOwnsImage,
  nodeLabel,
  backup,
}: ServicePreviewCardProps) {
  const displayName = serviceName.trim() || `<unnamed>`
  let dockerImage: string | null
  if (topology === 'cluster' && serviceType === 'postgres') {
    // Must match DEFAULT_CLUSTER_IMAGE in
    // crates/temps-providers/src/externalsvc/postgres_cluster.rs.
    // Backend ignores this string — it's preview-only — but keep it
    // in sync so operators see what'll actually run.
    dockerImage = 'gotempsh/postgres-ha:18-bookworm-walg'
  } else if (presetOwnsImage) {
    // Preset owns the field — show what it resolved to, or a placeholder.
    dockerImage = dockerImageOverride || 'Custom (not set)'
  } else {
    dockerImage = schema?.properties?.docker_image?.default ?? null
  }

  const highlights: { label: string; value: string }[] = []
  if (backup !== undefined) {
    highlights.push({
      label: 'Data',
      value: backup
        ? `Backup of ${backup.origin_service_name || backup.name}, ${new Date(
            backup.created_at
          ).toLocaleString()}`
        : 'Choose a backup',
    })
  }
  if (nodeLabel) {
    highlights.push({ label: 'Runs on', value: nodeLabel })
  }
  if (topology === 'cluster') {
    highlights.push({ label: 'Topology', value: 'Cluster (HA)' })
  }
  if (dockerImage) {
    highlights.push({ label: 'Image', value: dockerImage })
  }
  highlights.push({ label: 'Port', value: 'Auto-assigned' })
  highlights.push({ label: 'Password', value: 'Auto-generated if empty' })

  return (
    <div className="rounded-lg border bg-muted/30 p-4">
      <div className="flex items-start gap-3">
        <CheckCircle2 className="h-5 w-5 text-emerald-500 flex-shrink-0 mt-0.5" />
        <div className="flex-1 min-w-0 space-y-2">
          <div>
            <p className="text-sm">
              Will create{' '}
              <span className="font-mono font-medium">{displayName}</span>
            </p>
            <p className="text-xs text-muted-foreground">
              Change any of these under Advanced settings.
            </p>
          </div>
          <dl className="grid grid-cols-1 sm:grid-cols-2 gap-x-4 gap-y-1 text-xs">
            {highlights.map((h) => (
              <div key={h.label} className="flex gap-1.5">
                <dt className="text-muted-foreground">{h.label}:</dt>
                <dd className="font-mono truncate" title={h.value}>
                  {h.value}
                </dd>
              </div>
            ))}
          </dl>
        </div>
      </div>
    </div>
  )
}
