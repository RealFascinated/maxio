import { newStatement, serializePolicyDocument } from './document'
import type { PolicyStatement } from './types'

function wrap(statement: PolicyStatement): string {
  return serializePolicyDocument({ Version: '2012-10-17', Statement: [statement] }, true)
}

export function defaultIdentityPolicy(): string {
  return wrap(newStatement('identity'))
}

export function defaultBucketPolicy(bucket: string): string {
  return wrap(newStatement('bucket', bucket))
}
