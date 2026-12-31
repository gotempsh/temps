// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getProjects,
  type InboundAddressResponse,
  type ProjectResponse,
} from '@/api/client'
import { ServiceIcon } from '@/components/project/ServiceIcon'
import { ProjectSelect } from '@/components/project/ProjectSelect'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { EmptyState } from '@/components/ui/empty-state'
import {
  Form,
  FormControl,
  FormDescription,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AtSign, Loader2, Plus, Trash2 } from 'lucide-react'
import { useState } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
import { z } from 'zod'
import {
  addAddress,
  fetchAddresses,
  inboundKeys,
  removeAddress,
} from './inbound-queries'
import type { AddressDomain, useAddressDomains } from './useAddressDomains'

export interface AddressDraft {
  inboundDomainId: number
  localPart: string
}

interface InboundAddressesProps {
  /** Receiving domains the viewer may add addresses on. */
  domains: ReturnType<typeof useAddressDomains>
  /** Open "Add address" prefilled (from the unrouted log); null = closed. */
  draft: AddressDraft | null
  onDraftChange: (draft: AddressDraft | null) => void
}

export function InboundAddresses({
  domains,
  draft,
  onDraftChange,
}: InboundAddressesProps) {
  const queryClient = useQueryClient()
  const [page, setPage] = useState(1)
  const [deleting, setDeleting] = useState<InboundAddressResponse | null>(null)
  const addresses = useQuery({
    queryKey: inboundKeys.addresses(page),
    queryFn: () => fetchAddresses(page),
  })
  const remove = useMutation({
    mutationFn: (id: number) => removeAddress(id),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: inboundKeys.all })
      toast.success(`Deleted ${deleting?.address ?? 'the address'}`)
      setDeleting(null)
    },
    onError: (error: Error) => {
      setDeleting(null)
      toast.error('Could not delete the address', {
        description: error.message,
      })
    },
  })
  // Names for the projects on this page (100 covers most installs; a
  // project outside it shows its ID).
  const projects = useQuery({
    queryKey: ['projects', 'names', 100],
    queryFn: async () =>
      (await getProjects({ query: { per_page: 100 } })).data?.projects ?? [],
  })
  const projectById = new Map<number, ProjectResponse>(
    (projects.data ?? []).map((project) => [project.id, project])
  )
  const firstDomain = domains.available[0]?.domain
  const data = addresses.data

  return (
    <div className="@container space-y-4">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <h2 className="text-base font-semibold">Addresses</h2>
        <Button
          size="sm"
          disabled={!firstDomain}
          onClick={() =>
            firstDomain &&
            onDraftChange({ inboundDomainId: firstDomain.id, localPart: '' })
          }
        >
          <Plus className="h-4 w-4" />
          Add address
        </Button>
      </div>

      {domains.error ? (
        <p className="text-sm text-destructive">{domains.error.message}</p>
      ) : (
        !domains.isPending &&
        !firstDomain && (
          <p className="text-sm text-muted-foreground">
            To add an address, ask an administrator to link a receiving domain
            to your service.
          </p>
        )
      )}

      {addresses.isPending && (
        <div className="space-y-2">
          {[1, 2].map((i) => (
            <Skeleton key={i} className="h-12 w-full" />
          ))}
        </div>
      )}
      {addresses.isError && (
        <p className="text-sm text-destructive">{addresses.error.message}</p>
      )}
      {data && data.total === 0 && (
        <EmptyState
          size="compact"
          icon={AtSign}
          title="No addresses yet"
          description="Mail is kept only for addresses you add, each owned by a project. Its webhooks get email.received."
        />
      )}
      {data && data.total > 0 && (
        <div className="rounded-md border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Address</TableHead>
                <TableHead className="hidden @xl:table-cell">Project</TableHead>
                <TableHead className="hidden @2xl:table-cell">
                  Suspicious mail
                </TableHead>
                <TableHead className="w-12">
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {data.data.map((address) => (
                <TableRow key={address.id}>
                  <TableCell>
                    <div className="font-mono text-sm [overflow-wrap:anywhere]">
                      {address.address ?? address.local_part}
                    </div>
                    {address.name && (
                      <div className="text-xs text-muted-foreground">
                        {address.name}
                      </div>
                    )}
                    <div className="text-xs text-muted-foreground @xl:hidden">
                      {projectById.get(address.project_id)?.name ??
                        `Project ${address.project_id}`}
                    </div>
                  </TableCell>
                  <TableCell className="hidden @xl:table-cell">
                    <ProjectName
                      project={projectById.get(address.project_id)}
                      id={address.project_id}
                    />
                  </TableCell>
                  <TableCell className="hidden @2xl:table-cell">
                    {address.deliver_suspicious ? (
                      <Badge variant="secondary">Announced</Badge>
                    ) : (
                      <span className="text-muted-foreground">Stored only</span>
                    )}
                  </TableCell>
                  <TableCell>
                    <Button
                      variant="ghost"
                      size="icon"
                      aria-label={`Delete ${address.address ?? address.local_part}`}
                      onClick={() => setDeleting(address)}
                    >
                      <Trash2 className="h-4 w-4" />
                    </Button>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
      {data && data.total_pages > 1 && (
        <ResponsivePagination
          page={page}
          pageSize={data.page_size}
          total={data.total}
          totalPages={data.total_pages}
          onPageChange={setPage}
          ariaLabel="Addresses pagination"
        />
      )}

      <AddAddressDialog
        domains={domains.available}
        draft={draft}
        onOpenChange={(open) => !open && onDraftChange(null)}
      />
      <ConfirmDeleteDialog
        open={deleting !== null}
        onOpenChange={(open) => !open && setDeleting(null)}
        resourceType="address"
        resourceName={deleting?.address ?? deleting?.local_part ?? ''}
        consequences="New mail to it is logged as unrouted. Mail already received stays with its project until it expires."
        isPending={remove.isPending}
        onConfirm={() => deleting && remove.mutate(deleting.id)}
      />
    </div>
  )
}

function ProjectName({
  project,
  id,
}: {
  project?: ProjectResponse
  id: number
}) {
  if (!project)
    return <span className="text-muted-foreground">Project {id}</span>
  return (
    <span className="flex items-center gap-2">
      <ServiceIcon service={project} size="xs" />
      <span className="truncate">{project.name}</span>
    </span>
  )
}

const addressSchema = z.object({
  inbound_domain_id: z.number().int().positive(),
  project_id: z
    .number({ error: 'Choose the project that owns this mail' })
    .int()
    .positive(),
  local_part: z
    .string()
    .trim()
    .min(1, 'Enter the part before @')
    .max(64, 'At most 64 characters')
    .regex(
      /^[A-Za-z0-9._-]+$/,
      'Letters, digits, dots, dashes and underscores only'
    )
    .refine(
      (v) => !v.startsWith('.') && !v.endsWith('.') && !v.includes('..'),
      {
        message: 'Dots cannot start, end or repeat',
      }
    ),
  name: z.string().trim().max(200).optional(),
  deliver_suspicious: z.boolean(),
})
type AddressForm = z.infer<typeof addressSchema>

function AddAddressDialog({
  domains,
  draft,
  onOpenChange,
}: {
  domains: AddressDomain[]
  draft: AddressDraft | null
  onOpenChange: (open: boolean) => void
}) {
  const queryClient = useQueryClient()
  const form = useForm<z.input<typeof addressSchema>, unknown, AddressForm>({
    resolver: zodResolver(addressSchema),
    values: {
      inbound_domain_id: draft?.inboundDomainId ?? domains[0]?.domain.id ?? 0,
      project_id: undefined as unknown as number,
      local_part: draft?.localPart ?? '',
      name: '',
      deliver_suspicious: false,
    },
  })
  const create = useMutation({
    mutationFn: (values: AddressForm) =>
      addAddress(values.inbound_domain_id, {
        project_id: values.project_id,
        local_part: values.local_part,
        name: values.name || undefined,
        deliver_suspicious: values.deliver_suspicious,
      }),
    onSuccess: (address) => {
      void queryClient.invalidateQueries({ queryKey: inboundKeys.all })
      toast.success(`${address.address ?? address.local_part} keeps mail now`)
      onOpenChange(false)
    },
    onError: (error: Error) =>
      toast.error('Could not create the address', {
        description: error.message,
      }),
  })
  const selectedDomainId = useWatch({
    control: form.control,
    name: 'inbound_domain_id',
  })
  const selected = domains.find((d) => d.domain.id === selectedDomainId)
  const selectedDomain = selected?.domain
  const chooseDomain = (id: number) => {
    form.setValue('inbound_domain_id', id)
    const allowed = domains.find((d) => d.domain.id === id)?.projectIds
    const project = form.getValues('project_id') as number | undefined
    if (allowed && project !== undefined && !allowed.includes(project)) {
      form.setValue('project_id', undefined as unknown as number)
    }
  }

  return (
    <Dialog open={draft !== null} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>Add address</DialogTitle>
        </DialogHeader>
        <Form {...form}>
          <form
            className="space-y-4"
            onSubmit={form.handleSubmit((values) => create.mutate(values))}
          >
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-[1fr_auto_1fr] sm:items-start">
              <FormField
                control={form.control}
                name="local_part"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Address</FormLabel>
                    <FormControl>
                      <Input
                        placeholder="support"
                        autoComplete="off"
                        {...field}
                      />
                    </FormControl>
                    <FormMessage />
                  </FormItem>
                )}
              />
              <span className="hidden pt-8 text-muted-foreground sm:block">
                @
              </span>
              <FormField
                control={form.control}
                name="inbound_domain_id"
                render={({ field }) => (
                  <FormItem>
                    <FormLabel>Domain</FormLabel>
                    <Select
                      value={String(field.value)}
                      onValueChange={(value) => chooseDomain(Number(value))}
                    >
                      <FormControl>
                        <SelectTrigger className="w-full">
                          <SelectValue />
                        </SelectTrigger>
                      </FormControl>
                      <SelectContent>
                        {domains.map(({ domain }) => (
                          <SelectItem key={domain.id} value={String(domain.id)}>
                            {domain.domain}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                    <FormMessage />
                  </FormItem>
                )}
              />
            </div>
            <FormField
              control={form.control}
              name="project_id"
              render={({ field }) => (
                <FormItem>
                  <FormLabel>Project</FormLabel>
                  <FormControl>
                    <ProjectSelect
                      ariaLabel="Project that owns this mail"
                      allowAll={false}
                      onlyIds={selected?.projectIds}
                      value={(field.value as number | undefined) ?? null}
                      onValueChange={(id) => field.onChange(id ?? undefined)}
                      placeholder="Select project…"
                      className="w-full"
                    />
                  </FormControl>
                  <FormDescription>
                    Its webhooks receive email.received for this address.
                  </FormDescription>
                  <FormMessage />
                </FormItem>
              )}
            />
            <FormField
              control={form.control}
              name="name"
              render={({ field }) => (
                <FormItem>
                  <FormLabel>Name (optional)</FormLabel>
                  <FormControl>
                    <Input placeholder="Support inbox" {...field} />
                  </FormControl>
                  <FormMessage />
                </FormItem>
              )}
            />
            <FormField
              control={form.control}
              name="deliver_suspicious"
              render={({ field }) => (
                <FormItem className="flex items-start justify-between gap-4 rounded-md border p-3">
                  <div className="space-y-1">
                    <FormLabel>Announce suspicious mail</FormLabel>
                    <FormDescription>
                      Spam and DMARC failures are always stored; on, they also
                      trigger email.received. Mail with a virus never does.
                    </FormDescription>
                  </div>
                  <FormControl>
                    <Switch
                      checked={field.value}
                      onCheckedChange={field.onChange}
                    />
                  </FormControl>
                </FormItem>
              )}
            />
            {selectedDomain && selectedDomain.status !== 'active' && (
              <p className="text-sm text-muted-foreground">
                {selectedDomain.domain} is not receiving yet; mail starts once
                setup finishes.
              </p>
            )}
            <DialogFooter>
              <Button
                type="button"
                variant="outline"
                onClick={() => onOpenChange(false)}
              >
                Cancel
              </Button>
              <Button type="submit" disabled={create.isPending}>
                {create.isPending && (
                  <Loader2 className="h-4 w-4 animate-spin" />
                )}
                Add address
              </Button>
            </DialogFooter>
          </form>
        </Form>
      </DialogContent>
    </Dialog>
  )
}
