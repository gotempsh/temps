// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { existsSync, readdirSync, readFileSync } from 'node:fs'
import path from 'node:path'

const css = readFileSync(path.resolve(import.meta.dir, 'globals.css'), 'utf8')

const ruleBody = (selector: string) =>
  css.match(new RegExp(`(?:^|\\n)${selector} \\{([^}]*)\\}`))?.[1] ?? ''

// index.html declares `light dark` so nothing recolours the console; without
// a rule per theme, native controls and scrollbars would follow the OS
// preference instead of the theme the user picked.
test('native controls follow the active console theme, not the OS', () => {
  expect(ruleBody(':root')).toContain('color-scheme: light;')
  expect(ruleBody('\\.dark')).toContain('color-scheme: dark;')
  // Equal specificity: `.dark` must come later to win on <html class="dark">.
  expect(css.indexOf('\n.dark {')).toBeGreaterThan(css.indexOf('\n:root {'))
})

const webRoot = path.resolve(import.meta.dir, '..')
const withoutComments = (source: string) =>
  source.replace(/\/\*[\s\S]*?\*\//g, '')
const isAnotherHost = (target: string) =>
  /^(?:[a-z][a-z0-9+.-]*:)?\/\//i.test(target)
const importsOf = (source: string) =>
  [
    ...withoutComments(source).matchAll(
      /@import\s+(?:url\(\s*)?['"]?([^'")\s;]+)/g
    ),
  ].map((match) => match[1])

/** Files written in this repository under `dir` whose name matches. */
const authoredFiles = (dir: string, name: RegExp): string[] =>
  readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const file = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      return ['node_modules', 'dist'].includes(entry.name)
        ? []
        : authoredFiles(file, name)
    }
    return name.test(entry.name) ? [file] : []
  })

/** Stylesheets written in this repository: the console's and its packages'. */
const authoredStylesheets = (dir: string) => authoredFiles(dir, /\.css$/)

/** `globals.css` and every local stylesheet it pulls in, as the bundler sees them. */
const consoleStylesheets = (
  file = path.resolve(import.meta.dir, 'globals.css'),
  seen = new Map<string, string>()
) => {
  if (seen.has(file)) return seen
  const source = readFileSync(file, 'utf8')
  seen.set(file, source)
  for (const target of importsOf(source)) {
    if (target.startsWith('.')) {
      consoleStylesheets(path.resolve(path.dirname(file), target), seen)
    }
  }
  return seen
}

// The design-system sandbox is its own build, next to `web/`. A source
// archive of `web/` alone does not have it.
const sandboxRoot = path.resolve(webRoot, '../design-system')
const sandboxStylesheets = () =>
  existsSync(sandboxRoot)
    ? authoredStylesheets(path.join(sandboxRoot, 'src'))
    : []

const fontFaces = () =>
  [...consoleStylesheets()].flatMap(([file, source]) =>
    [...withoutComments(source).matchAll(/@font-face\s*\{([^}]*)\}/g)].map(
      (match) => ({
        file,
        body: match[1],
        family: match[1].match(/font-family:\s*['"]?([^'";]+)/)?.[1].trim(),
        sources: [...match[1].matchAll(/url\(\s*['"]?([^'")]+)/g)].map(
          (url) => url[1]
        ),
      })
    )
  )

// A stylesheet `@import` (or `<link>`) blocks the first paint until its host
// answers or the connection fails. On a server whose network drops outbound
// traffic that was a blank console for more than a minute.
test('no stylesheet is loaded from another host', () => {
  const offenders = [
    ...authoredStylesheets(path.join(webRoot, 'src')),
    ...authoredStylesheets(path.join(webRoot, 'packages')),
    ...sandboxStylesheets(),
  ].flatMap((file) =>
    importsOf(readFileSync(file, 'utf8'))
      .filter(isAnotherHost)
      .map((target) => `${path.relative(webRoot, file)}: @import ${target}`)
  )
  expect(offenders).toEqual([])

  const shell = readFileSync(path.join(webRoot, 'index.html'), 'utf8')
  const links = [...shell.matchAll(/<link\b[^>]*>/gi)].map((match) => match[0])
  expect(
    links.filter((link) =>
      isAnotherHost(link.match(/href=["']?([^"'\s>]+)/i)?.[1] ?? '')
    )
  ).toEqual([])
})

test('the console serves the typefaces its tokens name', () => {
  const faces = fontFaces()
  const firstFamily = (token: string) =>
    ruleBody(':root')
      .match(new RegExp(`${token}:\\s*([^,;]+)`))?.[1]
      .replace(/['"]/g, '')
      .trim()

  for (const token of ['--font-sans', '--font-mono']) {
    const family = firstFamily(token)
    expect(family).toBeTruthy()
    // The full variable weight range, as the third-party stylesheet declared.
    expect(
      faces.filter(
        (face) =>
          face.family === family && /font-weight:\s*100 900/.test(face.body)
      ).length
    ).toBeGreaterThan(0)
  }
})

test('every font face is same-origin, on disk, and never hides text', () => {
  const faces = fontFaces()
  expect(faces.length).toBeGreaterThan(0)
  for (const face of faces) {
    expect(face.sources.length).toBeGreaterThan(0)
    for (const source of face.sources) {
      // Relative, so the bundler emits it next to the console's own assets.
      expect(source.startsWith('./') || source.startsWith('../')).toBe(true)
      expect(existsSync(path.resolve(path.dirname(face.file), source))).toBe(
        true
      )
    }
    // Text paints at once in the fallback face and swaps when the font lands.
    expect(face.body).toMatch(/font-display:\s*swap/)
  }
})

// The fonts are third-party (SIL Open Font License 1.1), which asks for the
// licence to travel with every copy.
test('font files keep their licence next to them', () => {
  const directories = new Set(
    fontFaces().flatMap((face) =>
      face.sources.map((source) =>
        path.dirname(path.resolve(path.dirname(face.file), source))
      )
    )
  )
  expect(directories.size).toBeGreaterThan(0)
  for (const directory of directories) {
    const licence = path.join(directory, 'OFL.txt')
    expect(existsSync(licence)).toBe(true)
    expect(readFileSync(licence, 'utf8')).toContain('SIL Open Font License')
  }
})

// Everything under public/ and every bundled asset is embedded in the binary
// as it is. Twenty megabytes of fonts no stylesheet named once shipped there.
test('no font file ships that no stylesheet declares', () => {
  const declared = new Set(
    fontFaces().flatMap((face) =>
      face.sources.map((source) =>
        path.resolve(path.dirname(face.file), source)
      )
    )
  )
  const shipped = ['public', 'src'].flatMap((dir) =>
    authoredFiles(path.join(webRoot, dir), /\.(?:ttf|otf|eot|woff2?)$/i)
  )
  expect(shipped.length).toBeGreaterThan(0)
  expect(
    shipped
      .filter((file) => !declared.has(file))
      .map((file) => path.relative(webRoot, file))
  ).toEqual([])
})

// The sandbox imports this stylesheet, so its build bundles the fonts as well,
// and only the console's build configuration copies their licence.
test('a build that bundles this stylesheet from outside web/ ships the font licence', async () => {
  const globals = path.resolve(import.meta.dir, 'globals.css')
  const bundlesConsoleStyles = sandboxStylesheets().some((file) =>
    importsOf(readFileSync(file, 'utf8')).some(
      (target) => path.resolve(path.dirname(file), target) === globals
    )
  )
  if (!bundlesConsoleStyles) return

  // What the sandbox's plugin adds to the build: the licence, whole, next to
  // the fonts.
  const { fontLicence } = await import(
    path.join(sandboxRoot, 'font-licence.ts')
  )
  const emitted: { type: string; fileName: string; source: Uint8Array }[] = []
  fontLicence().generateBundle.call({
    emitFile: (file: (typeof emitted)[number]) => emitted.push(file),
  })
  expect(emitted.map(({ type, fileName }) => ({ type, fileName }))).toEqual([
    { type: 'asset', fileName: 'assets/geist-OFL.txt' },
  ])
  expect(Buffer.from(emitted[0].source).toString('utf8')).toBe(
    readFileSync(path.join(import.meta.dir, 'fonts/geist/OFL.txt'), 'utf8')
  )

  // And the build runs it: defining the plugin is not enough.
  const config = withoutComments(
    readFileSync(path.join(sandboxRoot, 'vite.config.ts'), 'utf8')
  )
  expect(config).toMatch(/import \{ fontLicence \} from '\.\/font-licence'/)
  expect(config).toMatch(/plugins:\s*\[[^\]]*\bfontLicence\(\)/)
})
