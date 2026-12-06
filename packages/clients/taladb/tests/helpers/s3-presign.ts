// Test-only SigV4 query presigning: the part of "the application's backend"
// the MinIO tests need. Not shipped, and not a dependency of taladb/backup.

import { createHash, createHmac } from 'node:crypto';

export interface S3Credentials {
  endpoint: string; // http://127.0.0.1:9000
  accessKey: string;
  secretKey: string;
  region?: string;
}

const enc = (s: string) => encodeURIComponent(s).replace(/[!'()*]/g, (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`);
const hmac = (k: string | Buffer, s: string) => createHmac('sha256', k).update(s).digest();

/**
 * A presigned URL for `method` on `path` (`/bucket/key`). Every header in
 * `signedHeaders` is covered by the signature and must be sent as given.
 */
export function presign(
  c: S3Credentials,
  method: string,
  path: string,
  opts: { expires?: number; now?: Date; signedHeaders?: Record<string, string>; query?: Record<string, string> } = {},
): { url: string; headers: Record<string, string> } {
  const u = new URL(c.endpoint);
  const amzDate = (opts.now ?? new Date()).toISOString().replace(/[:-]|\.\d{3}/g, '');
  const date = amzDate.slice(0, 8);
  const region = c.region ?? 'us-east-1';
  const scope = `${date}/${region}/s3/aws4_request`;
  const signed: Record<string, string> = { host: u.host };
  for (const [k, v] of Object.entries(opts.signedHeaders ?? {})) signed[k.toLowerCase()] = v;
  const names = Object.keys(signed).sort();
  const q: Record<string, string> = {
    ...opts.query,
    'X-Amz-Algorithm': 'AWS4-HMAC-SHA256',
    'X-Amz-Credential': `${c.accessKey}/${scope}`,
    'X-Amz-Date': amzDate,
    'X-Amz-Expires': String(opts.expires ?? 300),
    'X-Amz-SignedHeaders': names.join(';'),
  };
  const canonicalQuery = Object.keys(q)
    .sort()
    .map((k) => `${enc(k)}=${enc(q[k])}`)
    .join('&');
  const canonicalPath = path.split('/').map(enc).join('/');
  const canonical = [
    method,
    canonicalPath,
    canonicalQuery,
    names.map((n) => `${n}:${signed[n].trim()}\n`).join(''),
    names.join(';'),
    'UNSIGNED-PAYLOAD',
  ].join('\n');
  const toSign = ['AWS4-HMAC-SHA256', amzDate, scope, createHash('sha256').update(canonical).digest('hex')].join('\n');
  let key = hmac(`AWS4${c.secretKey}`, date);
  key = hmac(key, region);
  key = hmac(key, 's3');
  key = hmac(key, 'aws4_request');
  const sig = createHmac('sha256', key).update(toSign).digest('hex');
  const headers = { ...(opts.signedHeaders ?? {}) };
  return { url: `${u.origin}${canonicalPath}?${canonicalQuery}&X-Amz-Signature=${sig}`, headers };
}
