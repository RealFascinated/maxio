/// <reference types="bun" />
import { describe, expect, test } from 'bun:test'
import type { VirtualItem } from '@tanstack/svelte-virtual'
import { VIRTUAL_ROW_HEIGHT, virtualPadding, windowWithFocusedRow } from './virtual-rows'

/** Builds a virtual item for row `index` in a list whose rows all have the table row height. */
function virtualItem(index: number): VirtualItem {
  const start = index * VIRTUAL_ROW_HEIGHT
  return { key: index, index, start, end: start + VIRTUAL_ROW_HEIGHT, size: VIRTUAL_ROW_HEIGHT, lane: 0 }
}

/** Builds the window of rows `[first, last]` inclusive. */
function windowOf(first: number, last: number): VirtualItem[] {
  return Array.from({ length: last - first + 1 }, (_, offset) => virtualItem(first + offset))
}

describe('virtualPadding', () => {
  test('first window has no top spacer and pads the rest of the list below', () => {
    const rowCount = 100
    const padding = virtualPadding(windowOf(0, 4), rowCount * VIRTUAL_ROW_HEIGHT, 0)
    expect(padding).toEqual({ top: 0, bottom: (rowCount - 5) * VIRTUAL_ROW_HEIGHT })
  })

  test('last window has no bottom spacer and pads the rows above it', () => {
    const rowCount = 100
    const padding = virtualPadding(windowOf(95, 99), rowCount * VIRTUAL_ROW_HEIGHT, 0)
    expect(padding).toEqual({ top: 95 * VIRTUAL_ROW_HEIGHT, bottom: 0 })
  })

  test('scroll margin is subtracted from both spacers', () => {
    const scrollMargin = 120
    const rowCount = 10
    const items = windowOf(0, 1).map((item) => ({ ...item, start: item.start + scrollMargin, end: item.end + scrollMargin }))
    const padding = virtualPadding(items, rowCount * VIRTUAL_ROW_HEIGHT, scrollMargin)
    expect(padding).toEqual({ top: 0, bottom: (rowCount - 2) * VIRTUAL_ROW_HEIGHT })
  })

  test('window past the end of the total size never gives a negative bottom spacer', () => {
    const padding = virtualPadding(windowOf(9, 10), 10 * VIRTUAL_ROW_HEIGHT, 0)
    expect(padding).toEqual({ top: 9 * VIRTUAL_ROW_HEIGHT, bottom: 0 })
  })

  test('empty list has no spacers', () => {
    expect(virtualPadding([], 0, 0)).toEqual({ top: 0, bottom: 0 })
  })
})

describe('windowWithFocusedRow', () => {
  test('returns the window unchanged when no row is focused', () => {
    const indexes = [0, 1, 2]
    expect(windowWithFocusedRow(indexes, null, 10)).toBe(indexes)
    expect(windowWithFocusedRow(indexes, -1, 10)).toBe(indexes)
  })

  test('adds a focused row that scrolled out of the window, in order', () => {
    expect(windowWithFocusedRow([5, 6, 7], 2, 10)).toEqual([2, 5, 6, 7])
    expect(windowWithFocusedRow([0, 1], 8, 10)).toEqual([0, 1, 8])
  })

  test('does not duplicate a focused row already in the window', () => {
    const indexes = [3, 4, 5]
    expect(windowWithFocusedRow(indexes, 4, 10)).toBe(indexes)
  })

  test('ignores a focused row past the end when the list shrank', () => {
    const indexes = [0, 1, 2]
    expect(windowWithFocusedRow(indexes, 9, 3)).toBe(indexes)
  })

  test('empty list stays empty even with a focused row', () => {
    expect(windowWithFocusedRow([], 0, 0)).toEqual([])
  })
})