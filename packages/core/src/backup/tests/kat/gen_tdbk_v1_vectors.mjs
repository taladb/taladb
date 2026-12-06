// Independent known-answer vectors for the TDBK v1 container.
//
// Written against the specification (V014_M2_CONTAINER_SPECIFICATION.md), not
// the Rust code, and computed with Node's `crypto` (OpenSSL), so the Rust
// implementation (RustCrypto aes-gcm, aead-stream, hmac, pbkdf2) is checked
// against a second implementation of every primitive and of the framing.
//
//   node gen_tdbk_v1_vectors.mjs > tdbk_v1_vectors.json
//
// Payloads are synthetic: byte i = (i * 31 + 7) mod 256. No real data.
import { createCipheriv, createHash, createHmac, pbkdf2Sync } from 'node:crypto'

const CHUNK = 65536
const HEADER_LEN = 96

const u16 = (v) => { const b = Buffer.alloc(2); b.writeUInt16LE(v); return b }
const u32 = (v) => { const b = Buffer.alloc(4); b.writeUInt32LE(v); return b }
const hex = (b) => Buffer.from(b).toString('hex')
const fill = (n, seed) => Buffer.from(Array.from({ length: n }, (_, i) => (i * 7 + seed) & 0xff))
const payload = (n) => Buffer.from(Array.from({ length: n }, (_, i) => (i * 31 + 7) & 0xff))

function prefix({ kdf, iterations, backupId, salt, noncePrefix }) {
  const p = Buffer.concat([
    Buffer.from('TDBK'), u16(1), u16(0), u32(HEADER_LEN),
    Buffer.from([1, kdf]), u16(1), u32(CHUNK), u32(iterations),
    backupId, salt, noncePrefix, Buffer.from([0]),
  ])
  if (p.length !== 64) throw new Error('prefix length')
  return p
}

function vector(name, opts, payloadLen) {
  const backupId = fill(16, 0x10), salt = fill(16, 0x20), noncePrefix = fill(7, 0x30)
  const kdf = opts.passphrase === undefined ? 2 : 1
  const iterations = kdf === 1 ? opts.iterations : 0
  const ikm = kdf === 1
    ? pbkdf2Sync(Buffer.from(opts.passphrase, 'utf8'), salt, iterations, 32, 'sha256')
    : opts.rawKey
  const pre = prefix({ kdf, iterations, backupId, salt, noncePrefix })
  const mac = (label) => createHmac('sha256', ikm).update(Buffer.from(label, 'latin1')).update(pre).digest()
  const streamKey = mac('taladb.backup.v1 stream key\0')
  const keyCheck = mac('taladb.backup.v1 key check\0')
  const header = Buffer.concat([pre, keyCheck])
  const pt = payload(payloadLen)
  // Framing: full chunks while more data follows; the rest (0..=CHUNK
  // bytes, a full chunk for an exact multiple, empty for an empty payload)
  // is the final chunk.
  const pieces = []
  let off = 0
  while (pt.length - off > CHUNK) { pieces.push(pt.subarray(off, off + CHUNK)); off += CHUNK }
  pieces.push(pt.subarray(off))
  const sealed = pieces.map((piece, i) => {
    const last = i === pieces.length - 1
    const counter = Buffer.alloc(4); counter.writeUInt32BE(i)
    const nonce = Buffer.concat([noncePrefix, counter, Buffer.from([last ? 1 : 0])])
    const c = createCipheriv('aes-256-gcm', streamKey, nonce)
    c.setAAD(header)
    return Buffer.concat([c.update(piece), c.final(), c.getAuthTag()])
  })
  const artifact = Buffer.concat([header, ...sealed])
  return {
    name,
    kdf: kdf === 1 ? 'pbkdf2-sha256' : 'raw',
    passphrase: opts.passphrase ?? null,
    iterations,
    raw_key: kdf === 2 ? hex(opts.rawKey) : null,
    backup_id: hex(backupId),
    salt: hex(salt),
    nonce_prefix: hex(noncePrefix),
    payload_len: payloadLen,
    ikm: hex(ikm),
    stream_key: hex(streamKey),
    key_check: hex(keyCheck),
    header: hex(header),
    chunks: sealed.length,
    artifact_len: artifact.length,
    artifact_sha256: createHash('sha256').update(artifact).digest('hex'),
    artifact: artifact.length <= 4096 ? hex(artifact) : null,
  }
}

const rawKey = fill(32, 0x40)
const vectors = [
  vector('raw-empty', { rawKey }, 0),
  vector('raw-one-byte', { rawKey }, 1),
  vector('raw-100', { rawKey }, 100),
  vector('raw-exact-chunk', { rawKey }, CHUNK),
  vector('raw-chunk-plus-one', { rawKey }, CHUNK + 1),
  vector('raw-two-exact-chunks', { rawKey }, 2 * CHUNK),
  vector('pbkdf2-600k-33', { passphrase: 'correct horse battery staple', iterations: 600000 }, 33),
]
process.stdout.write(JSON.stringify({
  format: 'TDBK v1',
  generator: 'gen_tdbk_v1_vectors.mjs (Node crypto / OpenSSL)',
  node: process.version,
  payload_rule: 'byte i = (i * 31 + 7) mod 256',
  vectors,
}, null, 2) + '\n')
