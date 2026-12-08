// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

export { cn } from './lib/cn'

export {
  PageContainer,
  PageHeader,
  PageTitle,
  type PageContainerProps,
  type PageWidth,
  type PageHeaderProps,
} from './page-header'
export { ProjectAvatar, type ProjectAvatarProps } from './project-avatar'
export { Article, type ArticleProps } from './article'
export {
  Status,
  StatusDot,
  STATUS_TONES,
  type StatusTone,
  type StatusProps,
} from './status'
export { Kbd } from './kbd'
export { LogLine, type LogLineProps } from './log-line'
export { ResourceStat, type ResourceStatProps } from './resource-stat'
export { CompactRow, type CompactRowProps } from './compact-row'
export { Wizard, type WizardStep, type WizardProps } from './wizard'
export { Button, type ButtonProps } from './button'
export { CopyAction } from './copy-action'
export {
  Field,
  FormErrors,
  type FieldProps,
  type FormErrorsProps,
} from './field'
export { Callout, type CalloutTone, type CalloutProps } from './callout'
export {
  PageState,
  type PageStateProps,
  type PageStateVariant,
} from './page-state'
export { EchoDialog, type EchoDialogProps } from './echo-dialog'
export { Picker, type PickerItem, type PickerProps } from './picker'
export {
  TimeChart,
  type TimeChartSeries,
  type TimeChartThreshold,
  type TimeChartBand,
  type TimeChartMarker,
} from './time-chart'
export {
  useComposedSearchParams,
  useUrlBoundText,
  useUrlSearchText,
  useUrlState,
  type UrlState,
  type UrlStateValue,
} from './url-state'
export * from './filter-bar'
export { notify } from './notify'
export * from './fmt'

export { Ledger, type LedgerColumn, type LedgerProps } from './templates/ledger'
export {
  DataTable,
  type DataTableColumn,
  type DataTableProps,
} from './templates/data-table'
export { CardGrid, type CardGridProps } from './templates/card-grid'
export { Detail, type DetailFact, type DetailProps } from './templates/detail'
export { Settings, type SettingsProps } from './templates/settings'

export {
  DateTimeRange,
  TimeRangeFilter,
  resolveTimeRange,
  serializeTimeRange,
  type DateTimeRangeValue,
} from './date-time-range'
export {
  ResponsivePagination,
  type ResponsivePaginationProps,
} from './responsive-pagination'

export { GitProviderMark, type GitProviderMarkProps } from './git-provider-mark'

export { clampPage } from './lib/pagination'

export { LogLevelBadge } from './log-level-badge'

export { HelpPopover, Disclosure } from './help'

export { SettingsSection, SettingsSurface } from './settings-section'
export { useOnSettingsSurface } from './settings-surface-context'
export {
  InsidePageContainerContext,
  PageNamedByChromeContext,
  PageTitleLevelContext,
  usePageNamedByChrome,
  usePageTitleLevel,
} from './page-context'

export { SettingsGroup } from './settings-group'
export { SaveRow, saveRowClassName } from './save-row'

export { RecordLink, RecordListItem, RecordRow } from './record-link'
export { followsRecordLink } from './lib/follows-record-link'

export {
  Tabs,
  TabsList,
  TabsTrigger,
  TabsContent,
  ScrollableTabsList,
} from '@temps-sdk/ui'

export { CredentialProviderMark } from './credential-provider-mark'
