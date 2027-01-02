// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { readFileSync, readdirSync, writeFileSync } from 'node:fs'
import path from 'node:path'
import ts from 'typescript'
import glossary from '../../src/i18n/glossary.json'
import { parseMessage } from '../../src/i18n/message'
import { shapeOf, type Texts } from './catalogs'

/** Checks on the code: text written in it, and how it uses the text files. */

export const SOURCE_DIR = path.resolve(import.meta.dirname, '../../src')
export const BASELINE_FILE = path.join(import.meta.dirname, 'baseline.json')

/** Not the console's own text, or checked elsewhere. */
const SKIPPED = [
  /\.test\.tsx?$/,
  /^api\/client\//,
  /^i18n\//,
  /^test\//,
  // English names a menu looks up; `nav-labels.test.ts` checks each has one.
  /^lib\/server-navigation\.ts$/,
  /^components\/settings\/settings-navigation\.ts$/,
]

/** Attributes and properties whose value a person reads. */
const TEXT_NAMES = new Set([
  'alt',
  'aria-description',
  'aria-label',
  'aria-roledescription',
  'cancelLabel',
  'confirmLabel',
  'cta',
  'description',
  'detail',
  'emptyMessage',
  'errorTitle',
  'heading',
  'helperText',
  'hint',
  'label',
  'message',
  'placeholder',
  'regionLabel',
  'subtitle',
  'summary',
  'title',
  'tooltip',
])

/** `// i18n-ignore: why` on the line, or the one above, leaves it out. */
const IGNORE = /i18n-ignore:\s*\S/

const WORD = /\p{L}{2,}/u
/** "Could not save" rather than an identifier, a class list or a path. */
const PHRASE = /^\s*\p{Lu}[\p{L}'’-]*[,:]?\s+[\p{L}\d]/u

const KEPT = new RegExp(
  `(?<![A-Za-z0-9])(?:${glossary.keep
    .slice()
    .sort((a, b) => b.length - a.length)
    .join('|')})(?![A-Za-z0-9])`,
  'g'
)
/** An example value: `you@example.com`, `/health`, `KEY=value`. */
const EXAMPLE = /^\S*[@/._:=\\]\S+$/

const isText = (text: string) =>
  !EXAMPLE.test(text.trim()) &&
  WORD.test(text.replace(KEPT, '').replace(/&\w+;/g, ''))

export interface Finding {
  line: number
  text: string
}

export interface FileFindings {
  /** Text a person reads, written in the code. */
  text: Finding[]
  /** Date and number formatting that follows the browser, not the console. */
  format: Finding[]
}

const LOCALE_METHODS = new Set([
  'toLocaleString',
  'toLocaleDateString',
  'toLocaleTimeString',
])

const nameOf = (node: ts.PropertyName): string =>
  ts.isIdentifier(node) || ts.isStringLiteral(node) ? node.text : ''

/** The text of a string or template literal, its values left out. */
function literalText(node: ts.Node): string | undefined {
  if (ts.isStringLiteralLike(node)) return node.text
  if (ts.isTemplateExpression(node))
    return [
      node.head.text,
      ...node.templateSpans.map((span) => ` ${span.literal.text}`),
    ].join('')
  return undefined
}

/** Whether a literal is for a developer or a machine, wherever it is. */
function isForMachines(node: ts.Node): boolean {
  for (let at = node.parent; at; at = at.parent) {
    if (ts.isImportDeclaration(at) || ts.isExportDeclaration(at)) return true
    if (ts.isTypeNode(at)) return true
    if (ts.isJsxAttribute(at)) return !TEXT_NAMES.has(at.name.getText())
    if (ts.isNewExpression(at) && /Error$/.test(at.expression.getText()))
      return true
    if (
      ts.isCallExpression(at) &&
      /^(?:console\.|describe|test|expect|cn$|cva$)/.test(
        at.expression.getText()
      )
    )
      return true
    if (
      ts.isBinaryExpression(at) &&
      /^[=!]==?$/.test(at.operatorToken.getText())
    )
      return true
    if (ts.isFunctionLike(at) || ts.isSourceFile(at)) return false
  }
  return false
}

/** Shown by JSX as it stands: `{ok ? 'Done' : 'Failed'}`. */
function isJsxChild(node: ts.Node): boolean {
  let at: ts.Node = node
  while (
    ts.isConditionalExpression(at.parent) ||
    ts.isParenthesizedExpression(at.parent) ||
    (ts.isBinaryExpression(at.parent) &&
      /^(?:\?\?|\|\||&&)$/.test(at.parent.operatorToken.getText()))
  ) {
    if (ts.isConditionalExpression(at.parent) && at.parent.condition === at)
      return false
    at = at.parent
  }
  return (
    ts.isJsxExpression(at.parent) &&
    (ts.isJsxElement(at.parent.parent) || ts.isJsxFragment(at.parent.parent))
  )
}

function isTextProperty(node: ts.Node): boolean {
  const parent = node.parent
  return (
    (ts.isPropertyAssignment(parent) &&
      parent.initializer === node &&
      TEXT_NAMES.has(nameOf(parent.name))) ||
    (ts.isJsxAttribute(parent) && TEXT_NAMES.has(parent.name.getText()))
  )
}

export function parseSource(file: string, code: string): ts.SourceFile {
  return ts.createSourceFile(
    file,
    code,
    ts.ScriptTarget.Latest,
    true,
    file.endsWith('x') ? ts.ScriptKind.TSX : ts.ScriptKind.TS
  )
}

export function scanFile(source: ts.SourceFile): FileFindings {
  const lines = source.text.split('\n')
  const found: FileFindings = { text: [], format: [] }
  const add = (list: Finding[], node: ts.Node, text: string) => {
    const { line } = source.getLineAndCharacterOfPosition(node.getStart(source))
    if (IGNORE.test(lines[line]) || IGNORE.test(lines[line - 1] ?? '')) return
    list.push({ line: line + 1, text: text.replace(/\s+/g, ' ').trim() })
  }
  const visit = (node: ts.Node) => {
    if (ts.isJsxText(node)) {
      if (isText(node.text)) add(found.text, node, node.text)
    } else if (
      (ts.isNewExpression(node) || ts.isCallExpression(node)) &&
      /^Intl\.(?:DateTime|Number|RelativeTime)Format$/.test(
        node.expression.getText(source)
      )
    ) {
      add(found.format, node, node.expression.getText(source))
    } else if (
      ts.isCallExpression(node) &&
      ts.isPropertyAccessExpression(node.expression) &&
      LOCALE_METHODS.has(node.expression.name.text)
    ) {
      add(found.format, node, node.expression.name.text)
    } else {
      const text = literalText(node)
      if (
        text !== undefined &&
        isText(text) &&
        (isJsxChild(node) ||
          ((isTextProperty(node) || PHRASE.test(text)) && !isForMachines(node)))
      )
        add(found.text, node, text)
    }
    ts.forEachChild(node, visit)
  }
  visit(source)
  return found
}

// ── How the code calls `t` ──────────────────────────────────────────────────

/** Values missing from, or unknown to, the messages a file asks for. */
export function callProblems(
  source: ts.SourceFile,
  english: Readonly<Record<string, Texts>>
): string[] {
  const problems: string[] = []
  /** What each name holds: `const t = useText('auth')`, or a parameter. */
  const areaOf = new Map<string, string>()
  const learn = (node: ts.Node) => {
    if (
      ts.isVariableDeclaration(node) &&
      node.initializer &&
      ts.isCallExpression(node.initializer) &&
      node.initializer.expression.getText(source) === 'useText' &&
      ts.isStringLiteral(node.initializer.arguments[0])
    )
      areaOf.set(node.name.getText(source), node.initializer.arguments[0].text)
    if (ts.isParameter(node) && node.type) {
      const area = /^AreaTranslator<'(\w+)'>$/.exec(node.type.getText(source))
      if (area) areaOf.set(node.name.getText(source), area[1])
    }
    ts.forEachChild(node, learn)
  }
  learn(source)
  const visit = (node: ts.Node) => {
    if (ts.isCallExpression(node)) {
      const [callee, method] = node.expression.getText(source).split('.')
      const area = areaOf.get(callee)
      const [key, values] = node.arguments
      const text =
        area && key && ts.isStringLiteral(key)
          ? english[area]?.[key.text]
          : undefined
      if (text !== undefined && (method === undefined || method === 'rich')) {
        const shape = shapeOf(parseMessage(text))
        const needed = new Set([...shape.values, ...shape.tags])
        // A spread, or an object made elsewhere, is not followed.
        const given =
          !values || ts.isObjectLiteralExpression(values)
            ? (values?.properties ?? [])
            : undefined
        if (given?.every((p) => !ts.isSpreadAssignment(p))) {
          const names = new Set(given.map((p) => p.name?.getText(source) ?? ''))
          const { line } = source.getLineAndCharacterOfPosition(node.pos)
          for (const name of needed)
            if (!names.has(name))
              problems.push(
                `${source.fileName}:${line + 1}: "${(key as ts.StringLiteral).text}" needs ${name}`
              )
          for (const name of names)
            if (!needed.has(name))
              problems.push(
                `${source.fileName}:${line + 1}: "${(key as ts.StringLiteral).text}" does not use ${name}`
              )
        }
        if (method === undefined && shape.tags.size > 0)
          problems.push(
            `${source.fileName}: "${(key as ts.StringLiteral).text}" has tags: use t.rich`
          )
      }
    }
    ts.forEachChild(node, visit)
  }
  visit(source)
  return problems
}

// ── The whole console ───────────────────────────────────────────────────────

export interface Counts {
  text: Record<string, number>
  format: Record<string, number>
}

/** `components/settings`, `pages`, `lib`: where a count is kept. */
const directoryOf = (file: string) =>
  file.split('/').slice(0, -1).slice(0, 2).join('/') || '.'

export interface Scan {
  counts: Counts
  findings: Map<string, FileFindings>
  calls: string[]
  /** English texts no code asks for. */
  unused: string[]
}

export function scanConsole(english: Readonly<Record<string, Texts>>): Scan {
  const counts: Counts = { text: {}, format: {} }
  const findings = new Map<string, FileFindings>()
  const calls: string[] = []
  const literals = new Set<string>()
  /** Start and end of the keys built from a template. */
  const templates: [string, string][] = []
  for (const entry of readdirSync(SOURCE_DIR, {
    recursive: true,
  }) as string[]) {
    const file = entry.split(path.sep).join('/')
    if (!/\.tsx?$/.test(file)) continue
    const isSkipped = SKIPPED.some((skip) => skip.test(file))
    const code = readFileSync(path.join(SOURCE_DIR, file), 'utf8')
    const usesText = code.includes('useText') || code.includes('AreaTranslator')
    if (isSkipped) continue
    const source = parseSource(file, code)
    const found = scanFile(source)
    findings.set(file, found)
    const directory = directoryOf(file)
    for (const kind of ['text', 'format'] as const)
      if (found[kind].length > 0)
        counts[kind][directory] =
          (counts[kind][directory] ?? 0) + found[kind].length
    if (!usesText && !code.includes("'@/i18n")) continue
    calls.push(...callProblems(source, english))
    const collect = (node: ts.Node) => {
      if (ts.isStringLiteralLike(node)) literals.add(node.text)
      if (ts.isTemplateExpression(node))
        templates.push([
          node.head.text,
          node.templateSpans[node.templateSpans.length - 1].literal.text,
        ])
      ts.forEachChild(node, collect)
    }
    collect(source)
  }
  const unused = Object.entries(english).flatMap(([area, texts]) =>
    // A menu finds these by their English text.
    area === 'nav'
      ? []
      : Object.keys(texts)
          .filter(
            (key) =>
              !literals.has(key) &&
              !templates.some(
                ([head, tail]) =>
                  head.includes('.') &&
                  key.startsWith(head) &&
                  key.endsWith(tail)
              )
          )
          .map((key) => `${area}: ${key}: no code uses it`)
  )
  return { counts, findings, calls, unused }
}

export const readBaseline = (): Counts =>
  JSON.parse(readFileSync(BASELINE_FILE, 'utf8')) as Counts

export function writeBaseline(counts: Counts): void {
  const sorted = (record: Record<string, number>) =>
    Object.fromEntries(
      Object.entries(record).sort(([a], [b]) => (a < b ? -1 : 1))
    )
  writeFileSync(
    BASELINE_FILE,
    `${JSON.stringify(
      { text: sorted(counts.text), format: sorted(counts.format) },
      null,
      2
    )}\n`
  )
}

/** Directories with more than the baseline allows. */
export function baselineProblems(counts: Counts, baseline: Counts): string[] {
  const what = {
    text: 'texts written in the code; put new ones in src/i18n/locales',
    format: 'dates or numbers formatted by the browser; use useFormat()',
  }
  return (['text', 'format'] as const).flatMap((kind) =>
    Object.entries(counts[kind])
      .filter(([directory, n]) => n > (baseline[kind][directory] ?? 0))
      .map(
        ([directory, n]) =>
          `src/${directory}: ${n} ${what[kind]} (allowed: ${baseline[kind][directory] ?? 0}). \`bun run i18n:check --list ${directory}\` shows them`
      )
  )
}
