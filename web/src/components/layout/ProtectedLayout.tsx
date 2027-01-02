// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useAuth } from '@/contexts/AuthContext'
import { captureReturnTo } from '@/lib/return-to'
import { Login } from '@/pages/Login'
import { useConsoleExtensions } from '@temps-sdk/console-kit'
import {
  AlertCircle,
  RefreshCw,
  ServerCrash,
  WifiOff,
  Clock,
  ShieldAlert,
  HelpCircle,
  ExternalLink,
  Terminal,
  Copy,
  Check,
} from 'lucide-react'
import { useState } from 'react'
import { Button } from '@/components/ui/button'
import { DiscordHelpLink } from '@/components/support/DiscordHelpLink'
import { useText, type TextKey } from '@/i18n'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Badge } from '@/components/ui/badge'
import type { LucideIcon } from 'lucide-react'
import { AppLoadingScreen } from './AppLoadingScreen'

type ErrorCategory = 'network' | 'timeout' | 'forbidden' | 'server'

interface CategorizedError {
  category: ErrorCategory
  icon: LucideIcon
  /** The HTTP status line, which is the same in every language. */
  status?: string
}

/** What to try, in order; the words are in `shell`. */
const TROUBLESHOOTING = {
  network: [
    'error.network.step1',
    'error.network.step2',
    'error.network.step3',
    'error.network.step4',
  ],
  timeout: [
    'error.timeout.step1',
    'error.timeout.step2',
    'error.timeout.step3',
    'error.timeout.step4',
  ],
  forbidden: ['error.forbidden.step1', 'error.forbidden.step2'],
  server: [
    'error.server.step1',
    'error.server.step2',
    'error.server.step3',
    'error.server.step4',
  ],
} as const satisfies Record<ErrorCategory, readonly TextKey<'shell'>[]>

function categorizeError(error: unknown): CategorizedError {
  const errorObj = error as {
    title?: string
    message?: string
    status?: number
    code?: string
  } | null
  const errorTitle = errorObj?.title ?? ''
  const errorMessage = errorObj?.message ?? ''
  const status = errorObj?.status
  const code = errorObj?.code

  const isNetwork =
    errorMessage.includes('Failed to fetch') ||
    errorMessage.includes('Network') ||
    errorMessage.includes('NetworkError') ||
    code === 'ECONNREFUSED' ||
    code === 'ERR_NETWORK'
  if (isNetwork) return { category: 'network', icon: WifiOff }

  if (errorTitle === 'Gateway Timeout' || status === 504)
    return { category: 'timeout', icon: Clock, status: '504 Gateway Timeout' }

  if (status === 403 || errorTitle === 'Forbidden')
    return { category: 'forbidden', icon: ShieldAlert, status: '403 Forbidden' }

  const status5xx =
    typeof status === 'number' && status >= 500 && status < 600 ? status : 500
  return {
    category: 'server',
    icon: ServerCrash,
    status: `${status5xx} ${status5xx === 503 ? 'Service Unavailable' : 'Internal Server Error'}`,
  }
}

function ErrorDetails({ error, message }: { error: unknown; message: string }) {
  const t = useText('shell')
  const [copied, setCopied] = useState(false)
  const payload = (() => {
    try {
      return JSON.stringify(error, null, 2)
    } catch {
      return message
    }
  })()

  const handleCopy = async () => {
    try {
      await navigator.clipboard.writeText(payload)
      setCopied(true)
      setTimeout(() => setCopied(false), 2000)
    } catch {
      /* no-op */
    }
  }

  return (
    <details className="group rounded-md border bg-muted/30">
      <summary className="flex cursor-pointer items-center justify-between gap-2 px-4 py-2.5 text-sm font-medium hover:bg-muted/50">
        <span className="flex items-center gap-2">
          <Terminal className="h-4 w-4 text-muted-foreground" />
          {t('error.details')}
        </span>
        <span className="text-xs text-muted-foreground group-open:hidden">
          {t('expand')}
        </span>
        <span className="hidden text-xs text-muted-foreground group-open:inline">
          {t('collapse')}
        </span>
      </summary>
      <div className="space-y-2 border-t p-3">
        <div className="flex items-center justify-between">
          <p className="text-xs font-medium text-muted-foreground">
            {t('error.payload')}
          </p>
          <Button
            size="sm"
            variant="ghost"
            className="h-7 gap-1.5 text-xs"
            onClick={handleCopy}
          >
            {copied ? (
              <>
                <Check className="h-3 w-3" /> {t('copied')}
              </>
            ) : (
              <>
                <Copy className="h-3 w-3" /> {t('copy')}
              </>
            )}
          </Button>
        </div>
        <pre
          tabIndex={0}
          className="max-h-48 overflow-auto whitespace-pre-wrap break-all rounded bg-background p-3 font-mono text-xs"
        >
          {payload}
        </pre>
      </div>
    </details>
  )
}

/** The console cannot tell who is signed in: what went wrong, what to try. */
function ConnectionError({
  error,
  onRetry,
}: {
  error: Error
  onRetry: () => void
}) {
  const t = useText('shell')
  const problem = error as { title?: string; detail?: string }
  const message = error.message || problem.detail || t('error.unexpected')
  const categorized = categorizeError(error)
  const Icon = categorized.icon
  const { category, status } = categorized

  return (
    <div className="flex min-h-dvh items-center justify-center bg-muted/20 p-4">
      <Card className="w-full max-w-xl shadow-sm">
        <CardHeader className="space-y-4">
          <div className="flex items-start gap-4">
            <div className="flex h-12 w-12 shrink-0 items-center justify-center rounded-full bg-destructive/10">
              <Icon className="h-6 w-6 text-destructive" />
            </div>
            <div className="flex-1 space-y-1.5">
              <div className="flex flex-wrap items-center gap-2">
                <CardTitle className="text-xl">
                  {t(`error.${category}.title`)}
                </CardTitle>
                {(status || category === 'network') && (
                  <Badge variant="outline" className="font-mono text-xs">
                    {status ?? t('error.network.label')}
                  </Badge>
                )}
              </div>
              <CardDescription className="text-sm leading-relaxed">
                {t(`error.${category}.summary`)}
              </CardDescription>
            </div>
          </div>
        </CardHeader>
        <CardContent className="space-y-5">
          <div className="rounded-md border border-destructive/30 bg-destructive/5 p-3">
            <div className="flex items-start gap-2">
              <AlertCircle className="mt-0.5 h-4 w-4 shrink-0 text-destructive" />
              <div className="min-w-0 flex-1 space-y-0.5">
                <p className="text-xs font-medium text-destructive">
                  {problem.title || t('error.message')}
                </p>
                <p className="break-words font-mono text-xs text-destructive/90">
                  {message}
                </p>
              </div>
            </div>
          </div>

          <div className="space-y-2.5">
            <div className="flex items-center gap-2">
              <HelpCircle className="h-4 w-4 text-muted-foreground" />
              <h4 className="text-sm font-medium">{t('error.steps')}</h4>
            </div>
            <ol className="ml-1 space-y-1.5 text-sm text-muted-foreground">
              {TROUBLESHOOTING[category].map((step, i) => (
                <li key={i} className="flex gap-3">
                  <span className="mt-0.5 flex h-5 w-5 shrink-0 items-center justify-center rounded-full bg-muted text-xs font-medium text-foreground">
                    {i + 1}
                  </span>
                  <span className="leading-relaxed">{t(step)}</span>
                </li>
              ))}
            </ol>
          </div>

          <ErrorDetails error={error} message={message} />

          <div className="flex flex-col gap-2 sm:flex-row">
            <Button onClick={onRetry} className="flex-1" variant="default">
              <RefreshCw className="mr-2 h-4 w-4" />
              {category === 'network'
                ? t('error.retryConnection')
                : t('error.retry')}
            </Button>
            <Button
              onClick={() => window.location.reload()}
              variant="outline"
              className="flex-1"
            >
              {t('error.reload')}
            </Button>
          </div>

          <p className="border-t pt-4 text-sm text-muted-foreground">
            {t('error.help')} <DiscordHelpLink />
          </p>

          <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground">
            <span>
              {t.rich('error.docs', {
                link: (label) => (
                  <a
                    href="https://temps.sh/docs"
                    target="_blank"
                    rel="noreferrer"
                    className="inline-flex items-center gap-1 font-medium text-foreground underline-offset-4 hover:underline"
                  >
                    {label}
                    <ExternalLink className="h-3 w-3" />
                  </a>
                ),
              })}
            </span>
            <a
              href="https://github.com/gotempsh/temps/issues"
              target="_blank"
              rel="noreferrer"
              className="inline-flex items-center gap-1 font-medium text-foreground underline-offset-4 hover:underline"
            >
              {t('error.report')}
              <ExternalLink className="h-3 w-3" />
            </a>
          </div>
        </CardContent>
      </Card>
    </div>
  )
}

export const ProtectedLayout = ({
  children,
}: {
  children: React.ReactNode
}) => {
  const { user, isLoading, error, refetch } = useAuth()
  // Allow an EE-style extension to replace the OSS login screen wholesale
  // (e.g. swap the email/password form for an SSO-only view when the EE
  // password-login policy is enabled). Falls back to <Login /> when no
  // extension provides one — preserving OSS behaviour unchanged.
  const { loginPage } = useConsoleExtensions()
  const loginElement = loginPage ?? <Login />

  if (isLoading) {
    return <AppLoadingScreen />
  }

  if (error) {
    const errorTitle = (error as { title?: string }).title
    if (
      errorTitle === 'Authentication Required' ||
      errorTitle === 'Unauthorized'
    ) {
      captureReturnTo()
      return loginElement
    }

    return <ConnectionError error={error} onRetry={refetch} />
  }

  if (!user) {
    captureReturnTo()
    return loginElement
  }

  return <>{children}</>
}
