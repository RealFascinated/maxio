/**
 * Keeps one item per key, in a single linear pass. The first occurrence sets the position and a
 * later occurrence replaces its data, so the list keeps the order it was first seen in while showing
 * the newest data. Needed when pages loaded at different times can list the same key twice, which
 * would otherwise crash a keyed `{#each}`.
 */
export function dedupeByKey<Item>(items: Item[], getKey: (item: Item) => string): Item[] {
  const indexByKey = new Map<string, number>()
  const result: Item[] = []
  for (const item of items) {
    const key = getKey(item)
    const existingIndex = indexByKey.get(key)
    if (existingIndex === undefined) {
      indexByKey.set(key, result.length)
      result.push(item)
    } else {
      result[existingIndex] = item
    }
  }
  return result
}
