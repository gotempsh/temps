// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { Link } from 'react-router'
import { zodResolver } from '@hookform/resolvers/zod'
import { useForm } from 'react-hook-form'
import { Field } from '@temps-sdk/ds'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { Input } from '@/components/ui/input'
import {
  CheckCircle2,
  ChevronDown,
  GitCommitHorizontal,
  PackageCheck,
  Tag,
} from 'lucide-react'
import { CopyButton } from '@/components/ui/copy-button'
import {
  fixesLine,
  MAX_RELEASE_CHARS,
  releaseFormSchema,
  type ReleaseFormData,
  type ResolveTarget,
} from './resolve-target'

export type { ResolveTarget } from './resolve-target'

interface ResolveMenuProps {
  onResolve: (target: ResolveTarget) => void
  disabled?: boolean
  /** Hide the label on narrow screens, as the bulk bar does. */
  compactLabel?: boolean
  /** The group's short ID: offers copying a "Fixes SHOP-12" line. */
  shortId?: string | null
  /**
   * Where a repository is connected, when none is: pushed commits cannot
   * resolve the issue then, so the menu says so and links there instead of
   * offering the line.
   */
  repositorySetupHref?: string | null
}

function MenuOption({
  icon: Icon,
  title,
  detail,
  onSelect,
}: {
  icon: typeof Tag
  title: string
  detail: string
  onSelect: () => void
}) {
  return (
    <DropdownMenuItem onClick={onSelect} className="items-start">
      <Icon className="mr-2 mt-0.5 h-4 w-4 shrink-0" />
      <span className="flex flex-col">
        <span>{title}</span>
        <span className="text-xs text-muted-foreground">{detail}</span>
      </span>
    </DropdownMenuItem>
  )
}

/** Asks for the release a fix shipped in. */
export function ReleaseDialog({
  open,
  onOpenChange,
  onSubmit,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  onSubmit: (release: string) => void
}) {
  const form = useForm<ReleaseFormData>({
    resolver: zodResolver(releaseFormSchema),
    defaultValues: { release: '' },
  })
  const error = form.formState.errors.release?.message
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) form.reset({ release: '' })
        onOpenChange(next)
      }}
    >
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>Resolve in a release</DialogTitle>
        </DialogHeader>
        <form
          noValidate
          className="space-y-4"
          onSubmit={form.handleSubmit(({ release }) => {
            onSubmit(release)
            form.reset({ release: '' })
            onOpenChange(false)
          })}
        >
          <Field
            label="Release"
            description="Version or commit SHA with the fix. Events from it or a newer release reopen the group."
            error={error}
          >
            {(props) => (
              <Input
                {...props}
                autoFocus
                placeholder="2.4.1"
                maxLength={MAX_RELEASE_CHARS}
                {...form.register('release')}
              />
            )}
          </Field>
          <DialogFooter>
            <Button
              type="button"
              variant="outline"
              onClick={() => onOpenChange(false)}
            >
              Cancel
            </Button>
            <Button type="submit">Resolve</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

/**
 * Resolve now, or tie the resolution to a release (ADR 111, D1.5): the next
 * release for a fix merged but not deployed, the current release for one
 * already running, or a named release.
 */
export function ResolveMenu({
  onResolve,
  disabled,
  compactLabel,
  shortId,
  repositorySetupHref,
}: ResolveMenuProps) {
  const [releaseOpen, setReleaseOpen] = useState(false)
  return (
    <div className="flex items-center">
      <Button
        size="sm"
        variant="outline"
        className="rounded-r-none"
        disabled={disabled}
        onClick={() => onResolve({ kind: 'now' })}
      >
        <CheckCircle2 className="h-3.5 w-3.5" />
        <span className={compactLabel ? 'max-sm:sr-only' : undefined}>
          Resolve
        </span>
      </Button>
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button
            size="sm"
            variant="outline"
            className="-ml-px rounded-l-none px-1.5"
            disabled={disabled}
            aria-label="More ways to close the group"
          >
            <ChevronDown className="h-3 w-3 opacity-60" />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="max-w-72">
          <DropdownMenuLabel>Close the group</DropdownMenuLabel>
          <DropdownMenuSeparator />
          <DropdownMenuItem onClick={() => onResolve({ kind: 'now' })}>
            <CheckCircle2 className="mr-2 h-4 w-4" />
            Resolve now
          </DropdownMenuItem>
          <MenuOption
            icon={PackageCheck}
            title="Resolve in next release"
            detail="Stays resolved for the release running now; a newer release reopens it"
            onSelect={() => onResolve({ kind: 'next_release' })}
          />
          <MenuOption
            icon={PackageCheck}
            title="Resolve in current release"
            detail="The fix is live: an event from the newest release reopens it, older ones do not"
            onSelect={() => onResolve({ kind: 'current_release' })}
          />
          <MenuOption
            icon={Tag}
            title="Resolve in a release…"
            detail="Name the version or commit that has the fix"
            onSelect={() => setReleaseOpen(true)}
          />
          {shortId && repositorySetupHref && (
            <DropdownMenuItem asChild className="items-start">
              <Link to={repositorySetupHref}>
                <GitCommitHorizontal className="mr-2 mt-0.5 h-4 w-4 shrink-0" />
                <span className="flex flex-col">
                  <span>Connect a repository</span>
                  <span className="text-xs text-muted-foreground">
                    No repository is connected, so a pushed &lsquo;
                    {fixesLine(shortId)}&rsquo; cannot resolve the issue.
                  </span>
                </span>
              </Link>
            </DropdownMenuItem>
          )}
          {shortId && !repositorySetupHref && (
            // Stays open on select, so the copy shows its check mark.
            <DropdownMenuItem
              asChild
              className="w-full items-start text-left"
              onSelect={(event) => event.preventDefault()}
            >
              <CopyButton
                minimal
                value={fixesLine(shortId)}
                icon={GitCommitHorizontal}
                label={`Copy '${fixesLine(shortId)}'`}
                copiedToast={{
                  title: `Copied '${fixesLine(shortId)}'`,
                  description:
                    'Put it in the commit message. The issue resolves when the commit is pushed.',
                }}
              >
                <span className="flex flex-1 flex-col">
                  <span>Resolve with a commit</span>
                  <span className="text-xs font-normal text-muted-foreground">
                    Copy &lsquo;{fixesLine(shortId)}&rsquo; for the commit
                    message. The issue resolves when it is pushed.
                  </span>
                </span>
              </CopyButton>
            </DropdownMenuItem>
          )}
        </DropdownMenuContent>
      </DropdownMenu>
      <ReleaseDialog
        open={releaseOpen}
        onOpenChange={setReleaseOpen}
        onSubmit={(release) => onResolve({ kind: 'release', release })}
      />
    </div>
  )
}
