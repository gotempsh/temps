// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button } from '@/components/ui/button'
import { pluginConnectUrl } from '@/lib/add-plugin-navigation'
import { cn } from '@/lib/utils'
import { Plug } from 'lucide-react'
import { Link } from 'react-router'

/**
 * The plugin header's "Connect agent" control: leads to the page with the
 * prompt that gives a coding agent this plugin's tools.
 */
export function PluginConnectAgent({
  name,
  displayName,
  className,
}: {
  name: string
  displayName: string
  className?: string
}) {
  return (
    <Button
      asChild
      variant="outline"
      size="sm"
      className={cn('h-7 gap-2 px-2.5', className)}
    >
      <Link
        to={pluginConnectUrl(name)}
        title={`Connect a coding agent to ${displayName}`}
      >
        <Plug className="size-3.5" aria-hidden="true" />
        <span className="max-sm:sr-only">Connect agent</span>
      </Link>
    </Button>
  )
}
