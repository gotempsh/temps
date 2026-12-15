// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  InboundDomainResponse,
  InboundMessageResponse,
} from '@/api/client'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { EmptyState } from '@/components/ui/empty-state'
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
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { useQuery } from '@tanstack/react-query'
import { format, formatDistanceToNow } from 'date-fns'
import { AlertCircle, Download, Inbox, ShieldAlert } from 'lucide-react'
import { useState } from 'react'
import {
  formatBytes,
  isSuspicious,
  sandboxedHtml,
  senderLabel,
  verdictTone,
} from './inbound-format'
import { fetchMessage, fetchMessages, inboundKeys } from './inbound-queries'

const PAGE_SIZE = 20

export function InboundMessages({
  domains,
}: {
  domains: InboundDomainResponse[]
}) {
  const [domainId, setDomainId] = useState<number>()
  const [from, setFrom] = useState('')
  const [page, setPage] = useState(1)
  const [openId, setOpenId] = useState<string | null>(null)
  const filters = {
    inbound_domain_id: domainId,
    from: from.trim() || undefined,
    page,
    page_size: PAGE_SIZE,
  }
  const messages = useQuery({
    queryKey: inboundKeys.messages(filters),
    queryFn: () => fetchMessages(filters),
  })
  const data = messages.data
  const filtered = domainId !== undefined || from.trim() !== ''

  return (
    <div className="@container space-y-4">
      <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
        <h2 className="text-base font-semibold">Received mail</h2>
        <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap">
          <Input
            aria-label="Filter by sender"
            placeholder="Sender contains…"
            value={from}
            onChange={(event) => {
              setFrom(event.target.value)
              setPage(1)
            }}
            className="w-full sm:w-[200px]"
          />
          {domains.length > 1 && (
            <Select
              value={domainId?.toString() ?? 'all'}
              onValueChange={(value) => {
                setDomainId(value === 'all' ? undefined : Number(value))
                setPage(1)
              }}
            >
              <SelectTrigger
                aria-label="Filter by domain"
                className="w-full sm:w-[200px]"
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="all">All domains</SelectItem>
                {domains.map((domain) => (
                  <SelectItem key={domain.id} value={String(domain.id)}>
                    {domain.domain}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          )}
        </div>
      </div>

      {messages.isPending && (
        <div className="space-y-2">
          {[1, 2, 3].map((i) => (
            <Skeleton key={i} className="h-14 w-full" />
          ))}
        </div>
      )}
      {messages.isError && (
        <p className="text-sm text-destructive">{messages.error.message}</p>
      )}
      {data && data.total === 0 && (
        <EmptyState
          size="compact"
          icon={Inbox}
          title={
            filtered ? 'No mail matches these filters' : 'No mail received yet'
          }
          description={
            filtered
              ? 'Try another sender or domain.'
              : 'Send a message to one of your addresses, or run the round-trip test from Health.'
          }
        />
      )}
      {data && data.total > 0 && (
        <div className="rounded-md border">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Message</TableHead>
                <TableHead className="hidden @xl:table-cell">To</TableHead>
                <TableHead className="hidden @2xl:table-cell">
                  Received
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {data.data.map((message) => (
                <TableRow key={message.id}>
                  <TableCell className="max-w-[360px]">
                    <button
                      type="button"
                      className="block w-full text-left font-medium hover:underline"
                      onClick={() => setOpenId(message.id)}
                    >
                      <span className="flex items-center gap-2">
                        {isSuspicious(message) && (
                          <ShieldAlert
                            className="h-4 w-4 shrink-0 text-destructive"
                            aria-label="Failed a spam, virus or DMARC check"
                          />
                        )}
                        <span className="truncate">
                          {message.subject || '(no subject)'}
                        </span>
                      </span>
                    </button>
                    <div className="truncate text-xs text-muted-foreground">
                      {senderLabel(message)}
                    </div>
                    <div className="truncate text-xs text-muted-foreground @xl:hidden">
                      to {message.recipient} ·{' '}
                      {formatDistanceToNow(new Date(message.received_at), {
                        addSuffix: true,
                      })}
                    </div>
                  </TableCell>
                  <TableCell className="hidden max-w-[220px] @xl:table-cell">
                    <div className="truncate font-mono text-xs">
                      {message.recipient}
                    </div>
                    {message.plus_tag && (
                      <Badge variant="outline" className="mt-1">
                        +{message.plus_tag}
                      </Badge>
                    )}
                  </TableCell>
                  <TableCell className="hidden text-sm text-muted-foreground @2xl:table-cell">
                    {formatDistanceToNow(new Date(message.received_at), {
                      addSuffix: true,
                    })}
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
          pageSize={PAGE_SIZE}
          total={data.total}
          totalPages={data.total_pages}
          onPageChange={setPage}
          ariaLabel="Received mail pagination"
        />
      )}

      <MessageDialog
        id={openId}
        onOpenChange={(open) => !open && setOpenId(null)}
      />
    </div>
  )
}

function MessageDialog({
  id,
  onOpenChange,
}: {
  id: string | null
  onOpenChange: (open: boolean) => void
}) {
  const message = useQuery({
    queryKey: inboundKeys.message(id ?? ''),
    queryFn: () => fetchMessage(id ?? ''),
    enabled: id !== null,
  })
  const data = message.data
  return (
    <Dialog open={id !== null} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[90vh] overflow-y-auto sm:max-w-3xl">
        <DialogHeader>
          <DialogTitle className="[overflow-wrap:anywhere]">
            {data ? data.subject || '(no subject)' : 'Message'}
          </DialogTitle>
          <DialogDescription className="[overflow-wrap:anywhere]">
            {data
              ? `${senderLabel(data)} → ${data.recipient} · ${format(new Date(data.received_at), 'PPpp')}`
              : ' '}
          </DialogDescription>
        </DialogHeader>
        {message.isPending && (
          <div className="space-y-2">
            <Skeleton className="h-6 w-1/2" />
            <Skeleton className="h-64 w-full" />
          </div>
        )}
        {message.isError && (
          <p className="flex items-center gap-2 text-sm text-destructive">
            <AlertCircle className="h-4 w-4" />
            {message.error.message}
          </p>
        )}
        {data && <MessageBody message={data} />}
      </DialogContent>
    </Dialog>
  )
}

function Verdict({ label, value }: { label: string; value?: string | null }) {
  const tone = verdictTone(value)
  const variant =
    tone === 'ok' ? 'outline' : tone === 'bad' ? 'destructive' : 'secondary'
  return (
    <Badge variant={variant}>
      {label}: {value ?? 'n/a'}
    </Badge>
  )
}

function MessageBody({ message }: { message: InboundMessageResponse }) {
  const hasHtml = Boolean(message.html_body)
  return (
    <div className="space-y-4 text-sm">
      <div className="flex flex-wrap gap-2">
        <Verdict label="Spam" value={message.spam_verdict} />
        <Verdict label="Virus" value={message.virus_verdict} />
        <Verdict label="SPF" value={message.spf_verdict} />
        <Verdict label="DKIM" value={message.dkim_verdict} />
        <Verdict label="DMARC" value={message.dmarc_verdict} />
      </div>
      {message.body_truncated && (
        <p className="text-muted-foreground">
          The body was cut at 256 KB; the full message stays in the S3 bucket.
        </p>
      )}
      <Tabs defaultValue={hasHtml ? 'html' : 'text'}>
        <TabsList>
          <TabsTrigger value="html" disabled={!hasHtml}>
            HTML
          </TabsTrigger>
          <TabsTrigger value="text" disabled={!message.text_body}>
            Text
          </TabsTrigger>
        </TabsList>
        <TabsContent value="html">
          {/* No scripts, no same-origin access, and remote content blocked by
              the document's own policy (sandboxedHtml). */}
          <iframe
            title="Message HTML"
            sandbox="allow-popups allow-popups-to-escape-sandbox"
            srcDoc={sandboxedHtml(message.html_body ?? '')}
            className="h-[50vh] w-full rounded-md border bg-white"
          />
        </TabsContent>
        <TabsContent value="text">
          <pre
            tabIndex={0}
            role="region"
            aria-label="Message text"
            className="max-h-[50vh] overflow-auto whitespace-pre-wrap rounded-md border p-3 text-xs [overflow-wrap:anywhere]"
          >
            {message.text_body}
          </pre>
        </TabsContent>
      </Tabs>
      {message.attachments.length > 0 && (
        <section className="space-y-2">
          <h3 className="font-medium">Attachments</h3>
          <ul className="divide-y rounded-md border">
            {message.attachments.map((attachment) => (
              <li
                key={attachment.id}
                className="flex items-center justify-between gap-3 p-2"
              >
                <div className="min-w-0">
                  <div className="truncate">
                    {attachment.filename ?? `attachment-${attachment.id}`}
                  </div>
                  <div className="text-xs text-muted-foreground">
                    {attachment.content_type} ·{' '}
                    {formatBytes(attachment.size_bytes)}
                  </div>
                </div>
                <Button variant="outline" size="sm" asChild>
                  <a href={attachment.download_path} download>
                    <Download className="h-4 w-4" />
                    <span className="max-sm:sr-only">Download</span>
                  </a>
                </Button>
              </li>
            ))}
          </ul>
        </section>
      )}
    </div>
  )
}
