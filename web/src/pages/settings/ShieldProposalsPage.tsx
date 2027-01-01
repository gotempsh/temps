// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  allowShieldProposalMutation,
  approveShieldProposalMutation,
  decideShieldProposalsMutation,
  getShieldSettingsOptions,
  listPlatformShieldEntriesQueryKey,
  listShieldProposalsOptions,
  listShieldProposalsQueryKey,
  rejectShieldProposalMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ShieldProposalResponse,
  ShieldProposalState,
} from '@/api/client/types.gen'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { EmptyState } from '@/components/ui/empty-state'
import { ReadFailure } from '@/components/ui/read-failure'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { shieldVerdictBadge } from '@/lib/shield'
import { cn } from '@/lib/utils'
import {
  Callout,
  DataTable,
  defineFilters,
  FilterBar,
  fmtDateTime,
  fmtNumber,
  fmtRelativeTime,
  PageHeader,
  useFilterState,
  useUrlState,
  type DataTableColumn,
} from '@temps-sdk/ds'
import {
  keepPreviousData,
  useMutation,
  useMutationState,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import {
  Check,
  Inbox,
  Layers,
  MoreHorizontal,
  ShieldBan,
  ShieldCheck,
  ShieldX,
  TimerOff,
  X,
  type LucideIcon,
} from 'lucide-react'
import { useEffect, useState } from 'react'
import { Link } from 'react-router'
import { toast } from 'sonner'

/** What the page keeps in the address beside its filters. */
type UrlKey = 'state' | 'status' | 'page' | 'per_page'

type StateFilter = ShieldProposalState | 'all'

/**
 * The lists of the page, as tabs: each row is in exactly one of the first
 * four, so the choice is a view with a default and not a filter to remove.
 */
const STATES: ReadonlyArray<{
  value: StateFilter
  label: string
  icon: LucideIcon
}> = [
  { value: 'review', label: 'To review', icon: Inbox },
  { value: 'active', label: 'Active bans', icon: ShieldBan },
  { value: 'ended', label: 'Ended bans', icon: TimerOff },
  { value: 'rejected', label: 'Rejected', icon: ShieldX },
  { value: 'all', label: 'All', icon: Layers },
]

/** The one thing `GET /settings/shield/proposals` matches text against. */
const proposalFilters = defineFilters({
  groups: ['Subject'],
  fields: [
    {
      id: 'q',
      label: 'Address or fingerprint',
      group: 'Subject',
      kind: 'text',
      mono: true,
      operators: { contains: 'q' },
    },
  ],
  search: {
    field: 'q',
    operator: 'contains',
    placeholder: 'Search proposals…',
    // What the endpoint accepts; longer text is a 400.
    maxLength: 64,
  },
})

/**
 * Links from before automatic bans chose a decision with `?status=`. An
 * approved proposal is an active ban.
 */
const LEGACY_STATUS: ReadonlyMap<string, StateFilter> = new Map([
  ['approved', 'active'],
  ['rejected', 'rejected'],
  ['all', 'all'],
])

const EMPTY_COPY: Record<StateFilter, { title: string; description: string }> =
  {
    review: {
      title: 'No proposals to review',
      description:
        'When an address sends exploit probes or keeps failing challenges, Shield proposes acting on it here.',
    },
    active: {
      title: 'Nobody is banned',
      description:
        'Addresses you approve, and those Shield bans on its own, show here while the ban runs.',
    },
    ended: {
      title: 'No ended bans',
      description:
        'A ban that ran out stays here while its evidence lasts; its next ban lasts longer.',
    },
    rejected: {
      title: 'No rejected proposals',
      description: 'Proposals you reject and bans you lift show here.',
    },
    all: {
      title: 'No bans or proposals',
      description: 'Shield has learned nothing that is still current.',
    },
  }

const PAGE_SIZES = [10, 25, 50, 100] as const
const DEFAULT_PAGE_SIZE = 25

/** Time left on a ban moves on without the page being touched. */
const REFRESH_MS = 30_000

/** Where learning and automatic bans are set. */
const SHIELD_SETTINGS = '/settings/security#shield'

const IPV4 = /^[\d.]+$/

/** Whether the rule, not a person, is what bans it now. */
function bannedByRule(proposal: ShieldProposalResponse) {
  return proposal.state === 'active' && proposal.status === 'pending'
}

/**
 * What is done to it now or, while it waits, what approving it does. An
 * address the rule only challenged is approved as a challenge, whether that
 * ban still runs or has ended. A ban from before the proposal was first
 * seen was for an earlier one, and does not count.
 */
function currentVerdict(proposal: ShieldProposalResponse) {
  const { ban } = proposal
  if (ban && bannedByRule(proposal)) return ban.verdict
  const challenged =
    ban?.verdict === 'challenge' &&
    Date.parse(ban.since) >= Date.parse(proposal.first_seen)
  return proposal.status !== 'approved' && challenged
    ? 'challenge'
    : proposal.verdict
}

/** Marks the decisions made on one row, so every one in flight is found. */
const ROW_DECISION = ['shield-proposal', 'row-decision'] as const
interface RowDecision {
  path: { proposal_id: number }
}

/** Coloured only while it acts, or would once approved. */
function verdictBadge(proposal: ShieldProposalResponse) {
  return proposal.state === 'active' || proposal.state === 'review'
    ? shieldVerdictBadge(currentVerdict(proposal))
    : 'neutral-subtle'
}

/** Who decided and until when, in one line. */
function stateLine(proposal: ShieldProposalResponse) {
  const { ban } = proposal
  switch (proposal.state) {
    case 'active':
      return ban && bannedByRule(proposal)
        ? `Automatic ban ${ban.offences}, ends ${fmtRelativeTime(ban.until)}`
        : `Approved, ends ${fmtRelativeTime(proposal.expires_at)}`
    case 'ended':
      return ban ? `Ban ended ${fmtRelativeTime(ban.until)}` : 'Ban ended'
    case 'rejected':
      return `Rejected, kept until ${fmtDateTime(proposal.expires_at)}`
    default:
      return `Waits for you, expires ${fmtRelativeTime(proposal.expires_at)}`
  }
}

function positive(value: string | undefined, fallback: number) {
  const parsed = Number(value)
  return Number.isInteger(parsed) && parsed > 0 ? parsed : fallback
}

/**
 * What fleet learning found (ADR 066 D9): addresses and fingerprints Shield
 * bans now, on its own or because an instance admin approved it, and those
 * that wait for review. A decision can be changed until it expires.
 * Route: /settings/shield-proposals.
 */
export function ShieldProposalsPage() {
  const { setBreadcrumbs } = useBreadcrumbs()
  const queryClient = useQueryClient()
  const url = useUrlState<UrlKey>()
  const filters = useFilterState(proposalFilters)
  const state: StateFilter =
    STATES.find((option) => option.value === url.state.state)?.value ??
    LEGACY_STATUS.get(url.state.status ?? '') ??
    'review'
  const requestedSize = positive(url.state.per_page, DEFAULT_PAGE_SIZE)
  const pageSize = (PAGE_SIZES as readonly number[]).includes(requestedSize)
    ? requestedSize
    : DEFAULT_PAGE_SIZE
  const page = positive(url.state.page, 1)
  const q = filters.values.q?.value.trim() ?? ''

  usePageTitle('Bans & proposals')
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Bans & proposals' },
    ])
  }, [setBreadcrumbs])

  const settings = useQuery({ ...getShieldSettingsOptions() })
  const learning = settings.data?.share_observations ?? true
  const autoBan = settings.data?.auto_ban.enabled
  const proposals = useQuery({
    ...listShieldProposalsOptions({
      query: {
        ...(state === 'all' ? {} : { state }),
        ...(q === '' ? {} : { q }),
        page,
        page_size: pageSize,
      },
    }),
    // The rows stay while the next page loads, so the table does not jump.
    placeholderData: keepPreviousData,
    refetchInterval: REFRESH_MS,
  })
  const rows = proposals.data?.items ?? []
  // Rows that left the page are no longer selected: only what is on screen
  // is ever decided in bulk.
  const [picked, setPicked] = useState<ReadonlySet<number>>(new Set())
  const selected = rows.filter((row) => picked.has(row.id))
  const allSelected = rows.length > 0 && selected.length === rows.length
  const allActive = selected.every((row) => row.state === 'active')
  const pick = (ids: number[], on: boolean) =>
    setPicked((previous) => {
      const next = new Set(previous)
      for (const id of ids) {
        if (on) next.add(id)
        else next.delete(id)
      }
      return next
    })
  const total = proposals.data?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / pageSize))
  // Deciding the last row of the last page, or a stale `?page=`, points
  // past the end: go to the new last page.
  const pastEnd =
    proposals.data !== undefined &&
    !proposals.isPlaceholderData &&
    page > totalPages
  useEffect(() => {
    if (pastEnd) url.patch({ page: totalPages === 1 ? undefined : totalPages })
  }, [pastEnd, totalPages, url])

  const invalidate = () =>
    queryClient.invalidateQueries({ queryKey: listShieldProposalsQueryKey() })
  const approve = useMutation({
    ...approveShieldProposalMutation(),
    mutationKey: ROW_DECISION,
    meta: { errorTitle: 'Failed to approve the proposal' },
    onSuccess: (saved) => {
      toast.success(
        `${saved.subject} is ${saved.verdict === 'block' ? 'blocked' : 'challenged'} on every service in selective and attack mode until ${fmtDateTime(saved.expires_at)}`
      )
      void invalidate()
    },
  })
  const reject = useMutation({
    ...rejectShieldProposalMutation(),
    mutationKey: ROW_DECISION,
    meta: { errorTitle: 'Failed to reject the proposal' },
    onSuccess: (saved) => {
      toast.success(
        saved.ban
          ? `${saved.subject} is no longer banned`
          : `Rejected the proposal for ${saved.subject}`
      )
      void invalidate()
    },
  })
  const allow = useMutation({
    ...allowShieldProposalMutation(),
    mutationKey: ROW_DECISION,
    meta: { errorTitle: 'Failed to allow it' },
    onSuccess: ({ proposal }) => {
      toast.success(
        `Shield always lets ${proposal.subject} through; remove its platform entry to undo`
      )
      void invalidate()
      void queryClient.invalidateQueries({
        queryKey: listPlatformShieldEntriesQueryKey(),
      })
    },
  })
  const decide = useMutation({
    ...decideShieldProposalsMutation(),
    meta: { errorTitle: 'Failed to decide the selection' },
    onSuccess: ({ decided, missing }, { body }) => {
      const done = `${body.status === 'approved' ? 'Approved' : 'Rejected'} ${decided.length.toLocaleString()}`
      if (missing.length > 0) {
        toast.warning(
          `${done}; ${missing.length.toLocaleString()} had already expired`
        )
      } else {
        toast.success(done)
      }
      setPicked(new Set())
      void invalidate()
    },
  })
  const decideSelected = (status: 'approved' | 'rejected') =>
    decide.mutate({
      body: { proposal_ids: selected.map((row) => row.id), status },
    })
  // Every row decision still in flight, not only the newest: a hook reports
  // just its last call, and an earlier one may still be unanswered.
  const inFlight = useMutationState({
    filters: { mutationKey: ROW_DECISION, status: 'pending' },
    select: (mutation) =>
      (mutation.state.variables as RowDecision | undefined)?.path.proposal_id,
  })
  const busy = (proposal: ShieldProposalResponse) =>
    decide.isPending || inFlight.includes(proposal.id)
  // A row still being decided on its own is not decided again with the rest:
  // whichever answer came last would win.
  const deciding = decide.isPending || selected.some(busy)

  const columns: DataTableColumn<ShieldProposalResponse>[] = [
    {
      key: 'select',
      className: 'w-10',
      header: (
        <Checkbox
          aria-label="Select this page"
          disabled={rows.length === 0}
          checked={
            allSelected ? true : selected.length > 0 ? 'indeterminate' : false
          }
          onCheckedChange={(value) =>
            pick(
              rows.map((row) => row.id),
              value === true
            )
          }
        />
      ),
      render: (proposal) => (
        <Checkbox
          aria-label={`Select ${proposal.subject}`}
          checked={picked.has(proposal.id)}
          onCheckedChange={(value) => pick([proposal.id], value === true)}
        />
      ),
    },
    {
      key: 'subject',
      header: 'Subject',
      className: 'max-w-xs',
      render: (proposal) => (
        <>
          {/* An IPv4 address always fits; the longer ones may break. */}
          <span
            className={cn(
              'font-mono text-xs',
              IPV4.test(proposal.subject)
                ? 'whitespace-nowrap'
                : '[overflow-wrap:anywhere]'
            )}
          >
            {proposal.subject}
          </span>
          <span className="block text-xs text-muted-foreground">
            {proposal.kind === 'ja4' ? 'JA4 fingerprint' : 'Address'}
          </span>
          {/* What the columns hidden at this width would say. */}
          <Badge variant={verdictBadge(proposal)} className="my-1 @xl:hidden">
            {currentVerdict(proposal)}
          </Badge>
          <span className="block text-xs text-muted-foreground @3xl:hidden">
            {proposal.reason}
          </span>
          <span className="block text-xs text-muted-foreground @xl:hidden">
            {stateLine(proposal)}
          </span>
        </>
      ),
    },
    {
      key: 'verdict',
      header: 'Action',
      className: 'hidden @xl:table-cell',
      render: (proposal) => (
        <Badge variant={verdictBadge(proposal)}>
          {currentVerdict(proposal)}
        </Badge>
      ),
    },
    {
      key: 'state',
      header: 'Status',
      className: 'hidden @xl:table-cell text-muted-foreground',
      render: (proposal) => stateLine(proposal),
    },
    {
      key: 'why',
      header: 'Why',
      className: 'hidden max-w-sm text-muted-foreground @3xl:table-cell',
      render: (proposal) => (
        <>
          {proposal.reason}
          <span className="block text-xs">
            {fmtNumber(proposal.hits)}{' '}
            {proposal.hits === 1 ? 'event' : 'events'}, last{' '}
            {fmtRelativeTime(proposal.last_seen)}
          </span>
        </>
      ),
    },
    {
      key: 'decision',
      header: <span className="sr-only">Actions</span>,
      className: 'text-right',
      render: (proposal) => (
        <div className="flex flex-col items-end justify-end gap-1 @md:flex-row @md:items-center @xl:gap-2">
          {proposal.status !== 'approved' && (
            <Button
              type="button"
              size="sm"
              variant={proposal.state === 'review' ? 'default' : 'outline'}
              disabled={busy(proposal)}
              title={`${currentVerdict(proposal) === 'block' ? 'Block' : 'Challenge'} it until ${fmtDateTime(proposal.expires_at)}`}
              aria-label={`${bannedByRule(proposal) ? 'Keep banned' : 'Approve'} ${proposal.subject}`}
              onClick={() =>
                approve.mutate({ path: { proposal_id: proposal.id } })
              }
            >
              <Check className="h-4 w-4" />
              <span className="ml-1 sr-only @4xl:not-sr-only">
                {bannedByRule(proposal) ? 'Keep' : 'Approve'}
              </span>
            </Button>
          )}
          {proposal.status !== 'rejected' && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={busy(proposal)}
              aria-label={`${proposal.state === 'active' ? 'Unban' : 'Reject'} ${proposal.subject}`}
              onClick={() =>
                reject.mutate({ path: { proposal_id: proposal.id } })
              }
            >
              <X className="h-4 w-4" />
              <span className="ml-1 sr-only @4xl:not-sr-only">
                {proposal.state === 'active' ? 'Unban' : 'Reject'}
              </span>
            </Button>
          )}
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button
                type="button"
                size="sm"
                variant="ghost"
                disabled={busy(proposal)}
                aria-label={`More for ${proposal.subject}`}
              >
                <MoreHorizontal className="h-4 w-4" />
              </Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end">
              <DropdownMenuItem
                onSelect={() =>
                  allow.mutate({ path: { proposal_id: proposal.id } })
                }
              >
                <ShieldCheck className="h-4 w-4" />
                Always allow
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
      ),
    },
  ]

  const isFiltered = q !== ''

  const isLoading = proposals.data === undefined && !proposals.error

  // The settings layout is the page container, so this renders the header,
  // toolbar and table inside it rather than a second shell (`Ledger`).
  return (
    <div className="space-y-6">
      <PageHeader
        title="Bans & proposals"
        description="Bans apply to services in selective or attack mode."
      />
      <div className="space-y-4">
        {!learning && (
          <Callout tone="warning" title="Learning is off">
            No ban here applies, and Shield proposes nothing new, until you turn
            on{' '}
            <Link to={SHIELD_SETTINGS} className="underline">
              Learn from attacks across all services
            </Link>
            .
          </Callout>
        )}
        {learning && autoBan === false && (
          <Callout title="Every proposal waits for you">
            Shield can ban repeat attackers on its own, for longer each time.{' '}
            <Link to={SHIELD_SETTINGS} className="underline">
              Set up automatic bans
            </Link>
          </Callout>
        )}
        <Tabs
          className="space-y-4"
          value={state}
          onValueChange={(value) =>
            url.patch({
              state: value === 'review' ? undefined : value,
              status: undefined,
              page: undefined,
            })
          }
        >
          <TabsList aria-label="Show proposals" className="flex-wrap gap-y-0">
            {STATES.map((option) => (
              <TabsTrigger
                key={option.value}
                value={option.value}
                icon={option.icon}
              >
                {option.label}
              </TabsTrigger>
            ))}
          </TabsList>
          {/* One panel, that of the list shown: the search, the rows and
              their pages are what the selected tab controls. The search box
              is its first stop, so the panel itself takes no focus. */}
          <TabsContent value={state} tabIndex={-1} className="mt-0 space-y-6">
            <div className="space-y-4">
              <FilterBar
                schema={proposalFilters}
                state={filters}
                noun="bans and proposals"
                trailing={
                  selected.length > 0 ? (
                    <div
                      role="group"
                      aria-label="Selected"
                      className="flex flex-wrap items-center gap-2"
                    >
                      <span className="text-sm text-muted-foreground">
                        {selected.length.toLocaleString()} selected
                      </span>
                      <Button
                        type="button"
                        size="sm"
                        disabled={deciding}
                        title={
                          allActive
                            ? 'Keep blocking or challenging every selected row, as it is now, until it expires'
                            : 'Block or challenge every selected row, as it shows, until it expires'
                        }
                        onClick={() => decideSelected('approved')}
                      >
                        {allActive ? 'Keep banned' : 'Approve selected'}
                      </Button>
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        disabled={deciding}
                        title="Reject every selected row, ending its ban"
                        onClick={() => decideSelected('rejected')}
                      >
                        {allActive ? 'Unban selected' : 'Reject selected'}
                      </Button>
                    </div>
                  ) : undefined
                }
              />
              {proposals.error ? (
                <ReadFailure
                  resource="Bans and proposals"
                  error={proposals.error}
                  cached={proposals.data !== undefined}
                  onRetry={() => proposals.refetch()}
                  retrying={proposals.isFetching}
                />
              ) : null}
            </div>
            {!isLoading && rows.length === 0 ? (
              proposals.error ? null : (
                <EmptyState
                  size="compact"
                  icon={Inbox}
                  title={
                    isFiltered ? 'Nothing matches' : EMPTY_COPY[state].title
                  }
                  description={
                    isFiltered
                      ? `No address or fingerprint here contains “${q}”.`
                      : EMPTY_COPY[state].description
                  }
                  action={
                    isFiltered ? (
                      <Button variant="outline" onClick={() => filters.clear()}>
                        Clear search
                      </Button>
                    ) : state === 'review' ? (
                      <Button
                        variant="outline"
                        onClick={() =>
                          url.patch({ state: 'active', page: undefined })
                        }
                      >
                        View active bans
                      </Button>
                    ) : undefined
                  }
                />
              )
            ) : (
              <DataTable
                columns={columns}
                rows={rows}
                rowKey={(proposal) => proposal.id}
                isLoading={isLoading}
                pagination={
                  total > 0
                    ? {
                        page: Math.min(page, totalPages),
                        pageSize,
                        total,
                        totalPages,
                        pageSizeOptions: PAGE_SIZES,
                        ariaLabel: 'Proposals pagination',
                        pageSizeAriaLabel: 'Proposals per page',
                        onPageChange: (next) =>
                          url.patch({ page: next === 1 ? undefined : next }),
                        onPageSizeChange: (next) =>
                          url.patch({
                            per_page:
                              next === DEFAULT_PAGE_SIZE ? undefined : next,
                            page: undefined,
                          }),
                      }
                    : undefined
                }
              />
            )}
          </TabsContent>
        </Tabs>
      </div>
    </div>
  )
}
