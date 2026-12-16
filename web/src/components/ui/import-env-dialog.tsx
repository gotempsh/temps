// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useRef, useState } from 'react'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Textarea } from '@/components/ui/textarea'
import { cn } from '@/lib/utils'
import {
  describeImportErrors,
  type EnvTextSource,
  parseImportedEnv,
  type ParsedEnvVariable,
} from './import-env-parse'
import { resolveEnvironmentSelection } from './import-env-selection'

export type { ParsedEnvVariable } from './import-env-parse'

export interface ImportEnvDialogProps {
  /**
   * Whether the dialog is open
   */
  isOpen: boolean
  /**
   * Callback when the dialog's open state changes
   */
  onOpenChange: (open: boolean) => void
  /**
   * Callback when variables are imported
   * @param variables - Array of variables with key, value, and optional environments
   */
  onImport: (
    variables: Array<{
      key: string
      value: string
      environments?: number[]
    }>
  ) => Promise<void>
  /**
   * Optional list of environments to select from
   */
  allEnvironments?: Array<{ id: number; name: string }>
  /**
   * Optional set of existing keys to mark duplicates
   */
  existingKeys?: Set<string>
  /**
   * Title for the dialog
   * @default "Import environment variables"
   */
  title?: string
  /**
   * Description for the dialog
   */
  description?: string
  /**
   * Whether to show environment selection
   * @default true if allEnvironments is provided
   */
  showEnvironmentSelection?: boolean
  /** Why importing is currently unavailable. Keeps entered data for retry. */
  disabledReason?: string
}

/**
 * Shared component for importing environment variables from .env files
 *
 * Supports:
 * - File upload (.env, .env.local, etc.)
 * - Paste content
 * - KEY=VALUE format parsing
 * - Quote removal
 * - Comment and empty line skipping
 * - Duplicate detection
 * - Environment selection (optional)
 *
 * @example
 * ```tsx
 * <ImportEnvDialog
 *   isOpen={isOpen}
 *   onOpenChange={setIsOpen}
 *   onImport={async (variables) => {
 *     // Handle import logic
 *   }}
 *   existingKeys={new Set(['DATABASE_URL'])}
 *   allEnvironments={[{ id: 1, name: 'production' }]}
 * />
 * ```
 */
export function ImportEnvDialog({
  isOpen,
  onOpenChange,
  onImport,
  allEnvironments,
  existingKeys,
  title = 'Import environment variables',
  description = 'Upload a .env file or paste its contents to import multiple variables at once.',
  showEnvironmentSelection = !!allEnvironments,
  disabledReason,
}: ImportEnvDialogProps) {
  const [parsedVariables, setParsedVariables] = useState<ParsedEnvVariable[]>(
    []
  )
  const [environmentSelection, setSelectedEnvironments] = useState<
    number[] | undefined
  >(undefined)
  // Undefined means untouched: include environments that arrive asynchronously.
  // An explicitly empty selection must stay empty, not silently select all.
  const selectedEnvironments = resolveEnvironmentSelection(
    environmentSelection,
    allEnvironments
  )
  const [isImporting, setIsImporting] = useState(false)
  const fileInputRef = useRef<HTMLInputElement>(null)
  const [rawContent, setRawContent] = useState('')
  // The content reads differently as a console copy and a CLI export, and
  // nothing in it says which: nothing is offered until the user picks one.
  const [sourceChoiceNeeded, setSourceChoiceNeeded] = useState(false)

  /**
   * Parse .env content with the raw editor's parser and report what was
   * found, including any line that could not be imported.
   */
  const readEnvContent = (
    content: string,
    emptyMessage: string,
    source?: EnvTextSource
  ) => {
    const { variables, errors, needsSource } = parseImportedEnv(
      content,
      existingKeys,
      source
    )
    setParsedVariables(variables)
    setSourceChoiceNeeded(needsSource)

    if (needsSource) {
      toast.info('Choose where this content came from', {
        description:
          'Its backslashes mean different things in a console copy and a CLI export.',
      })
    } else if (variables.length === 0) {
      toast.error(emptyMessage, {
        description: describeImportErrors(errors) || undefined,
      })
    } else if (errors.length > 0) {
      toast.warning(
        `Found ${variables.length} environment variable${variables.length !== 1 ? 's' : ''}; ${errors.length} line${errors.length !== 1 ? 's were' : ' was'} skipped`,
        { description: describeImportErrors(errors) }
      )
    } else {
      toast.success(
        `Found ${variables.length} environment variable${variables.length !== 1 ? 's' : ''}`
      )
    }
  }

  /**
   * Handle file upload
   */
  const handleFileUpload = (event: React.ChangeEvent<HTMLInputElement>) => {
    const file = event.target.files?.[0]
    if (!file) return

    const reader = new FileReader()
    reader.onload = (e) => {
      const content = e.target?.result as string
      setRawContent(content)
      readEnvContent(
        content,
        'No valid environment variables found in the file'
      )
    }
    reader.readAsText(file)
  }

  /**
   * Handle pasted content parsing
   */
  const handlePasteContent = () => {
    if (!rawContent.trim()) {
      toast.error('Please paste or upload .env file content')
      return
    }
    readEnvContent(rawContent, 'No valid environment variables found')
  }

  /** Read the content again as the source the user picked. */
  const chooseSource = (source: EnvTextSource) => {
    readEnvContent(rawContent, 'No valid environment variables found', source)
  }

  /**
   * Toggle individual variable selection
   */
  const toggleVariable = (index: number) => {
    setParsedVariables((prev) =>
      prev.map((v, i) => (i === index ? { ...v, selected: !v.selected } : v))
    )
  }

  /**
   * Toggle all variables selection
   */
  const toggleAll = () => {
    const allSelected = parsedVariables.every((v) => v.selected)
    setParsedVariables((prev) =>
      prev.map((v) => ({ ...v, selected: !allSelected }))
    )
  }

  /**
   * Handle import action
   */
  const handleImport = async () => {
    if (disabledReason) {
      toast.error(disabledReason)
      return
    }
    const selectedVars = parsedVariables.filter((v) => v.selected)

    if (selectedVars.length === 0) {
      toast.error('Please select at least one variable to import')
      return
    }

    if (
      showEnvironmentSelection &&
      allEnvironments &&
      selectedEnvironments.length === 0
    ) {
      toast.error('Please select at least one environment')
      return
    }

    setIsImporting(true)
    try {
      await onImport(
        selectedVars.map((v) => ({
          key: v.key,
          value: v.value,
          ...(showEnvironmentSelection && {
            environments: selectedEnvironments,
          }),
        }))
      )

      // Reset state
      setParsedVariables([])
      setSourceChoiceNeeded(false)
      setSelectedEnvironments(undefined)
      setRawContent('')
      if (fileInputRef.current) {
        fileInputRef.current.value = ''
      }
      onOpenChange(false)
    } finally {
      setIsImporting(false)
    }
  }

  const selectedCount = parsedVariables.filter((v) => v.selected).length

  return (
    <Dialog open={isOpen} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-3xl max-h-[80vh] flex flex-col">
        <DialogHeader>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>

        <div className="space-y-4 py-4 flex-1 overflow-auto">
          <div className="space-y-2">
            <label className="text-sm font-medium">Upload .env file</label>
            <div className="flex gap-2">
              <Input
                ref={fileInputRef}
                type="file"
                accept=".env,.env.local,.env.production,.env.development,text/plain"
                onChange={handleFileUpload}
                className="flex-1"
              />
            </div>
          </div>

          <div className="relative">
            <div className="absolute inset-0 flex items-center">
              <span className="w-full border-t" />
            </div>
            <div className="relative flex justify-center text-xs uppercase">
              <span className="bg-background px-2 text-muted-foreground">
                Or paste content
              </span>
            </div>
          </div>

          <div className="space-y-2">
            <label className="text-sm font-medium">.env file content</label>
            <Textarea
              placeholder="DATABASE_URL=postgresql://localhost:5432/db&#10;API_KEY=your_api_key_here&#10;NODE_ENV=production"
              value={rawContent}
              onChange={(e) => setRawContent(e.target.value)}
              className="font-mono text-xs min-h-[120px]"
            />
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={handlePasteContent}
              className="w-full"
            >
              Parse content
            </Button>
          </div>

          {sourceChoiceNeeded && (
            <div
              role="group"
              aria-label="Where this content came from"
              className="space-y-2 rounded-md border p-3"
            >
              <p className="text-sm">
                Backslashes here read differently in a console copy and a CLI
                export. Where is this content from?
              </p>
              <div className="flex flex-col gap-2 sm:flex-row">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  title="Copied with Copy as .env in the console"
                  onClick={() => chooseSource('console')}
                >
                  Console copy
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  title="Written by temps envs vars export"
                  onClick={() => chooseSource('cli')}
                >
                  CLI export
                </Button>
              </div>
            </div>
          )}

          {parsedVariables.length > 0 && (
            <>
              <div className="space-y-2">
                <div className="flex items-center justify-between">
                  <label className="text-sm font-medium">
                    Select variables to import ({selectedCount}/
                    {parsedVariables.length})
                  </label>
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    onClick={toggleAll}
                  >
                    {parsedVariables.every((v) => v.selected)
                      ? 'Deselect All'
                      : 'Select All'}
                  </Button>
                </div>
                <div className="border rounded-md max-h-[250px] overflow-auto">
                  <div className="divide-y">
                    {parsedVariables.map((variable, index) => {
                      const alreadyExists =
                        existingKeys?.has(variable.key) ?? false
                      return (
                        <div
                          key={index}
                          className={cn(
                            'flex items-start gap-3 p-3 hover:bg-muted/50',
                            alreadyExists && 'bg-amber-50 dark:bg-amber-950/20'
                          )}
                        >
                          <Checkbox
                            checked={variable.selected}
                            onCheckedChange={() => toggleVariable(index)}
                            className="mt-1"
                          />
                          <div className="flex-1 space-y-1 min-w-0">
                            <div className="flex items-center gap-2">
                              <p className="font-medium font-mono text-sm">
                                {variable.key}
                              </p>
                              {alreadyExists && (
                                <span className="text-xs px-2 py-0.5 rounded-full bg-amber-100 dark:bg-amber-900 text-amber-800 dark:text-amber-200">
                                  Already exists
                                </span>
                              )}
                            </div>
                            <p className="font-mono text-xs text-muted-foreground truncate">
                              {variable.value}
                            </p>
                          </div>
                        </div>
                      )
                    })}
                  </div>
                </div>
              </div>

              {showEnvironmentSelection && allEnvironments && (
                <div className="space-y-2">
                  <label className="text-sm font-medium">
                    Target environments
                  </label>
                  <div className="flex flex-wrap gap-2">
                    {allEnvironments.map((env) => (
                      <Button
                        type="button"
                        key={env.id}
                        disabled={Boolean(disabledReason)}
                        variant={
                          selectedEnvironments.includes(env.id)
                            ? 'default'
                            : 'outline'
                        }
                        size="sm"
                        onClick={() => {
                          setSelectedEnvironments(
                            selectedEnvironments.includes(env.id)
                              ? selectedEnvironments.filter((e) => e !== env.id)
                              : [...selectedEnvironments, env.id]
                          )
                        }}
                      >
                        {env.name}
                      </Button>
                    ))}
                  </div>
                </div>
              )}
            </>
          )}
        </div>

        {disabledReason && (
          <p role="alert" className="text-sm text-muted-foreground">
            {disabledReason}
          </p>
        )}
        <DialogFooter>
          <Button
            type="button"
            variant="outline"
            onClick={() => {
              onOpenChange(false)
              setParsedVariables([])
              setSourceChoiceNeeded(false)
              setSelectedEnvironments([])
              setRawContent('')
              if (fileInputRef.current) {
                fileInputRef.current.value = ''
              }
            }}
          >
            Cancel
          </Button>
          <Button
            type="button"
            onClick={handleImport}
            disabled={
              Boolean(disabledReason) ||
              selectedCount === 0 ||
              (showEnvironmentSelection &&
                allEnvironments &&
                selectedEnvironments.length === 0) ||
              isImporting
            }
          >
            {isImporting
              ? 'Importing...'
              : `Import ${selectedCount} Variable${selectedCount !== 1 ? 's' : ''}`}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
