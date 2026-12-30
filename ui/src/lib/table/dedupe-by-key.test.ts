/// <reference types="bun" />
import { describe, expect, test } from 'bun:test'
import { dedupeByKey } from './dedupe-by-key'

interface Row {
  key: string
  version: number
}

const byKey = (row: Row) => row.key

describe('dedupeByKey', () => {
  test('empty list stays empty', () => {
    expect(dedupeByKey([], byKey)).toEqual([])
  })

  test('list without duplicates keeps its order and items', () => {
    const rows = [
      { key: 'a', version: 1 },
      { key: 'b', version: 1 },
    ]
    expect(dedupeByKey(rows, byKey)).toEqual(rows)
  })

  test('duplicate keeps the first position and the later data', () => {
    const rows = [
      { key: 'a', version: 1 },
      { key: 'b', version: 1 },
      { key: 'c', version: 1 },
      { key: 'a', version: 2 },
    ]
    expect(dedupeByKey(rows, byKey)).toEqual([
      { key: 'a', version: 2 },
      { key: 'b', version: 1 },
      { key: 'c', version: 1 },
    ])
  })

  test('every duplicate of a key collapses into one entry', () => {
    const rows = [
      { key: 'a', version: 1 },
      { key: 'a', version: 2 },
      { key: 'a', version: 3 },
    ]
    expect(dedupeByKey(rows, byKey)).toEqual([{ key: 'a', version: 3 }])
  })

  test('does not mutate the input list', () => {
    const rows = [
      { key: 'a', version: 1 },
      { key: 'a', version: 2 },
    ]
    dedupeByKey(rows, byKey)
    expect(rows).toEqual([
      { key: 'a', version: 1 },
      { key: 'a', version: 2 },
    ])
  })
})