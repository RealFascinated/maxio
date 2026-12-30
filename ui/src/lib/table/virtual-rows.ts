import type { VirtualItem } from '@tanstack/svelte-virtual'

/** Row height in px. Table cells are `h-8`, so virtual offsets match the rendered rows. */
export const VIRTUAL_ROW_HEIGHT = 32

/**
 * Nearest scrolling ancestor of a table body. The console shell scrolls its `<main>`, not the
 * table container, so virtual rows are measured against it.
 */
export function scrollContainerOf(body: HTMLElement): HTMLElement | null {
  return body.closest('main')
}

/**
 * Distance from the top of the scroll container's content to the top of the table body.
 * Virtual row offsets start at this margin, so it has to be subtracted when padding is computed.
 */
export function bodyOffsetInScroll(body: HTMLElement, scroll: HTMLElement): number {
  return body.getBoundingClientRect().top - scroll.getBoundingClientRect().top + scroll.scrollTop
}

/**
 * Height of the unrendered rows between `previous` and `item`. A focused row kept outside the
 * window makes the rendered items non-contiguous, so every gap needs its own spacer. The first
 * item's gap is measured from the top of the table body.
 */
export function gapBefore(item: VirtualItem, previous: VirtualItem | undefined, scrollMargin: number): number {
  const previousEnd = previous ? previous.end : scrollMargin
  return Math.max(0, item.start - previousEnd)
}

/**
 * Adds the focused row to a virtual window, so the row stays rendered after it scrolls away and
 * keeps keyboard focus. Returns the window unchanged when no row is focused, the row is no longer
 * listed (`focusedIndex` is -1 or null), or it is already in the window. Indexes outside
 * `[0, count)` are never returned, so a stale count cannot point past the last row.
 */
export function windowWithFocusedRow(
  windowIndexes: number[],
  focusedIndex: number | null,
  count: number,
): number[] {
  if (focusedIndex === null || focusedIndex < 0 || focusedIndex >= count) return windowIndexes
  if (windowIndexes.includes(focusedIndex)) return windowIndexes
  return [...windowIndexes, focusedIndex].sort((a, b) => a - b)
}

/** Dialogs and menus that a row action opens. Focus inside them still belongs to that row. */
const ROW_OVERLAY_SELECTOR = '[role="dialog"], [role="alertdialog"], [role="menu"]'

/**
 * Whether a focus event moved focus out of the table, so the focused row should be forgotten. A `focusin`
 * counts when its target is outside the table; a `focusout` counts when nothing takes focus (a click on
 * plain page content). Focus moving into a dialog or menu does not count, because it returns to the row.
 */
export function focusLeftTable(event: FocusEvent, body: HTMLElement): boolean {
  const target = event.target
  if (!(target instanceof Element) || body.contains(target)) return false
  if (target.closest(ROW_OVERLAY_SELECTOR)) return false
  return event.type === 'focusin' || event.relatedTarget === null
}

/**
 * Index of the row that takes the place of a removed row: the same position, or the last row
 * when the removed row was last. Null when no rows are left, so focus goes to the filter input.
 */
export function replacementRowIndex(removedIndex: number, count: number): number | null {
  if (count === 0) return null
  return Math.min(removedIndex, count - 1)
}

/**
 * Height of the spacer rows above and below the rendered window, so the scrollbar covers the
 * full list. `totalSize` is the virtualizer's size without the scroll margin.
 */
export function virtualPadding(
  items: VirtualItem[],
  totalSize: number,
  scrollMargin: number,
): { top: number; bottom: number } {
  const first = items[0]
  const last = items.at(-1)
  if (!first || !last) return { top: 0, bottom: 0 }
  return {
    top: first.start - scrollMargin,
    bottom: Math.max(0, totalSize - (last.end - scrollMargin)),
  }
}
