// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect, useId, useMemo, useRef, useState } from 'react'
import { zodResolver } from '@hookform/resolvers/zod'
import { useLocation, useNavigate } from 'react-router'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ArrowLeft, Check } from 'lucide-react'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'
import {
  type AvailablePermissions,
  type CreateApiKeyRequest,
  type CreateApiKeyResponse,
  type IssuedAgentKeyResponse,
} from '@/api/client'
import {
  createApiKeyMutation,
  getApiKeyPermissionsOptions,
  getCredentialLimitsOptions,
  getEnvironmentsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { PermissionPicker } from '@/components/api-keys/PermissionPicker'
import { PageHeader } from '@/components/layout/PageContainer'
import {
  AgentKeyForm,
  type AgentKeyIssuedContext,
} from '@/components/service-access/AgentKeyForm'
import { AgentKeyIssued } from '@/components/service-access/AgentKeyIssued'
import { ProjectSelect } from '@/components/project/ProjectSelect'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Checkbox } from '@/components/ui/checkbox'
import { CopyButton } from '@/components/ui/copy-button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ReadFailure } from '@/components/ui/read-failure'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { Textarea } from '@/components/ui/textarea'
import { useCurrentUserRole } from '@/hooks/useCurrentUserRole'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { invalidateApiKeyQueries } from '@/lib/api-key-queries'
import { sensitiveActionErrorMessage } from '@/lib/sensitiveActionProblem'
import { cn } from '@/lib/utils'
import { Callout, HelpPopover } from '@temps-sdk/ds'
import {
  canGrantPermission,
  canGrantRole,
  permissionCeiling,
} from './api-key-ceiling'
import {
  CUSTOM_DATE,
  LONGEST_ALLOWED,
  earliestExpiryDate,
  effectiveExpiryChoice,
  expiryChoices,
  expiryFromDateInput,
  linkExpiryPreset,
  longestAllowedExpiry,
  presetExpiry,
  type ApiKeyExpiryChoice,
} from './api-key-expiry'
import { dayCount, latestExpiryDate } from '@/lib/credential-limits'
import { allowedNetworksField, parseAllowedNetworks } from './api-key-networks'
import {
  API_KEY_EXPIRY_LABELS,
  API_KEY_EXPIRY_PRESETS,
  DEFAULT_API_KEY_EXPIRY,
  MAX_API_KEY_NAME_LENGTH,
  buildApiKeyLinkQuery,
  cutText,
  hasIgnored,
  highRiskGrants,
  parseApiKeyLink,
  type ApiKeyLinkAccess,
  type ApiKeyLinkIgnored,
  type ApiKeyLinkPrefill,
} from './api-key-link'

export const API_KEY_CREATE_PATH = '/settings/keys/new'
/** How many names a notice or warning lists before "and N more". */
const LIST_LIMIT = 12

function safeReturnTo(raw: string | null): string {
  return raw?.startsWith('/') && !raw.startsWith('//') ? raw : '/settings/keys'
}

function NameList({ names }: { names: readonly string[] }) {
  const shown = names.slice(0, LIST_LIMIT)
  return (
    <>
      {shown.map((name, index) => (
        <span key={name}>
          {index > 0 && ', '}
          <code className="font-mono text-xs [overflow-wrap:anywhere]">
            {name}
          </code>
        </span>
      ))}
      {names.length > LIST_LIMIT && ` and ${names.length - LIST_LIMIT} more`}
    </>
  )
}

/** What the link asked for that the form did not take. */
function LinkNotice({ ignored }: { ignored: ApiKeyLinkIgnored }) {
  if (!hasIgnored(ignored)) return null
  return (
    <Callout tone="warning" title="Part of this link was not applied">
      {ignored.tooLong || ignored.malformed ? (
        <p>
          The link was {ignored.tooLong ? 'too long' : 'garbled'}, so the form
          starts empty.
        </p>
      ) : (
        <ul className="list-disc space-y-1 pl-4">
          {ignored.unknownPermissions.length > 0 && (
            <li>
              Unknown permissions:{' '}
              <NameList names={ignored.unknownPermissions} />
            </li>
          )}
          {ignored.notHeldPermissions.length > 0 && (
            <li>
              Permissions you don&apos;t hold, so a key of yours can&apos;t
              have: <NameList names={ignored.notHeldPermissions} />
            </li>
          )}
          {ignored.role !== null && (
            <li>
              Access level <code className="text-xs">{ignored.role}</code>: not
              one you can grant
            </li>
          )}
          {ignored.permissionsWithRole && (
            <li>Permissions listed with a role: the role carries its own</li>
          )}
          {ignored.nameCut && (
            <li>Name cut to {MAX_API_KEY_NAME_LENGTH} characters</li>
          )}
          {ignored.invalid.map((item) => (
            <li key={item.param}>
              <code className="text-xs">{item.param}</code>: {item.reason}
            </li>
          ))}
        </ul>
      )}
    </Callout>
  )
}

function LinkHelp() {
  return (
    <HelpPopover label="Link parameters">
      <div className="space-y-2 text-sm">
        <p>A link to this page can fill the form; you still press Create.</p>
        <ul className="space-y-1 text-xs">
          <li>
            <code>name</code>: the key name
          </li>
          <li>
            <code>expires_in</code>: {API_KEY_EXPIRY_PRESETS.join(', ')}
          </li>
          <li>
            <code>scope</code>: <code>account</code> or{' '}
            <code>project:&lt;id&gt;</code>, with optional{' '}
            <code>environment=&lt;id&gt;</code>
          </li>
          <li>
            <code>access</code>: <code>full</code>, <code>custom</code> or a
            role name
          </li>
          <li>
            <code>permissions</code>: one comma-separated list, e.g.{' '}
            <code>projects:read,deployments:read</code>
          </li>
          <li>
            <code>networks</code>: allowed source networks, e.g.{' '}
            <code>203.0.113.0/24,2001:db8::/32</code>
          </li>
        </ul>
      </div>
    </HelpPopover>
  )
}

interface HighRiskBannerProps {
  role: string | null
  permissions: readonly string[]
  acknowledged: boolean
  onAcknowledge: (value: boolean) => void
}

/**
 * Shown when a link prefilled admin access or permissions beyond reading:
 * Create stays disabled until the user confirms they have seen them.
 */
function HighRiskBanner({
  role,
  permissions,
  acknowledged,
  onAcknowledge,
}: HighRiskBannerProps) {
  return (
    <Callout tone="error" title="This link asks for high-risk access">
      <div className="space-y-2">
        {role && (
          <p>
            Role <code className="text-xs">{role}</code> can administer this
            Temps instance.
          </p>
        )}
        {permissions.length > 0 && (
          <p>
            {permissions.length} permission
            {permissions.length === 1 ? '' : 's'} beyond reading:{' '}
            <NameList names={permissions} />
          </p>
        )}
        <div className="flex items-center gap-2 pt-1">
          <Checkbox
            id="high-risk-ack"
            checked={acknowledged}
            onCheckedChange={(checked) => onAcknowledge(checked === true)}
          />
          <Label htmlFor="high-risk-ack" className="font-normal">
            I have reviewed this access
          </Label>
        </div>
      </div>
    </Callout>
  )
}

const networksSchema = z.object({ networks: allowedNetworksField })
type NetworksValues = z.infer<typeof networksSchema>

interface ApiKeyCreateFormProps {
  catalog: AvailablePermissions
  ceiling: ReadonlySet<string> | undefined
  userRole: string | undefined
  prefill: ApiKeyLinkPrefill
  returnTo: string
  onCreated: (key: CreateApiKeyResponse) => void
}

function ApiKeyCreateForm({
  catalog,
  ceiling,
  userRole,
  prefill,
  returnTo,
  onCreated,
}: ApiKeyCreateFormProps) {
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()

  const [name, setName] = useState(prefill.name)
  const [chosenExpiry, setExpiry] = useState<ApiKeyExpiryChoice>(
    prefill.expiresIn ?? DEFAULT_API_KEY_EXPIRY
  )
  const [customDate, setCustomDate] = useState('')
  const { data: limits, isPending: limitsPending } = useQuery(
    getCredentialLimitsOptions()
  )
  // The server's limit may be lower than the preset the form (or a link)
  // starts with: that stands for the longest lifetime allowed, which stays
  // a choice of its own whatever is selected.
  const { presets: allowedPresets, longestDays } = expiryChoices(limits)
  const expiry = effectiveExpiryChoice(chosenExpiry, limits)
  const latestDate = latestExpiryDate(limits)
  const networksForm = useForm<NetworksValues>({
    resolver: zodResolver(networksSchema),
    defaultValues: { networks: prefill.networks.join('\n') },
  })
  const networksText = useWatch({
    control: networksForm.control,
    name: 'networks',
  })
  const networksErrorId = useId()
  const [projectId, setProjectId] = useState<number | null>(
    prefill.scope?.kind === 'project' ? prefill.scope.projectId : null
  )
  const [environmentId, setEnvironmentId] = useState<number | null>(
    prefill.scope?.kind === 'project' ? prefill.scope.environmentId : null
  )
  const [access, setAccess] = useState<ApiKeyLinkAccess | null>(prefill.access)
  const [selected, setSelected] = useState<Set<string>>(() => {
    const initial = prefill.access
    if (initial?.kind === 'role') {
      const role = catalog.roles.find((r) => r.name === initial.role)
      return new Set(role?.permissions ?? [])
    }
    return new Set(prefill.permissions)
  })
  const [acknowledged, setAcknowledged] = useState<string | null>(null)
  const isSubmittingRef = useRef(false)
  const copyLinkNoteId = useId()

  const environments = useQuery({
    ...getEnvironmentsOptions({ path: { project_id: projectId ?? 0 } }),
    enabled: projectId !== null,
  })

  const grantable = useMemo(
    () =>
      catalog.permissions.filter((p) => canGrantPermission(p.name, ceiling)),
    [catalog.permissions, ceiling]
  )

  const permissions = useMemo(() => [...selected], [selected])
  const risk = highRiskGrants(access, permissions)
  // Only a link can preset this access without the user picking it.
  const needsAcknowledgement =
    prefill.fromLink && (risk.role !== null || risk.permissions.length > 0)
  const riskSignature = `${risk.role ?? ''}|${risk.permissions.join(',')}`
  const isAcknowledged = acknowledged === riskSignature

  const createMutation = useMutation({
    ...createApiKeyMutation(),
    meta: { errorTitle: 'Failed to create API key' },
    onSuccess: (response) => {
      void invalidateApiKeyQueries(queryClient)
      toast.success('API key created')
      onCreated(response)
    },
    onError: (error, variables) => {
      if (
        handleSensitiveActionError(error, () =>
          createMutation.mutate(variables)
        )
      )
        return
      toast.error(
        sensitiveActionErrorMessage(error, 'Failed to create API key')
      )
    },
  })

  const chooseRole = (roleName: string) => {
    const role = catalog.roles.find((r) => r.name === roleName)
    if (!role || !canGrantRole(role, ceiling)) return
    setAccess({ kind: 'role', role: role.name })
    setSelected(new Set(role.permissions))
  }

  const chooseCustom = () => setAccess({ kind: 'custom' })

  // Editing the list makes the key custom: a role carries its fixed list.
  const changePermissions = (next: Set<string>) => {
    setSelected(next)
    setAccess({ kind: 'custom' })
  }

  const trimmedName = name.trim()
  const customDateValid =
    expiry !== CUSTOM_DATE ||
    (customDate !== '' &&
      customDate >= earliestExpiryDate() &&
      (latestDate === undefined || customDate <= latestDate))
  const accessReady =
    access?.kind === 'role' || (access?.kind === 'custom' && selected.size > 0)
  // Read from the schema, not `formState.errors`, which is empty until the
  // first edit: a link can fill the field with a list that is not valid.
  const networksError =
    allowedNetworksField.safeParse(networksText).error?.issues[0]?.message
  const canCreate =
    trimmedName !== '' &&
    accessReady &&
    customDateValid &&
    networksError === undefined &&
    // Until the limits are read, a lifetime the server refuses looks allowed.
    !limitsPending &&
    (!needsAcknowledgement || isAcknowledged) &&
    !createMutation.isPending

  const blockedReason = !trimmedName
    ? 'Name the key'
    : !accessReady
      ? 'Choose an access level or at least one permission'
      : !customDateValid
        ? latestDate === undefined
          ? 'Choose an expiration date after today'
          : `Choose an expiration date after today, up to ${latestDate}`
        : networksError !== undefined
          ? 'Fix the allowed networks'
          : needsAcknowledgement && !isAcknowledged
            ? 'Confirm you have reviewed the high-risk access above'
            : limitsPending
              ? 'Checking the longest lifetime this server allows'
              : undefined

  const submit = (values: NetworksValues) => {
    if (!canCreate || isSubmittingRef.current || !access) return
    isSubmittingRef.current = true
    const allowed = parseAllowedNetworks(values.networks).entries
    const body: CreateApiKeyRequest = {
      name: trimmedName,
      project_id: projectId,
      environment_id: projectId === null ? null : environmentId,
      role_type: access.kind === 'role' ? access.role : 'custom',
      permissions: access.kind === 'custom' ? permissions : undefined,
      expires_at:
        expiry === CUSTOM_DATE
          ? (expiryFromDateInput(customDate) ?? undefined)
          : expiry === LONGEST_ALLOWED
            ? // Left to the server while its default lifetime reaches the
              // limit, and named when the limit is longer than that.
              longestAllowedExpiry(longestDays)
            : presetExpiry(expiry, limits),
      // Left out for an empty field: the key works from any address.
      allowed_cidrs: allowed.length > 0 ? allowed : undefined,
    }
    createMutation.mutate(
      { body },
      {
        onSettled: () => {
          isSubmittingRef.current = false
        },
      }
    )
  }

  // A link carries a preset (`expires_in`), never a fixed date that would go
  // stale; with a custom date selected, Copy link is disabled and says why.
  const linkQuery = buildApiKeyLinkQuery({
    name,
    expiresIn: linkExpiryPreset(expiry),
    scope:
      projectId === null
        ? { kind: 'account' }
        : { kind: 'project', projectId, environmentId },
    access,
    permissions,
    networks: parseAllowedNetworks(networksText).entries,
  })
  const shareLink = `${window.location.origin}${API_KEY_CREATE_PATH}?${linkQuery}`

  return (
    <>
      {/* Outside the form: the dialog's own form submits through the React
          tree, portal or not, and would send another create request. */}
      {verificationDialog}
      <form
        className="space-y-6"
        onSubmit={(event) => void networksForm.handleSubmit(submit)(event)}
      >
        <LinkNotice ignored={prefill.ignored} />

        <Card>
          <CardHeader>
            <CardTitle className="text-base">Details</CardTitle>
          </CardHeader>
          <CardContent className="grid grid-cols-1 gap-4 md:grid-cols-2">
            <div className="space-y-2 md:col-span-2">
              <Label htmlFor="name">Name</Label>
              <Input
                id="name"
                placeholder="ci-runner-1"
                value={name}
                maxLength={MAX_API_KEY_NAME_LENGTH}
                onChange={(event) => setName(event.target.value)}
                className="md:max-w-md"
                autoFocus
              />
            </div>
            <div className="space-y-2">
              <Label htmlFor="expires-in">Expires in</Label>
              <Select
                value={expiry}
                onValueChange={(value) =>
                  setExpiry(value as ApiKeyExpiryChoice)
                }
              >
                <SelectTrigger id="expires-in" className="w-full sm:w-[240px]">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {longestDays !== null && (
                    <SelectItem value={LONGEST_ALLOWED}>
                      {dayCount(longestDays)} (longest allowed)
                    </SelectItem>
                  )}
                  {allowedPresets.map((preset) => (
                    <SelectItem key={preset} value={preset}>
                      {API_KEY_EXPIRY_LABELS[preset]}
                    </SelectItem>
                  ))}
                  <SelectItem value={CUSTOM_DATE}>Custom date</SelectItem>
                </SelectContent>
              </Select>
              {expiry === CUSTOM_DATE && (
                <Input
                  aria-label="Expiration date"
                  type="date"
                  value={customDate}
                  min={earliestExpiryDate()}
                  max={latestDate}
                  onChange={(event) => setCustomDate(event.target.value)}
                  className="w-full sm:w-[240px]"
                />
              )}
            </div>
            <div className="space-y-2">
              <Label>Scope</Label>
              <ProjectSelect
                ariaLabel="API key project scope"
                value={projectId}
                allLabel="Account-wide access"
                onValueChange={(id) => {
                  setProjectId(id)
                  setEnvironmentId(null)
                }}
                className="w-full sm:w-[240px]"
              />
              {projectId !== null && (
                <Select
                  value={environmentId === null ? 'all' : String(environmentId)}
                  onValueChange={(value) =>
                    setEnvironmentId(value === 'all' ? null : Number(value))
                  }
                >
                  <SelectTrigger
                    aria-label="Environment scope"
                    className="w-full sm:w-[240px]"
                  >
                    <SelectValue placeholder="All environments" />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="all">All environments</SelectItem>
                    {environments.data?.map((env) => (
                      <SelectItem key={env.id} value={String(env.id)}>
                        {env.name}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              )}
              {environments.isError && (
                <p role="alert" className="text-sm text-destructive">
                  Could not load environments.{' '}
                  <Button
                    type="button"
                    variant="link"
                    className="h-auto p-0"
                    onClick={() => void environments.refetch()}
                  >
                    Retry
                  </Button>
                </p>
              )}
              <p className="text-xs text-muted-foreground">
                Fixed once the key is created.
              </p>
            </div>
            <div className="space-y-2 md:col-span-2">
              <Label htmlFor="allowed-networks">Allowed networks</Label>
              <Textarea
                id="allowed-networks"
                rows={2}
                placeholder={'203.0.113.0/24\n2001:db8::/32'}
                {...networksForm.register('networks')}
                aria-invalid={networksError !== undefined}
                aria-describedby={networksErrorId}
                className="font-mono text-sm md:max-w-md"
              />
              <p
                id={networksErrorId}
                role={networksError ? 'alert' : undefined}
                className={cn(
                  'text-xs',
                  networksError ? 'text-destructive' : 'text-muted-foreground'
                )}
              >
                {networksError ??
                  'IP addresses or CIDRs the key is accepted from, one per line. Empty: any address.'}
              </p>
            </div>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle className="text-base">Access level</CardTitle>
          </CardHeader>
          <CardContent className="space-y-6">
            <div
              role="radiogroup"
              aria-label="Access level"
              className="grid grid-cols-1 gap-2 md:grid-cols-2 lg:grid-cols-3"
            >
              {catalog.roles.map((role) => {
                const allowed = canGrantRole(role, ceiling)
                const checked =
                  access?.kind === 'role' && access.role === role.name
                return (
                  <button
                    key={role.name}
                    type="button"
                    role="radio"
                    aria-checked={checked}
                    aria-disabled={allowed ? undefined : true}
                    title={
                      allowed
                        ? undefined
                        : `Includes permissions your role${userRole ? ` (${userRole})` : ''} does not have`
                    }
                    onClick={() => chooseRole(role.name)}
                    className={cn(
                      'rounded-md border p-3 text-left text-sm transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
                      checked
                        ? 'border-primary bg-primary/5'
                        : 'hover:border-primary/50',
                      !allowed && 'cursor-not-allowed opacity-60'
                    )}
                  >
                    <span className="flex items-center justify-between gap-2 font-medium">
                      {role.name}
                      {checked && (
                        <Check aria-hidden="true" className="size-4" />
                      )}
                    </span>
                    <span className="block text-xs text-muted-foreground">
                      {allowed
                        ? `${role.description} · ${role.permissions.length} permissions`
                        : 'Not available: above your own role'}
                    </span>
                  </button>
                )
              })}
              <button
                type="button"
                role="radio"
                aria-checked={access?.kind === 'custom'}
                onClick={chooseCustom}
                className={cn(
                  'rounded-md border p-3 text-left text-sm transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
                  access?.kind === 'custom'
                    ? 'border-primary bg-primary/5'
                    : 'hover:border-primary/50'
                )}
              >
                <span className="flex items-center justify-between gap-2 font-medium">
                  custom
                  {access?.kind === 'custom' && (
                    <Check aria-hidden="true" className="size-4" />
                  )}
                </span>
                <span className="block text-xs text-muted-foreground">
                  Only the permissions picked below
                </span>
              </button>
            </div>

            <PermissionPicker
              permissions={grantable}
              selected={selected}
              onChange={changePermissions}
              hiddenCount={catalog.permissions.length - grantable.length}
            />
          </CardContent>
        </Card>

        {needsAcknowledgement && (
          <HighRiskBanner
            role={risk.role}
            permissions={risk.permissions}
            acknowledged={isAcknowledged}
            onAcknowledge={(value) =>
              setAcknowledged(value ? riskSignature : null)
            }
          />
        )}

        <div className="flex flex-col-reverse gap-2 sm:flex-row sm:items-center sm:justify-between">
          <div className="flex items-center gap-1">
            <CopyButton
              type="button"
              value={shareLink}
              variant="ghost"
              size="sm"
              label="Copy link"
              title="Copy a link that opens this form with the current configuration"
              disabled={expiry === CUSTOM_DATE}
              aria-describedby={
                expiry === CUSTOM_DATE ? copyLinkNoteId : undefined
              }
            >
              Copy link
            </CopyButton>
            <LinkHelp />
            {expiry === CUSTOM_DATE && (
              <p id={copyLinkNoteId} className="text-xs text-muted-foreground">
                Links carry a preset expiry, not a date
              </p>
            )}
          </div>
          <div className="flex flex-col-reverse gap-2 sm:flex-row">
            <Button
              type="button"
              variant="outline"
              onClick={() => navigate(returnTo)}
            >
              Cancel
            </Button>
            <Button
              type="submit"
              aria-disabled={!canCreate}
              title={blockedReason}
              className={cn(!canCreate && 'opacity-50')}
            >
              {createMutation.isPending ? 'Creating…' : 'Create key'}
            </Button>
          </div>
        </div>
        {blockedReason && trimmedName && (
          <p className="text-right text-xs text-muted-foreground">
            {blockedReason}
          </p>
        )}
      </form>
    </>
  )
}

function scopeLabel(key: CreateApiKeyResponse): string {
  if (!key.project_id) return 'Account-wide'
  return `Project #${key.project_id} · ${
    key.environment_id
      ? `Environment #${key.environment_id}`
      : 'All environments'
  }`
}

/** The one-time secret, shown on the page that created it. */
function CreatedKey({
  createdKey,
  returnTo,
}: {
  createdKey: CreateApiKeyResponse
  returnTo: string
}) {
  const navigate = useNavigate()
  const headingRef = useRef<HTMLHeadingElement | null>(null)
  // The form unmounts when the key is created; move focus to the result so
  // the secret is announced and reachable.
  useEffect(() => headingRef.current?.focus(), [])
  const isHarnessSetup = returnTo === '/setup/ai'
  return (
    <Card>
      <CardHeader>
        <CardTitle
          ref={headingRef}
          tabIndex={-1}
          className="text-xl focus-visible:outline-none"
        >
          API key created
        </CardTitle>
      </CardHeader>
      <CardContent className="space-y-4">
        <Callout tone="warning" title="Copy it now">
          You won&apos;t see this key again once you leave this page.
        </Callout>
        <div className="space-y-2">
          <Label htmlFor="new-api-key">Your API key</Label>
          <div className="flex gap-2">
            <Input
              id="new-api-key"
              value={createdKey.api_key}
              readOnly
              autoComplete="off"
              spellCheck={false}
              className="font-mono text-sm"
              onFocus={(event) => event.currentTarget.select()}
            />
            <CopyButton
              value={createdKey.api_key}
              variant="outline"
              size="icon"
              label="Copy API key"
            />
          </div>
        </div>
        <dl className="grid grid-cols-1 gap-2 rounded-md bg-muted p-3 text-sm sm:grid-cols-[max-content_1fr] sm:gap-x-4">
          <dt className="text-muted-foreground">Name</dt>
          <dd className="[overflow-wrap:anywhere]">
            {cutText(createdKey.name ?? '', MAX_API_KEY_NAME_LENGTH)}
          </dd>
          <dt className="text-muted-foreground">Scope</dt>
          <dd>{scopeLabel(createdKey)}</dd>
          <dt className="text-muted-foreground">Access level</dt>
          <dd>
            {createdKey.role_type === 'custom'
              ? `custom · ${createdKey.permissions?.length ?? 0} permissions`
              : createdKey.role_type}
          </dd>
          {createdKey.expires_at && (
            <>
              <dt className="text-muted-foreground">Expires</dt>
              <dd>{new Date(createdKey.expires_at).toLocaleDateString()}</dd>
            </>
          )}
          {createdKey.allowed_cidrs && createdKey.allowed_cidrs.length > 0 && (
            <>
              <dt className="text-muted-foreground">Allowed from</dt>
              <dd className="font-mono text-xs [overflow-wrap:anywhere]">
                {createdKey.allowed_cidrs.join(', ')}
              </dd>
            </>
          )}
        </dl>
        <div className="flex flex-col-reverse gap-2 sm:flex-row sm:justify-end">
          <Button
            variant="outline"
            onClick={() => navigate(`/settings/keys/${createdKey.id}`)}
          >
            View key
          </Button>
          <Button onClick={() => navigate(returnTo)}>
            {isHarnessSetup ? 'Continue harness setup' : 'All API keys'}
          </Button>
        </div>
      </CardContent>
    </Card>
  )
}

type KeyType = 'api' | 'agent'

const KEY_TYPES: Array<{ value: KeyType; title: string; description: string }> =
  [
    {
      value: 'api',
      title: 'Temps API',
      description: 'For the CLI, CI and scripts',
    },
    {
      value: 'agent',
      title: 'Agent vault access',
      description:
        'Let a coding agent on your laptop call the Anthropic API without holding the key',
    },
  ]

/** Which kind of key the page creates. */
function KeyTypePicker({
  value,
  onChange,
}: {
  value: KeyType
  onChange: (value: KeyType) => void
}) {
  return (
    <Card>
      <CardHeader>
        <CardTitle className="text-base">Key type</CardTitle>
      </CardHeader>
      <CardContent>
        <div
          role="radiogroup"
          aria-label="Key type"
          className="grid grid-cols-1 gap-2 md:grid-cols-2"
        >
          {KEY_TYPES.map((type) => (
            <button
              key={type.value}
              type="button"
              role="radio"
              aria-checked={value === type.value}
              onClick={() => onChange(type.value)}
              className={cn(
                'rounded-md border p-3 text-left text-sm transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
                value === type.value
                  ? 'border-primary bg-primary/5'
                  : 'hover:border-primary/50'
              )}
            >
              <span className="flex items-center justify-between gap-2 font-medium">
                {type.title}
                {value === type.value && (
                  <Check aria-hidden="true" className="size-4" />
                )}
              </span>
              <span className="block text-xs text-muted-foreground">
                {type.description}
              </span>
            </button>
          ))}
        </div>
      </CardContent>
    </Card>
  )
}

function FormSkeleton() {
  return (
    <div className="space-y-6" aria-hidden>
      {[0, 1].map((i) => (
        <Card key={i}>
          <CardHeader>
            <Skeleton className="h-5 w-32" />
          </CardHeader>
          <CardContent className="space-y-3">
            <Skeleton className="h-9 w-full max-w-md" />
            <Skeleton className="h-9 w-60" />
          </CardContent>
        </Card>
      ))}
    </div>
  )
}

export default function ApiKeyCreate() {
  usePageTitle('Create API key')
  const navigate = useNavigate()
  const location = useLocation()
  // Read once: the link that opened the page. After creation the query is
  // cleared from history, and the form must not re-read it.
  const [opened] = useState(() => {
    const params = new URLSearchParams(location.search)
    return {
      search: location.search,
      returnTo: safeReturnTo(params.get('returnTo')),
      type: (params.get('type') === 'agent' ? 'agent' : 'api') as KeyType,
      vault: params.get('vault') ?? undefined,
      bundle: params.get('bundle') ?? undefined,
    }
  })
  const [keyType, setKeyType] = useState<KeyType>(opened.type)
  const [createdKey, setCreatedKey] = useState<CreateApiKeyResponse | null>(
    null
  )
  const [agentKey, setAgentKey] = useState<{
    key: IssuedAgentKeyResponse
    context: AgentKeyIssuedContext
  } | null>(null)
  const catalogQuery = useQuery(getApiKeyPermissionsOptions({}))
  const userRole = useCurrentUserRole()
  const catalog = catalogQuery.data
  const ceiling = permissionCeiling(catalog?.roles, userRole)
  // Parsed once per catalogue and role; the form then keeps its own state.
  const prefill = useMemo(
    () =>
      catalog
        ? parseApiKeyLink(
            opened.search,
            catalog,
            permissionCeiling(catalog.roles, userRole)
          )
        : null,
    [catalog, opened.search, userRole]
  )

  const handleCreated = (key: CreateApiKeyResponse) => {
    setCreatedKey(key)
    // Drop the prefill query from this history entry, so reloading the page
    // shows an empty form instead of the configuration that was just created.
    navigate(location.pathname, { replace: true })
  }

  return (
    <div className="w-full min-w-0 space-y-6">
      <div className="flex items-start gap-4">
        <Button
          aria-label="Back to API keys"
          variant="ghost"
          size="icon"
          onClick={() => navigate(opened.returnTo)}
        >
          <ArrowLeft className="h-4 w-4" />
        </Button>
        <PageHeader className="min-w-0 flex-1" title="Create API key" />
      </div>
      {createdKey ? (
        <CreatedKey createdKey={createdKey} returnTo={opened.returnTo} />
      ) : agentKey ? (
        <AgentKeyIssued
          issued={agentKey.key}
          context={agentKey.context}
          done={
            <Button onClick={() => navigate(opened.returnTo)}>
              All API keys
            </Button>
          }
        />
      ) : (
        <>
          <KeyTypePicker value={keyType} onChange={setKeyType} />
          {/* Both forms stay mounted so switching back keeps what was typed. */}
          <div hidden={keyType !== 'api'}>
            {catalogQuery.isError && !catalog ? (
              <ReadFailure
                resource="API key permissions"
                error={catalogQuery.error}
                onRetry={() => void catalogQuery.refetch()}
                retrying={catalogQuery.isFetching}
              />
            ) : !catalog || !prefill ? (
              <FormSkeleton />
            ) : (
              <ApiKeyCreateForm
                key={opened.search}
                catalog={catalog}
                ceiling={ceiling}
                userRole={userRole}
                prefill={prefill}
                returnTo={opened.returnTo}
                onCreated={handleCreated}
              />
            )}
          </div>
          <div hidden={keyType !== 'agent'}>
            <AgentKeyForm
              active={keyType === 'agent'}
              initialVaultId={opened.vault}
              initialBundleId={opened.bundle}
              cancel={
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => navigate(opened.returnTo)}
                >
                  Cancel
                </Button>
              }
              onIssued={(key, context) => {
                setAgentKey({ key, context })
                navigate(location.pathname, { replace: true })
              }}
            />
          </div>
        </>
      )}
    </div>
  )
}
