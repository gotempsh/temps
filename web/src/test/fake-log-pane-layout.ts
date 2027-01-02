// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, beforeEach } from 'bun:test'

/** Height of one line of text in the build log pane. */
export const LOG_LINE_HEIGHT = 19.5
const PANE_HEIGHT = 384

const isPane = (element: Element) => element.classList.contains('h-96')
const contentHeight = (element: Element) =>
  parseFloat(
    element.querySelector<HTMLElement>('.relative')?.style.height ?? '0'
  )

/**
 * happy-dom has no layout, and a pane without a height draws no lines. This
 * gives the build log pane (`JobLogLines`) and its rows the sizes CSS would,
 * and a `scrollTop` clamped to the content, for every test in the file.
 */
export function installFakeLogPaneLayout() {
  const offsets = new WeakMap<Element, number>()
  const restore: (() => void)[] = []
  const override = (name: string, descriptor: PropertyDescriptor) => {
    for (const proto of [Element.prototype, HTMLElement.prototype]) {
      const previous = Object.getOwnPropertyDescriptor(proto, name)
      Object.defineProperty(proto, name, { configurable: true, ...descriptor })
      restore.push(() => {
        if (previous) Object.defineProperty(proto, name, previous)
        else Reflect.deleteProperty(proto, name)
      })
    }
  }

  beforeEach(() => {
    override('offsetHeight', {
      get(this: Element) {
        return isPane(this) ? PANE_HEIGHT : LOG_LINE_HEIGHT
      },
    })
    override('offsetWidth', { get: () => 800 })
    override('clientHeight', {
      get(this: Element) {
        return isPane(this) ? PANE_HEIGHT : LOG_LINE_HEIGHT
      },
    })
    override('scrollHeight', {
      get(this: Element) {
        return isPane(this)
          ? Math.max(PANE_HEIGHT, contentHeight(this))
          : LOG_LINE_HEIGHT
      },
    })
    override('scrollTop', {
      get(this: Element) {
        return offsets.get(this) ?? 0
      },
      set(this: Element, value: number) {
        const max = Math.max(0, this.scrollHeight - this.clientHeight)
        offsets.set(this, Math.min(Math.max(0, value), max))
        // Later, as in a browser: never from inside the code that scrolled.
        queueMicrotask(() => this.dispatchEvent(new Event('scroll')))
      },
    })
    override('scrollTo', {
      value(this: Element, options: ScrollToOptions) {
        this.scrollTop = options.top ?? 0
      },
    })
    override('getBoundingClientRect', {
      value(this: Element) {
        const text = this.querySelector('.whitespace-pre')?.textContent ?? ''
        const height = isPane(this)
          ? PANE_HEIGHT
          : LOG_LINE_HEIGHT * text.split('\n').length
        return new DOMRect(0, 0, 800, height)
      },
    })
  })
  afterEach(() => {
    while (restore.length) restore.pop()?.()
  })
}
