export function bucketArn(bucket: string): string {
  return `arn:aws:s3:::${bucket}`
}

export function objectArn(bucket: string): string {
  return `arn:aws:s3:::${bucket}/*`
}

export const ALL_BUCKETS_ARN = 'arn:aws:s3:::*'

/** List + get/put/delete objects in a single bucket (identity policies). */
export const IDENTITY_READ_WRITE_ACTIONS = [
  's3:ListBucket',
  's3:GetObject',
  's3:PutObject',
  's3:DeleteObject',
] as const

export function identityReadWriteResources(bucket: string): [string, string] {
  return [bucketArn(bucket), objectArn(bucket)]
}

function globMatch(pattern: string, value: string): boolean {
  const source = pattern.replace(/[.+^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*').replace(/\?/g, '.')
  return new RegExp(`^${source}$`, 's').test(value)
}

export function resourceMatchesBucket(resource: string, bucket: string): boolean {
  if (resource === '*') return true
  const prefix = 'arn:aws:s3:::'
  if (!resource.startsWith(prefix)) return false
  const rest = resource.slice(prefix.length)
  const bucketPart = rest.split('/')[0] ?? rest
  return globMatch(bucketPart, bucket)
}
