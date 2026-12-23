// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMemo } from "react";
import { AlertTriangle, Bot, Search } from "lucide-react";
import {
  Button,
  DataTable,
  FilterBar,
  PageContainer,
  PageHeader,
  PageState,
  TimeRangeFilter,
  defineFilters,
  useFilterState,
  useUrlState,
  type DataTableColumn,
  type FilterValues,
} from "@temps-sdk/ds";

// Every field kind, including a `multiple` enum, which no console page uses
// until its endpoint takes several values.
const demoFilters = defineFilters({
  groups: ["Request", "Performance", "Client"],
  fields: [
    {
      id: "method",
      label: "Method",
      group: "Request",
      kind: "enum",
      multiple: true,
      options: ["GET", "POST", "PUT", "DELETE"].map((value) => ({ value })),
    },
    {
      id: "path",
      label: "Path",
      group: "Request",
      kind: "text",
      mono: true,
      operators: { contains: "path", is: "path_exact" },
    },
    {
      id: "status",
      label: "Status code",
      group: "Request",
      kind: "number",
      min: 100,
      max: 599,
      options: [
        { value: "200", label: "OK", group: "Success (2xx)" },
        { value: "404", label: "Not found", group: "Client error (4xx)" },
        {
          value: "500",
          label: "Internal server error",
          group: "Server error (5xx)",
        },
      ],
    },
    {
      id: "duration",
      label: "Response time",
      group: "Performance",
      kind: "number-range",
      minParam: "duration_min",
      maxParam: "duration_max",
      units: [
        { label: "ms", factor: 1 },
        { label: "s", factor: 1000 },
      ],
    },
    {
      id: "bot",
      label: "Bots",
      group: "Client",
      kind: "boolean",
      trueLabel: "Bots only",
      falseLabel: "No bots",
    },
    {
      id: "errors",
      label: "Errors",
      group: "Client",
      kind: "flag",
      activeLabel: "Errors only",
    },
  ],
  presets: [
    { id: "bots", label: "Bots", icon: Bot, field: "bot", value: true },
    {
      id: "errors",
      label: "Errors",
      icon: AlertTriangle,
      field: "errors",
      value: true,
    },
  ],
  search: { field: "path", operator: "contains", placeholder: "Search path…" },
});

type Row = {
  id: number;
  method: string;
  path: string;
  status: number;
  duration: number;
  bot: boolean;
};

// Invented requests, so every filter visibly changes the rows.
const ROWS: Row[] = Array.from({ length: 24 }, (_, i) => ({
  id: i + 1,
  method: ["GET", "POST", "PUT", "DELETE"][i % 4],
  path: ["/api/orders", "/api/users", "/health", "/checkout"][(i * 3) % 4],
  status: [200, 200, 404, 500, 200, 302][i % 6],
  duration: (i * 137) % 2600,
  bot: i % 5 === 0,
}));

function matches(row: Row, values: FilterValues<typeof demoFilters.fields>) {
  const { method, path, status, duration, bot, errors } = values;
  if (method && !method.includes(row.method)) return false;
  if (
    path &&
    (path.op === "is"
      ? row.path !== path.value
      : !row.path.includes(path.value))
  )
    return false;
  if (status !== undefined && row.status !== status) return false;
  if (duration?.min !== undefined && row.duration < duration.min) return false;
  if (duration?.max !== undefined && row.duration > duration.max) return false;
  if (bot !== undefined && row.bot !== bot) return false;
  if (errors && row.status < 500) return false;
  return true;
}

// By priority: method, path and status always show; response time and bot
// hide on a narrow container and move under the path, so the values the
// filters act on stay visible at every width.
const COLUMNS: DataTableColumn<Row>[] = [
  { key: "method", header: "Method", render: (row) => row.method },
  {
    key: "path",
    header: "Path",
    render: (row) => (
      <div className="min-w-0">
        <span className="font-mono text-xs [overflow-wrap:anywhere]">
          {row.path}
        </span>
        <p className="text-xs text-muted-foreground @xl:hidden">
          {row.duration} ms{row.bot ? " · Bot" : ""}
        </p>
      </div>
    ),
  },
  { key: "status", header: "Status", render: (row) => row.status },
  {
    key: "duration",
    header: "Response time",
    className: "hidden @xl:table-cell",
    render: (row) => `${row.duration} ms`,
  },
  {
    key: "bot",
    header: "Bot",
    className: "hidden @xl:table-cell",
    render: (row) => (row.bot ? "Bot" : "—"),
  },
];

export default function Filters() {
  const filters = useFilterState(demoFilters);
  const { state, patch } = useUrlState();
  const rows = useMemo(
    () => ROWS.filter((row) => matches(row, filters.values)),
    [filters.values],
  );
  const timeRange = state.time_range || "1h";

  return (
    <PageContainer innerClassName="space-y-6">
      <PageHeader title="Filters" />
      <FilterBar
        schema={demoFilters}
        state={filters}
        noun="requests"
        timeRange={
          <TimeRangeFilter
            value={timeRange}
            onChange={(value) => patch({ time_range: value, page: undefined })}
          />
        }
      />
      {rows.length === 0 ? (
        <div className="rounded-lg border bg-card text-card-foreground">
          <PageState
            size="compact"
            variant="empty"
            icon={Search}
            title="No matching requests"
            description={`Nothing matches ${filters.summary}.`}
            action={
              <Button variant="outline" onClick={filters.clear}>
                Clear filters
              </Button>
            }
          />
        </div>
      ) : (
        <DataTable
          aria-label="Requests"
          columns={COLUMNS}
          rows={rows}
          rowKey={(row) => row.id}
        />
      )}
    </PageContainer>
  );
}
