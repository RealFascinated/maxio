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
