// securaCV evidence-envelope verifier core (shared by the offline HTML viewer and
// the Node parity tests). Dependency-free; uses Web Crypto (`globalThis.crypto.subtle`),
// available in modern browsers and Node 20+.
//
// This MUST stay byte-for-byte equivalent to the Rust verifier:
//   - canonical JSON:        src/canonical_json.rs   ("securacv-cjson-v1")
//   - domain separation:     src/crypto/signatures.rs (domain_separated_hash)
//   - envelope verification: src/envelope.rs          (verify_envelope)
// Cross-language parity is pinned by tests/fixtures/envelope/*.
//
// Post-quantum (ML-DSA-44) signatures are NOT verified here: the offline viewer checks
// Ed25519 + the full hash chain and reports PQ as "not checked" (matching SignatureMode::Compat).

'use strict';

const ENVELOPE_FORMAT = 'securacv-evidence-envelope';
const ENVELOPE_VERSION = 1;
const MAX_SAFE = 9007199254740991; // Number.MAX_SAFE_INTEGER

// The canonical v1 manifest (mirror of EvidenceManifest::v1()). A v1 envelope MUST carry this.
const V1_MANIFEST = {
  permitted_fields: ['event_type', 'time_bucket', 'zone_id', 'confidence', 'kernel_version', 'ruleset_id'],
  forbidden_fields: ['raw_media', 'precise_timestamp', 'absolute_location', 'stable_identifier', 'free_text'],
  time_granularity: { min_bucket_s: 300, default_bucket_s: 600 },
  hash_rule: 'SHA256(prev_hash || payload_json_utf8_bytes)',
  canonicalization: 'securacv-cjson-v1',
  signature_domains: {
    sealed_log_entry: 'securacv:pwk:sealed-log-entry:v2',
    checkpoint: 'securacv:pwk:sealed-log-checkpoint:v2',
    break_glass: 'securacv:pwk:break-glass-receipt:v2',
    export_receipt: 'securacv:pwk:export-receipt:v2',
  },
  signature_schemes: { classical: 'ed25519', pq: 'mldsa44' },
};

// ---- byte helpers --------------------------------------------------------

function bytesToHex(bytes) {
  let s = '';
  for (let i = 0; i < bytes.length; i++) s += bytes[i].toString(16).padStart(2, '0');
  return s;
}

function hexToBytes(hex) {
  if (typeof hex !== 'string' || hex.length % 2 !== 0) throw new Error('invalid hex string');
  const out = new Uint8Array(hex.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(hex.substr(i * 2, 2), 16);
  return out;
}

// Accept a 32-byte value encoded either as a hex string (envelope view fields) or as a
// JSON array of byte integers (the embedded ExportReceiptEntry fields).
function toBytes(value) {
  if (typeof value === 'string') return hexToBytes(value);
  if (Array.isArray(value)) return Uint8Array.from(value);
  throw new Error('expected hex string or byte array');
}

function concatBytes(...parts) {
  let len = 0;
  for (const p of parts) len += p.length;
  const out = new Uint8Array(len);
  let off = 0;
  for (const p of parts) { out.set(p, off); off += p.length; }
  return out;
}

function le32(n) {
  return new Uint8Array([n & 0xff, (n >>> 8) & 0xff, (n >>> 16) & 0xff, (n >>> 24) & 0xff]);
}

const utf8 = (s) => new TextEncoder().encode(s);

// ---- canonical JSON ("securacv-cjson-v1") --------------------------------

function canonicalString(s) {
  let out = '"';
  for (const ch of s) {
    const code = ch.codePointAt(0);
    if (ch === '"') out += '\\"';
    else if (ch === '\\') out += '\\\\';
    else if (code === 0x08) out += '\\b';
    else if (code === 0x0c) out += '\\f';
    else if (ch === '\n') out += '\\n';
    else if (ch === '\r') out += '\\r';
    else if (ch === '\t') out += '\\t';
    else if (code < 0x20) out += '\\u' + code.toString(16).padStart(4, '0');
    else out += ch;
  }
  return out + '"';
}

// Compare two strings by UTF-16 code-unit order (matches Rust's encode_utf16 ordering).
function cmpUtf16(a, b) {
  const len = Math.min(a.length, b.length);
  for (let i = 0; i < len; i++) {
    const d = a.charCodeAt(i) - b.charCodeAt(i);
    if (d !== 0) return d;
  }
  return a.length - b.length;
}

function canonicalize(value) {
  if (value === null) return 'null';
  if (value === true) return 'true';
  if (value === false) return 'false';
  if (typeof value === 'number') {
    if (!Number.isInteger(value)) throw new Error('canonical JSON does not permit floating-point numbers');
    if (value < -MAX_SAFE || value > MAX_SAFE) throw new Error('integer outside JS safe-integer range');
    return String(value);
  }
  if (typeof value === 'string') return canonicalString(value);
  if (Array.isArray(value)) return '[' + value.map(canonicalize).join(',') + ']';
  if (typeof value === 'object') {
    const keys = Object.keys(value).sort(cmpUtf16);
    return '{' + keys.map((k) => canonicalString(k) + ':' + canonicalize(value[k])).join(',') + '}';
  }
  throw new Error('unsupported JSON value in canonical serialization');
}

const canonicalBytes = (value) => utf8(canonicalize(value));

// ---- crypto --------------------------------------------------------------

async function sha256(bytes) {
  const digest = await globalThis.crypto.subtle.digest('SHA-256', bytes);
  return new Uint8Array(digest);
}

async function domainSeparatedHash(domain, entryHash) {
  const d = utf8(domain);
  return sha256(concatBytes(le32(d.length), d, entryHash));
}

// Version tag of the cutoff-bound checkpoint message (src/log/mod.rs CHECKPOINT_CUTOFF_TAG).
const CHECKPOINT_CUTOFF_TAG = 'securacv:pwk:sealed-log-checkpoint-cutoff:v3';

function le64(n) {
  const b = new Uint8Array(8);
  new DataView(b.buffer).setBigUint64(0, BigInt.asUintN(64, BigInt(n)), true);
  return b;
}

async function hashEntry(prevHash, payloadStr) {
  return sha256(concatBytes(prevHash, utf8(payloadStr)));
}

// ---- device-key rotation lineage -----------------------------------------
// Mirrors src/crypto/signatures.rs (rotation_binding_hash) and
// src/envelope.rs (envelope_key_lineage). A rotated device's envelope carries
// rows signed by earlier keys; the evidence for trusting those keys travels
// IN the envelope as KeyRotation records (new key's possession attestation +
// prev key's authorization, distinct domains), walked BACKWARD from the
// provenance anchor.

const DOMAIN_KEY_ROTATION = 'securacv:pwk:device-key-rotation:v1';
const DOMAIN_KEY_ROTATION_AUTHZ = 'securacv:pwk:device-key-rotation-authz:v1';

async function rotationBindingHash(domain, prevKeyBytes, newKeyBytes) {
  const inner = await sha256(concatBytes(prevKeyBytes, newKeyBytes));
  return domainSeparatedHash(domain, inner);
}

// Returns { keys: [Uint8Array...oldest->newest], rowKey: [keyIndex per sealed row] }.
// Throws on a CHAINING rotation whose attestation/authorization fails (tampered
// identity evidence). Rotations that do not chain into the anchor cannot extend
// the lineage; their rows still verify (or fail) like any other row.
async function envelopeKeyLineage(entries, provenanceKeyBytes) {
  const rotations = [];
  for (let row = 0; row < entries.length; row++) {
    let parsed;
    try { parsed = JSON.parse(entries[row].payload_json); } catch { continue; }
    if (!parsed || parsed.record_type !== 'key_rotation') continue;
    rotations.push({
      row,
      prev: Uint8Array.from(parsed.prev_public_key || []),
      next: Uint8Array.from(parsed.new_public_key || []),
      attestation: Uint8Array.from(parsed.new_key_attestation || []),
      authorization: Uint8Array.from(parsed.prev_key_authorization || []),
    });
  }
  const keysRev = [provenanceKeyBytes];
  const chainedRows = [];
  let current = provenanceKeyBytes;
  for (let i = rotations.length - 1; i >= 0; i--) {
    const rot = rotations[i];
    if (rot.next.length !== 32 || rot.prev.length !== 32 || !bytesEqual(rot.next, current)) continue;
    const attMsg = await rotationBindingHash(DOMAIN_KEY_ROTATION, rot.prev, rot.next);
    if (!(await verifyEd25519(rot.next, rot.attestation, attMsg))) {
      throw chainFail(`key rotation at row ${rot.row}: possession attestation invalid`,
        'sealed_events', rot.row, 'key_rotation_invalid');
    }
    if (rot.authorization.length > 0) {
      const authzMsg = await rotationBindingHash(DOMAIN_KEY_ROTATION_AUTHZ, rot.prev, rot.next);
      if (!(await verifyEd25519(rot.prev, rot.authorization, authzMsg))) {
        throw chainFail(`key rotation at row ${rot.row}: predecessor authorization invalid`,
          'sealed_events', rot.row, 'key_rotation_invalid');
      }
    }
    // Legacy records (empty authorization) are anchored by their row's entry
    // signature under the predecessor, which the chain walk enforces because
    // the row's assigned signer IS that predecessor.
    keysRev.push(rot.prev);
    chainedRows.push(rot.row);
    current = rot.prev;
  }
  keysRev.reverse();
  chainedRows.reverse();
  // Rows up to and INCLUDING a chaining rotation row are signed by the
  // retiring key; the successor signs from the next row on.
  const rowKey = [];
  let active = 0;
  let nextRot = 0;
  for (let row = 0; row < entries.length; row++) {
    rowKey.push(active);
    if (nextRot < chainedRows.length && chainedRows[nextRot] === row) { active++; nextRot++; }
  }
  return { keys: keysRev, rowKey };
}

async function verifyEd25519AnyOf(keys, signatureBytes, message) {
  for (const key of keys) {
    if (await verifyEd25519(key, signatureBytes, message)) return true;
  }
  return false;
}

async function verifyEd25519(pubKeyBytes, signatureBytes, message) {
  let key;
  try {
    key = await globalThis.crypto.subtle.importKey('raw', pubKeyBytes, { name: 'Ed25519' }, false, ['verify']);
  } catch (e) {
    throw new Error('this runtime lacks Ed25519 Web Crypto support: ' + e.message);
  }
  return globalThis.crypto.subtle.verify('Ed25519', key, signatureBytes, message);
}

// Probe whether this runtime can verify Ed25519 at all. Older engines (Safari < 17,
// pre-2023 Firefox) ship Web Crypto but not the Ed25519 algorithm; importKey throws there.
// We use this to report "inconclusive" instead of falsely rejecting valid evidence.
// Cached: support is static for the page's lifetime, and caching the promise also collapses
// concurrent verifications onto a single probe.
let ed25519SupportPromise = null;
function ed25519Supported() {
  if (!ed25519SupportPromise) {
    ed25519SupportPromise = (async () => {
      try {
        // RFC 8032 §7.1 test-vector public key — a known-valid 32-byte Ed25519 key.
        const probe = hexToBytes('d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a');
        await globalThis.crypto.subtle.importKey('raw', probe, { name: 'Ed25519' }, false, ['verify']);
        return true;
      } catch {
        return false;
      }
    })();
  }
  return ed25519SupportPromise;
}

// ---- serde-faithful serialization (for hashing the artifact and receipt) -------------
// These reproduce `serde_json::to_vec(...)` byte-for-byte: struct field order is fixed (NOT the
// input JSON's key order), integers print bare, and the single float field (`confidence`, an f32)
// is formatted to match serde/ryu. Empirically, re-stringifying serde's f32 text in JS matches
// for every value except integer-valued floats, where serde writes "1.0"/"0.0" — handled below.

function serInt(n) {
  if (typeof n !== 'number' || !Number.isInteger(n)) throw new Error('expected integer, got ' + n);
  return String(n);
}

function serF32(v) {
  if (typeof v !== 'number' || !isFinite(v)) throw new Error('invalid f32 value: ' + v);
  if (Number.isInteger(v)) return v.toFixed(1); // serde prints 1.0f32 as "1.0", 0.0f32 as "0.0"
  const s = String(v);
  if (s.indexOf('e') !== -1 || s.indexOf('E') !== -1) {
    throw new Error('f32 value uses exponent notation; cannot reproduce serde bytes: ' + s);
  }
  return s;
}

const serBytes = (arr) => '[' + Array.from(arr, serInt).join(',') + ']';
const serStr = (s) => canonicalString(s); // serde-compatible escaping
function serEnum(v) {
  if (typeof v !== 'string') throw new Error('expected unit enum string');
  return serStr(v);
}
const serTimeBucket = (tb) => `{"start_epoch_s":${serInt(tb.start_epoch_s)},"size_s":${serInt(tb.size_s)}}`;

function serExportEvent(e) {
  return `{"event_type":${serEnum(e.event_type)},"time_bucket":${serTimeBucket(e.time_bucket)},` +
    `"zone_id":${serStr(e.zone_id)},"confidence":${serF32(e.confidence)},` +
    `"kernel_version":${serStr(e.kernel_version)},"ruleset_id":${serStr(e.ruleset_id)},` +
    `"ruleset_hash":${serBytes(e.ruleset_hash)}}`;
}

function serExportFailure(f) {
  return `{"failure_type":${serEnum(f.failure_type)},"time_bucket":${serTimeBucket(f.time_bucket)},` +
    `"details":${f.details == null ? 'null' : serStr(f.details)},` +
    `"kernel_version":${serStr(f.kernel_version)},"ruleset_id":${serStr(f.ruleset_id)},` +
    `"ruleset_hash":${serBytes(f.ruleset_hash)}}`;
}

function serExportBucket(b) {
  return `{"time_bucket":${serTimeBucket(b.time_bucket)},` +
    `"events":[${b.events.map(serExportEvent).join(',')}],` +
    `"failures":[${b.failures.map(serExportFailure).join(',')}]}`;
}

const serExportBatch = (bt) => `{"buckets":[${bt.buckets.map(serExportBucket).join(',')}]}`;

function serExportArtifact(a) {
  return `{"batches":[${a.batches.map(serExportBatch).join(',')}],` +
    `"max_events_per_batch":${serInt(a.max_events_per_batch)},` +
    `"jitter_s":${serInt(a.jitter_s)},"jitter_step_s":${serInt(a.jitter_step_s)}}`;
}

const serExportWindow = (w) =>
  `{"start_epoch_s":${serInt(w.start_epoch_s)},"end_epoch_s":${serInt(w.end_epoch_s)}}`;

// 32-byte hashes: serde's [u8; 32] is exactly 32 integers 0..=255 (Rust refuses anything else).
function serBytes32(arr) {
  if (!Array.isArray(arr) || arr.length !== 32) throw new Error('expected a 32-byte array');
  for (const b of arr) if (!Number.isInteger(b) || b < 0 || b > 255) throw new Error('byte out of range: ' + b);
  return serBytes(arr);
}
const serOptStr = (v) => (v == null ? 'null' : serStr(v));
// break_glass::OperatorContext: field order fixed by src/break_glass/core.rs; case_ref and
// requester_key are `#[serde(default)]` WITHOUT skip, so serde writes null when absent.
function serOperatorContext(c) {
  return `{"requester_name":${serStr(c.requester_name)},"reason_code":${serStr(c.reason_code)},` +
    `"case_ref":${serOptStr(c.case_ref)},"requester_key":${serOptStr(c.requester_key)}}`;
}
// ExportContext: both members skip when absent (Option + skip_serializing_if), in struct order.
function serExportContext(x) {
  const parts = [];
  if (x.operator != null) parts.push(`"operator":${serOperatorContext(x.operator)}`);
  if (x.recipient_commitment != null) parts.push(`"recipient_commitment":${serBytes32(x.recipient_commitment)}`);
  return '{' + parts.join(',') + '}';
}
// `auth_mode`, `window`, `token_id`, `context` and `authorizing_receipt` are optional trailing
// fields the Rust side skips when absent (legacy receipts); serialize each only when present, in
// struct order, so every receipt generation hashes to the bytes the device signed. `auth_mode` is
// an opaque label here: the viewer never interprets it, and a new credential class must not break
// an old viewer. `token_id` is the paired bearer's id. `context` is DECLARED at export (a
// self-export's operator; a salted recipient commitment); `authorizing_receipt` names the Granted
// break-glass receipt whose token authorized a quorum export, and is LAST because it is the newest
// field of `ExportReceipt` in src/lib.rs.
function serExportReceipt(r) {
  let s = `{"time_bucket":${serTimeBucket(r.time_bucket)},"ruleset_hash":${serBytes(r.ruleset_hash)},` +
    `"batch_size":${serInt(r.batch_size)},"artifact_hash":${serBytes(r.artifact_hash)}`;
  if (r.auth_mode != null) s += `,"auth_mode":${serEnum(r.auth_mode)}`;
  if (r.window != null) s += `,"window":${serExportWindow(r.window)}`;
  if (r.token_id != null) s += `,"token_id":${serStr(r.token_id)}`;
  if (r.context != null) s += `,"context":${serExportContext(r.context)}`;
  if (r.authorizing_receipt != null) s += `,"authorizing_receipt":${serBytes32(r.authorizing_receipt)}`;
  return s + '}';
}

// The kernel's display_safe (src/break_glass/core.rs is_forbidden_text_char, range by range — the
// same class as the break-glass console's displaySafe): anything that could forge or hide a
// displayed line becomes U+FFFD.
function displaySafe(s) {
  return String(s == null ? '' : s).replace(
    /[\u0000-\u001f\u007f-\u009f\u00ad\u034f\u061c\u0600-\u0605\u06dd\u070f\u0890-\u0891\u08e2\u115f-\u1160\u17b4-\u17b5\u180b-\u180f\u200b-\u200f\u2028-\u202e\u2060-\u206f\u3164\ufe00-\ufe0f\ufeff\uffa0\ufff0-\ufffb\u{110bd}\u{110cd}\u{13430}-\u{13438}\u{1bca0}-\u{1bca3}\u{1d173}-\u{1d17a}\u{e0000}-\u{e0fff}]/gu,
    '\ufffd');
}

function isBytes32(arr) {
  return Array.isArray(arr) && arr.length === 32 && arr.every((b) => Number.isInteger(b) && b >= 0 && b <= 255);
}

// Structural rules shared with src/lib.rs verify_export_bundle and src/verify.rs
// export_authorization_shape (R0, R1, R6). Same strings. Returns the grant hash (hex) or null.
function checkReceiptAuthorizationShape(r) {
  if (r == null || r.authorizing_receipt == null) return null;
  if (!isBytes32(r.authorizing_receipt)) {
    throw new Error("export receipt's authorizing_receipt is not a 32-byte array"); // R0
  }
  if (r.auth_mode !== 'break_glass') { // R1
    // displaySafe, as Rust's display_safe: a forged mode never forges or hides an output line. A
    // non-string mode is named by kind (serde and JSON.stringify render numbers differently).
    const mode = r.auth_mode == null ? 'absent' : (typeof r.auth_mode === 'string' ? displaySafe(r.auth_mode) : 'a non-string value');
    throw new Error(`export receipt names an authorizing receipt but its auth_mode is ${mode}, not break_glass`);
  }
  if (r.context && r.context.operator != null) { // R6
    throw new Error("export receipt carries an operator context beside its authorizing receipt (a quorum export's operator is its grant's)");
  }
  return bytesToHex(Uint8Array.from(r.authorizing_receipt));
}

// The raw text of a top-level member's value in a JSON object text (the last one, as JSON.parse and
// serde_json keep the last of a duplicated key), or null. A ledger payload is hashed verbatim, so R0
// reads the bytes the device signed, not their JSON.parse image.
function topLevelMemberText(text, key) {
  let found = null;
  let depth = 0;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === '"') {
      let j = i + 1;
      while (j < text.length && text[j] !== '"') j += text[j] === '\\' ? 2 : 1;
      const str = text.slice(i, j + 1);
      i = j;
      if (depth !== 1) continue;
      let k = j + 1;
      while (k < text.length && /\s/.test(text[k])) k++;
      if (text[k] !== ':') continue;
      let name;
      try { name = JSON.parse(str); } catch (_) { continue; }
      if (name !== key) continue;
      let m = k + 1;
      let d = 0;
      let inStr = false;
      for (; m < text.length; m++) {
        const ch = text[m];
        if (inStr) {
          if (ch === '\\') m++;
          else if (ch === '"') inStr = false;
          continue;
        }
        if (ch === '"') inStr = true;
        else if (ch === '[' || ch === '{') d++;
        else if (ch === ']' || ch === '}') { if (d === 0) break; d--; }
        else if (ch === ',' && d === 0) break;
      }
      found = text.slice(k + 1, m).trim();
      i = m - 1;
      continue;
    }
    if (c === '{' || c === '[') depth++;
    else if (c === '}' || c === ']') depth--;
  }
  return found;
}

// R0 over a ledger payload's own bytes: Rust reads `authorizing_receipt` as 32 unsigned integer
// literals (serde_json's as_u64), so `4.0`, `4e0` or `-0` fail R0 there even though JSON.parse
// turns them into integers. Throws R0's string, or returns quietly.
function checkRawAuthorizingReceipt(payloadJson) {
  const raw = topLevelMemberText(payloadJson, 'authorizing_receipt');
  if (raw == null || raw === 'null') return;
  if (!/^\[\s*(?:\d+\s*,\s*){31}\d+\s*\]$/.test(raw)) {
    throw new Error("export receipt's authorizing_receipt is not a 32-byte array"); // R0
  }
}

// Cross-ledger export-authorization rules R0–R6, mirroring src/verify.rs
// check_export_authorizations byte for byte. `grants`: Map(grantHex -> {envelope}); `redeemedGrants`:
// Set(grantHex); `exports`: [[index, receiptObject, payloadJson?]] — with the ledger row's own
// payload text, R0 also reads the signed bytes (checkRawAuthorizingReceipt). Returns the count of
// receipts naming their grant, or throws an Error carrying `.index`.
function checkExportAuthorizations(grants, redeemedGrants, exports) {
  const seen = new Map();
  let authorized = 0;
  for (const [idx, r, raw] of exports) {
    let grant;
    try {
      if (raw != null && r != null && r.authorizing_receipt != null) checkRawAuthorizingReceipt(raw);
      grant = checkReceiptAuthorizationShape(r);
    } catch (e) {
      e.index = idx;
      throw e;
    }
    if (grant == null) continue;
    const fail = (why) => Object.assign(new Error(why), { index: idx });
    const g = grants.get(grant);
    if (!g) throw fail(`export receipt names authorizing receipt ${grant} but no Granted break-glass receipt has that hash`); // R2
    if (g.envelope !== 'export:events') {
      throw fail(`export receipt's authorizing grant ${grant} is for envelope '${displaySafe(g.envelope)}', not export:events`); // R3
    }
    if (!redeemedGrants.has(grant)) {
      throw fail(`export receipt's authorizing grant ${grant} has no redemption row — its token was never spent`); // R4
    }
    if (seen.has(grant)) {
      throw fail(`export receipts ${seen.get(grant)} and ${idx} both name authorizing grant ${grant} — a grant authorizes one export`); // R5
    }
    seen.set(grant, idx);
    authorized++;
  }
  return authorized;
}

const EXPORT_RECEIPT_KEYS = new Set(['time_bucket', 'ruleset_hash', 'batch_size', 'artifact_hash',
  'auth_mode', 'window', 'token_id', 'context', 'authorizing_receipt']);
// Diagnostic only: names keys this verifier cannot re-serialize. It NEVER changes status or ok.
function unknownReceiptFields(r) {
  const out = Object.keys(r || {}).filter((k) => !EXPORT_RECEIPT_KEYS.has(k));
  if (r && r.context && typeof r.context === 'object') {
    for (const k of Object.keys(r.context)) if (k !== 'operator' && k !== 'recipient_commitment') out.push('context.' + k);
  }
  return out;
}

// The entry-hash mismatch message, annotated (never softened) when the receipt carries fields
// this verifier does not know.
function receiptMismatchError(r) {
  const unknown = unknownReceiptFields(r);
  if (unknown.length === 0) return new Error('export receipt entry_hash mismatch');
  return new Error(`export receipt entry_hash mismatch (this receipt also carries field(s) this verifier does not know: ${unknown.join(', ')}; if a newer SecuraCV build wrote it, re-check with that build — the mismatch stands until then)`);
}

// Display-only lines naming what a receipt declares (never a verdict).
function receiptDisclosureLines(r) {
  const lines = [];
  const op = r && r.context && r.context.operator;
  if (op) lines.push(`Declared operator: ${displaySafe(op.requester_name)} (${displaySafe(op.reason_code)}) — declared by the exporting operator, not trustee-consented`);
  if (r && r.context && r.context.recipient_commitment != null) lines.push('Recipient: committed in the signed receipt (named only in the handoff sidecar)');
  if (r && r.authorizing_receipt != null && isBytes32(r.authorizing_receipt)) {
    lines.push(`Authorized by Granted break-glass receipt ${bytesToHex(Uint8Array.from(r.authorizing_receipt)).slice(0, 16)}… (consent recorded on the grant)`);
  }
  return lines;
}

// Sealed-log records are stored as the literal `payload_json` string and hashed verbatim by both
// verifiers, so the builder must serialize them in serde tagged-enum field order:
// `{"record_type":...,<variant fields>}`. (The Event variant carries `correlation_token`, which the
// canary bridge always leaves null — the firmware-side correlation tokens are not exported.)
function serSealedEvent(e) {
  return `{"record_type":"event","event_type":${serEnum(e.event_type)},` +
    `"time_bucket":${serTimeBucket(e.time_bucket)},"zone_id":${serStr(e.zone_id)},` +
    `"confidence":${serF32(e.confidence)},` +
    `"correlation_token":${e.correlation_token == null ? 'null' : serBytes(e.correlation_token)},` +
    `"kernel_version":${serStr(e.kernel_version)},"ruleset_id":${serStr(e.ruleset_id)},` +
    `"ruleset_hash":${serBytes(e.ruleset_hash)}}`;
}

function serSealedFailure(f) {
  return `{"record_type":"failure","failure_type":${serEnum(f.failure_type)},` +
    `"time_bucket":${serTimeBucket(f.time_bucket)},` +
    `"details":${f.details == null ? 'null' : serStr(f.details)},` +
    `"kernel_version":${serStr(f.kernel_version)},"ruleset_id":${serStr(f.ruleset_id)},` +
    `"ruleset_hash":${serBytes(f.ruleset_hash)}}`;
}

// ---- envelope digest -----------------------------------------------------

async function computeWholeEnvelopeDigest(envelope) {
  const input = JSON.parse(JSON.stringify(envelope));
  delete input.whole_envelope_digest;
  // Bind the artifact by reference (its committed hash), keeping the digest input float-free.
  input.artifact = bytesToHex(toBytes(envelope.export_receipt_entry.receipt.artifact_hash));
  return bytesToHex(await sha256(canonicalBytes(input)));
}

// ---- break-glass approvals commitment ------------------------------------

function canonicalApprovalBytes(approval) {
  const trustee = utf8(typeof approval.trustee === 'string' ? approval.trustee : approval.trustee[0]);
  const reqHash = toBytes(approval.request_hash);
  const sig = Uint8Array.from(approval.signature);
  return concatBytes(le32(trustee.length), trustee, reqHash, le32(sig.length), sig);
}

async function approvalsCommitment(approvals) {
  const entries = approvals.map(canonicalApprovalBytes);
  entries.sort((a, b) => {
    const len = Math.min(a.length, b.length);
    for (let i = 0; i < len; i++) { if (a[i] !== b[i]) return a[i] - b[i]; }
    return a.length - b.length;
  });
  const parts = [];
  for (const e of entries) parts.push(le32(e.length), e);
  return sha256(concatBytes(...parts));
}

// ---- chain walk ----------------------------------------------------------

function bytesEqual(a, b) {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

// Throw with a structured `failure` attached: {ledger, entry_id, kind} mirrors the Rust
// verifier's VerifyFailure (same serde wire values), pinned cross-language by the
// tampered_payload fixture in both test suites. The message text is unchanged.
function chainFail(message, ledger, entryId, kind) {
  const err = new Error(message);
  err.failure = { ledger, entry_id: entryId, kind };
  return err;
}

// `signers` mirrors src/envelope.rs ChainSigners: rows are signed by the
// device key current at write time, so a rotated device's ledgers mix signers.
//   { perEntry: keys, rowKey }  sealed events — row i must verify under
//                               keys[rowKey[i]] (switches at each rotation)
//   { anyOf: keys }             receipts/checkpoint — any validated lineage key
async function verifyLinearChain(entries, startHead, domain, signers, ledgerName, verifySig) {
  let expectedPrev = startHead;
  for (let i = 0; i < entries.length; i++) {
    const e = entries[i];
    const prev = toBytes(e.prev_hash);
    const entryHash = toBytes(e.entry_hash);
    if (!bytesEqual(prev, expectedPrev)) {
      throw chainFail(`${ledgerName} integrity check failed at index ${i}: prev_hash mismatch`,
        ledgerName, i, 'prev_hash_mismatch');
    }
    const computed = await hashEntry(expectedPrev, e.payload_json);
    if (!bytesEqual(computed, entryHash)) {
      throw chainFail(`${ledgerName} integrity check failed at index ${i}: entry_hash mismatch`,
        ledgerName, i, 'entry_hash_mismatch');
    }
    // The hash chain above is proven with SHA-256 alone. Only the Ed25519 signature needs Web
    // Crypto's Ed25519 — defer just that verdict when the runtime can't do it (see verifyEnvelope).
    if (verifySig) {
      const sig = Uint8Array.from(e.signatures.ed25519_signature);
      const msg = await domainSeparatedHash(domain, entryHash);
      const ok = signers.perEntry
        ? await verifyEd25519(signers.perEntry[signers.rowKey[i]], sig, msg)
        : await verifyEd25519AnyOf(signers.anyOf, sig, msg);
      if (!ok) {
        throw chainFail(`${ledgerName} signature verification failed at index ${i}`,
          ledgerName, i, 'signature_mismatch');
      }
    }
    expectedPrev = entryHash;
  }
  return expectedPrev;
}

function validateSummary(name, entriesLen, declaredCount, declaredHeadRaw, computedHead) {
  if (declaredCount !== entriesLen) {
    throw new Error(`${name} count mismatch: declared=${declaredCount}, actual=${entriesLen}`);
  }
  const declaredHead = declaredHeadRaw == null ? null : toBytes(declaredHeadRaw);
  if (entriesLen === 0) {
    if (declaredHead !== null) throw new Error(`${name} head_hash should be null for an empty ledger`);
  } else if (declaredHead === null || !bytesEqual(declaredHead, computedHead)) {
    throw new Error(`${name} head_hash does not match the verified chain head`);
  }
}

// ---- top-level verify ----------------------------------------------------

// The caller's trusted device key, or null when none was supplied. Shared by
// both verifiers so "the key you supplied" is parsed and refused identically.
function trustedKeyBytes(opts) {
  const trustedHex = ((opts && opts.trustedDeviceKeyHex) || '').trim().toLowerCase();
  if (!trustedHex) return null;
  // hexToBytes decodes a non-hex digit as 0, so a pasted key is checked for
  // shape here: a typo must be refused, never silently read as a different key.
  if (!/^[0-9a-f]*$/.test(trustedHex) || trustedHex.length % 2 !== 0) throw new Error('the supplied device key is not valid hex');
  const trusted = hexToBytes(trustedHex);
  if (trusted.length !== 32) throw new Error('the supplied device key must be 32 bytes (64 hex characters)');
  return trusted;
}

// Returns { status, ok, error?, sealed_events, break_glass_granted, break_glass_denied,
//           break_glass_redeemed, break_glass_unsealed, break_glass_vetoed,
//           export_receipts, pq_checked, warnings,
//           whole_envelope_digest, authorship }.
//
// Trust caveat, the same as verifyExportBundle's: the envelope carries its own
// device key (provenance.device_public_key), so without `opts.trustedDeviceKeyHex`
// the verdict means "internally consistent and signed by the key the envelope
// names" — authorship is self-attested. Supplying the key the device owner
// published upgrades it to confirmed authorship, or fails it if the keys differ.
async function verifyEnvelope(envelope, opts = {}) {
  const result = {
    status: 'compromised',
    ok: false,
    sealed_events: 0,
    break_glass_granted: 0,
    break_glass_denied: 0,
    break_glass_redeemed: 0,
    break_glass_unsealed: 0,
    break_glass_vetoed: 0,
    export_receipts: 0,
    export_receipts_authorized: 0,
    pq_checked: false,
    warnings: [],
    checks: [],
    whole_envelope_digest: envelope && envelope.whole_envelope_digest,
    authorship: 'envelope', device_public_key: null,
  };
  try {
    if (envelope.envelope_format !== ENVELOPE_FORMAT) throw new Error(`unknown envelope_format: ${envelope.envelope_format}`);
    if (envelope.envelope_version !== ENVELOPE_VERSION) throw new Error(`unsupported envelope_version ${envelope.envelope_version}`);
    result.checks.push('Envelope format and version recognized');

    // Authorship: compare the envelope's own key against the caller's trusted
    // key BEFORE any signature check, so "verified" means verified under the
    // key the caller trusts — never merely under the key the file names.
    const namedKey = hexToBytes(envelope.provenance.device_public_key);
    if (namedKey.length !== 32) throw new Error('provenance device_public_key must be 32 bytes');
    result.device_public_key = bytesToHex(namedKey);
    const trusted = trustedKeyBytes(opts);
    if (trusted) {
      if (!bytesEqual(trusted, namedKey)) {
        throw new Error('device key mismatch: this envelope names a different device key than the one you supplied');
      }
      result.authorship = 'trusted';
      result.checks.push('Envelope device key matches the trusted key you supplied');
    }

    // Manifest must equal the canonical v1 manifest ("rules travel with the data").
    if (canonicalize(envelope.manifest) !== canonicalize(V1_MANIFEST)) {
      throw new Error('manifest does not match the canonical v1 manifest for envelope_version 1');
    }
    result.checks.push('Manifest matches the canonical v1 ruleset');

    const expectedDigest = await computeWholeEnvelopeDigest(envelope);
    if (expectedDigest !== envelope.whole_envelope_digest) {
      throw new Error(`whole_envelope_digest mismatch: computed=${expectedDigest}, stored=${envelope.whole_envelope_digest}`);
    }
    result.checks.push('Bundle fingerprint recomputed and matches');

    // Signatures are the ONLY checks that need Ed25519 Web Crypto. Older engines (Safari < 17,
    // pre-2023 Firefox) lack it. Rather than bail out here — which would skip deterministic checks
    // like the artifact-hash binding and make valid evidence look "rejected" — we run EVERY
    // hash/structure check below and defer only the signature verdict, then return an honest
    // "inconclusive" status at the end. Tampering is still caught definitively either way.
    const sigCheckable = await ed25519Supported();

    const pubKey = sigCheckable ? hexToBytes(envelope.provenance.device_public_key) : null;
    const domains = envelope.manifest.signature_domains;

    // The provenance key is the device key CURRENT at seal time; a rotated
    // device's ledgers carry rows signed by earlier lineage keys, proven by
    // the envelope's own KeyRotation records. Lineage validation needs
    // Ed25519, so it rides the same sigCheckable deferral as every signature.
    const lineage = sigCheckable
      ? await envelopeKeyLineage(envelope.ledgers.sealed_events.entries, pubKey)
      : { keys: [], rowKey: [] };
    if (sigCheckable && lineage.keys.length > 1) {
      result.checks.push(`Device key rotation(s) followed (${lineage.keys.length - 1}) — lineage anchored at the provenance key`);
    }

    // Sealed events (start at checkpoint head if present, else genesis).
    const cp = envelope.ledgers.checkpoints.latest;
    const sealedStart = cp ? toBytes(cp.chain_head_hash) : new Uint8Array(32);
    const sealed = envelope.ledgers.sealed_events;
    const sealedHead = await verifyLinearChain(sealed.entries, sealedStart, domains.sealed_log_entry,
      { perEntry: lineage.keys, rowKey: lineage.rowKey }, 'sealed_events', sigCheckable);
    validateSummary('sealed_events', sealed.entries.length, sealed.count, sealed.head_hash, sealedHead);
    result.checks.push(`Sealed-event hash chain intact (${sealed.entries.length} ${sealed.entries.length === 1 ? 'entry' : 'entries'})`);
    if (sigCheckable) {
      result.checks.push(result.authorship === 'trusted'
        ? 'Device Ed25519 signatures valid on every sealed event (authorship confirmed against your trusted key)'
        : 'Device Ed25519 signatures valid on every sealed event, under the device key named in the envelope');
    }

    // Checkpoint signature — by whichever lineage key was current when it was written.
    // The cutoff-bound message first (src/log/mod.rs checkpoint_message), then the legacy
    // bare head for checkpoints written before the cutoff was bound to the signature.
    if (cp && sigCheckable) {
      const head = toBytes(cp.chain_head_hash);
      const sig = Uint8Array.from(cp.signatures.ed25519_signature);
      const bound = await sha256(concatBytes(utf8(CHECKPOINT_CUTOFF_TAG), head, le64(cp.cutoff_event_id)));
      const cutoffBound = await verifyEd25519AnyOf(lineage.keys, sig, await domainSeparatedHash(domains.checkpoint, bound));
      if (!cutoffBound && !(await verifyEd25519AnyOf(lineage.keys, sig, await domainSeparatedHash(domains.checkpoint, head)))) {
        throw chainFail('checkpoint signature verification failed', 'checkpoint', null, 'checkpoint_invalid');
      }
      result.checks.push('Checkpoint signature valid (chain continuity across pruning)');
      if (cutoffBound) result.checks.push('Checkpoint cutoff is bound by its signature');
    }

    // Break-glass receipts.
    const bg = envelope.ledgers.break_glass_receipts;
    const bgHead = await verifyLinearChain(bg.entries, new Uint8Array(32), domains.break_glass,
      { anyOf: lineage.keys }, 'break_glass_receipts', sigCheckable);
    validateSummary('break_glass_receipts', bg.entries.length, bg.count, bg.head_hash, bgHead);
    const grants = new Map();
    const redeemedNonces = new Set();
    const redeemedGrants = new Set();
    const redemptions = new Map();
    const unsealedRedemptions = new Set();
    const vetoedGrants = new Set();
    for (let i = 0; i < bg.entries.length; i++) {
      const e = bg.entries[i];
      const receipt = JSON.parse(e.payload_json);
      const approvals = JSON.parse(e.approvals_json);
      const commitment = bytesToHex(await approvalsCommitment(approvals));
      if (commitment !== bytesToHex(toBytes(receipt.approvals_commitment))) {
        throw chainFail('break-glass approvals commitment mismatch',
          'break_glass_receipts', i, 'approvals_commitment_mismatch');
      }
      const entryHex = bytesToHex(toBytes(e.entry_hash));
      const redeemed = receipt.outcome && receipt.outcome.TokenRedeemed;
      if (receipt.outcome === 'Granted' || (receipt.outcome && receipt.outcome.Granted !== undefined)) {
        result.break_glass_granted++;
        // Custody epoch (src/break_glass/core.rs BreakGlassReceipt::redemption_bucket):
        // a delayed grant's token redeems in the one bucket starting at its
        // not-before; every other grant's in its own bucket.
        const sched = receipt.custody_terms && receipt.custody_terms.schedule;
        const bucket = (sched && sched.profile === 'delayed')
          ? { start_epoch_s: sched.not_before_s, size_s: receipt.time_bucket.size_s }
          : receipt.time_bucket;
        grants.set(entryHex, {
          envelope: receipt.vault_envelope_id,
          ruleset: bytesToHex(toBytes(receipt.ruleset_hash)),
          request: bytesToHex(toBytes(receipt.request_hash)),
          policy: bytesToHex(toBytes(receipt.policy_commitment || new Array(32).fill(0))),
          bucket,
        });
      } else if (redeemed) {
        // Mirrors src/verify.rs RedemptionLedger: one signed row per spent
        // nonce, naming the Granted receipt it redeems and restating it.
        const nonce = bytesToHex(toBytes(redeemed.nonce));
        const grantHex = bytesToHex(toBytes(redeemed.receipt_entry_hash));
        const fail = (why) => chainFail(`break-glass token redemption invalid: ${why}`,
          'break_glass_receipts', i, 'token_redemption');
        if (redeemedNonces.has(nonce)) throw fail(`token nonce ${nonce} is redeemed twice`);
        redeemedNonces.add(nonce);
        const grant = grants.get(grantHex);
        if (!grant) throw fail(`redemption names receipt ${grantHex} but no earlier Granted receipt has that hash`);
        if (redeemedGrants.has(grantHex)) throw fail(`Granted receipt ${grantHex} is redeemed twice`);
        redeemedGrants.add(grantHex);
        if (grant.envelope !== receipt.vault_envelope_id
          || grant.ruleset !== bytesToHex(toBytes(receipt.ruleset_hash))
          || grant.request !== bytesToHex(toBytes(receipt.request_hash))) {
          throw fail('redemption row does not restate the Granted receipt it redeems');
        }
        if (grant.bucket.start_epoch_s !== receipt.time_bucket.start_epoch_s
          || grant.bucket.size_s !== receipt.time_bucket.size_s) {
          throw fail('redemption row is stamped outside the bucket its grant was issued in');
        }
        if (vetoedGrants.has(grantHex)) {
          throw fail(`Granted receipt ${grantHex} is redeemed after a trustee vetoed it — the unseal gate refuses a vetoed grant's token`); // V6
        }
        if (approvals.length > 0 || (receipt.trustees_used && receipt.trustees_used.length > 0)) {
          throw fail('redemption row carries approvals or names trustees');
        }
        redemptions.set(entryHex, {
          grant: grantHex,
          envelope: receipt.vault_envelope_id,
          ruleset: bytesToHex(toBytes(receipt.ruleset_hash)),
          request: bytesToHex(toBytes(receipt.request_hash)),
          bucket: receipt.time_bucket,
        });
        result.break_glass_redeemed++;
      } else if (receipt.outcome && receipt.outcome.Unsealed) {
        // Mirrors src/verify.rs RedemptionLedger U1–U5 (same strings).
        const u = receipt.outcome.Unsealed;
        const fail = (why) => chainFail('break-glass token redemption invalid: ' + why,
          'break_glass_receipts', i, 'token_redemption');
        const redHex = bytesToHex(toBytes(u.redemption_entry_hash));
        const red = redemptions.get(redHex);
        if (!red) throw fail(`unseal record names receipt ${redHex} but no earlier redemption row has that hash`);
        if (unsealedRedemptions.has(redHex)) throw fail(`redemption ${redHex} is recorded as unsealed twice — a token releases one cleartext`);
        unsealedRedemptions.add(redHex);
        if (red.envelope === 'export:events') throw fail('unseal record names the redemption of an export:events token');
        if (red.envelope !== receipt.vault_envelope_id
          || red.ruleset !== bytesToHex(toBytes(receipt.ruleset_hash))
          || red.request !== bytesToHex(toBytes(receipt.request_hash))) {
          throw fail('unseal record does not restate the envelope, ruleset and request hash of the redemption it records');
        }
        if (red.bucket.start_epoch_s !== receipt.time_bucket.start_epoch_s
          || red.bucket.size_s !== receipt.time_bucket.size_s) {
          throw fail("unseal record is stamped outside its redemption's bucket");
        }
        if (approvals.length > 0 || (receipt.trustees_used && receipt.trustees_used.length > 0)) {
          throw fail('unseal record carries approvals or names trustees');
        }
        result.break_glass_unsealed++;
      } else if (receipt.outcome && receipt.outcome.Vetoed) {
        // Mirrors src/verify.rs RedemptionLedger V1–V5 (same strings). The veto
        // signature itself (V7) needs the trustee policy, which an envelope does
        // not carry — like the quorum, it is checked by log_verify and receipts.
        const v = receipt.outcome.Vetoed;
        const fail = (why) => chainFail('break-glass token redemption invalid: ' + why,
          'break_glass_receipts', i, 'token_redemption');
        const grantHex = bytesToHex(toBytes(v.receipt_entry_hash));
        const grant = grants.get(grantHex);
        if (!grant) throw fail(`veto names receipt ${grantHex} but no earlier Granted receipt has that hash`);
        if (vetoedGrants.has(grantHex)) throw fail(`Granted receipt ${grantHex} is vetoed twice — the kernel records one veto per grant`);
        vetoedGrants.add(grantHex);
        if (grant.envelope !== receipt.vault_envelope_id
          || grant.ruleset !== bytesToHex(toBytes(receipt.ruleset_hash))
          || grant.request !== bytesToHex(toBytes(receipt.request_hash))
          || grant.policy !== bytesToHex(toBytes(receipt.policy_commitment || new Array(32).fill(0)))) {
          throw fail('veto row does not restate the envelope, ruleset, request hash and policy commitment of the Granted receipt it names');
        }
        if (approvals.length > 0 || (receipt.trustees_used && receipt.trustees_used.length > 0)) {
          throw fail('veto row carries approvals or names trustees as approving');
        }
        const wasRedeemed = redeemedGrants.has(grantHex);
        if (v.after_redemption !== wasRedeemed) {
          throw fail(`veto row says after_redemption=${v.after_redemption} but the chain ${wasRedeemed ? 'holds' : 'holds no'} a redemption of its grant before it`);
        }
        result.break_glass_vetoed++;
      } else {
        result.break_glass_denied++;
      }
    }
    // Trustee signatures and the quorum are not checked: the envelope carries no trustee policy.
    if (bg.entries.length > 0) {
      result.checks.push(`Break-glass receipt chain intact${sigCheckable ? ' and device-signed' : ''} (${bg.entries.length}); approvals match the sealed commitments`);
    }

    // Export receipts.
    const exp = envelope.ledgers.export_receipts;
    const expHead = await verifyLinearChain(exp.entries, new Uint8Array(32), domains.export_receipt,
      { anyOf: lineage.keys }, 'export_receipts', sigCheckable);
    validateSummary('export_receipts', exp.entries.length, exp.count, exp.head_hash, expHead);
    // Export authorizations (R0–R6), the same rule and strings as src/verify.rs
    // check_export_authorizations: the envelope carries both ledgers from genesis.
    {
      const parsed = [];
      for (let i = 0; i < exp.entries.length; i++) {
        let r;
        try { r = JSON.parse(exp.entries[i].payload_json); } catch (_) { continue; }
        parsed.push([i, r, exp.entries[i].payload_json]);
      }
      try {
        result.export_receipts_authorized = checkExportAuthorizations(grants, redeemedGrants, parsed);
      } catch (e) {
        throw chainFail('export receipt authorization invalid: ' + e.message, 'export_receipts', e.index, 'export_authorization');
      }
    }

    // Provenance must be consistent with the signed export receipt.
    if (bytesToHex(toBytes(envelope.provenance.ruleset_hash)) !== bytesToHex(toBytes(envelope.export_receipt_entry.receipt.ruleset_hash))) {
      throw new Error('provenance ruleset_hash does not match the signed export receipt ruleset_hash');
    }

    // Bind the human-readable artifact to the signed receipt: recompute its hash exactly as the
    // device did (serde-faithful bytes) and require it to equal the signed artifact_hash. Without
    // this, a tampered `artifact` would pass — the offline viewer must not bless doctored contents.
    const artifactHash = await sha256(utf8(serExportArtifact(envelope.artifact)));
    if (!bytesEqual(artifactHash, toBytes(envelope.export_receipt_entry.receipt.artifact_hash))) {
      throw new Error('export artifact hash mismatch');
    }
    result.checks.push('Human-readable artifact bound to the signed export hash');

    // Export-receipt entry: serialize the receipt in serde field order (NOT the input JSON's key
    // order) so a key-reordered-but-equivalent bundle still re-derives the signed entry_hash.
    const rEntry = envelope.export_receipt_entry;
    let computedEntryHash;
    try {
      computedEntryHash = await hashEntry(toBytes(rEntry.prev_hash), serExportReceipt(rEntry.receipt));
    } catch (_) {
      throw receiptMismatchError(rEntry.receipt);
    }
    if (!bytesEqual(computedEntryHash, toBytes(rEntry.entry_hash))) {
      throw receiptMismatchError(rEntry.receipt);
    }
    checkReceiptAuthorizationShape(rEntry.receipt);
    for (const line of receiptDisclosureLines(rEntry.receipt)) result.checks.push(line);
    if (sigCheckable) {
      // Strictly the provenance key, never any-of: this entry is created in
      // the SAME export call that stamps provenance, so accepting an earlier
      // lineage key here would let the holder of a RETIRED (possibly
      // compromised) key re-sign a forged artifact+receipt and recompute the
      // unsigned whole-envelope digest. Only the ledger walks accept
      // historical signers.
      const rMsg = await domainSeparatedHash(domains.export_receipt, toBytes(rEntry.entry_hash));
      const rSig = Uint8Array.from(rEntry.signatures.ed25519_signature);
      if (!(await verifyEd25519(pubKey, rSig, rMsg))) {
        throw new Error('export receipt signature does not verify under the provenance key (the key current at seal time)');
      }
      result.checks.push('Export receipt signature valid (provenance bound)');
    }
    // And that entry must BE the head of the presented export-receipts ledger:
    // the export that sealed this envelope appended its receipt last, so a
    // ledger whose verified head is a different row is a substituted ledger.
    // With the head signature pinned to the current key, chain linkage then
    // protects every interior row against a retired-key holder.
    if (!bytesEqual(expHead, toBytes(rEntry.entry_hash))) {
      throw new Error('export-receipts ledger head does not match the envelope\'s export receipt entry — the receipt ledger is not the one this export sealed');
    }

    // Warnings & status.
    if (result.authorship !== 'trusted') {
      result.warnings.push('device key taken from the envelope itself — authorship is self-attested; compare the key against one published by the device owner, or supply it to confirm');
    }
    // Same text as src/envelope.rs.
    if (result.break_glass_granted > 0) {
      result.warnings.push(`${result.break_glass_granted} break-glass grant(s) present: trustee approvals are not verified offline`);
    }
    if (envelope.provenance.pq_public_key) result.warnings.push('post-quantum signatures present but not verified in this offline viewer');
    else result.warnings.push('no post-quantum public key; PQ signatures not checked');
    // failure_count is derived from the artifact at assembly (artifact_hash is signature-bound;
    // gaps is not), so re-derive it rather than trust the declared value — matches src/envelope.rs.
    const derivedFailures = ((envelope.artifact && envelope.artifact.batches) || [])
      .reduce((n, b) => n + ((b.buckets || []).reduce((m, k) => m + ((k.failures || []).length), 0)), 0);
    const declaredFailures = envelope.gaps ? envelope.gaps.failure_count : undefined;
    if (declaredFailures !== derivedFailures) {
      throw new Error(`gaps.failure_count ${declaredFailures} does not match the ${derivedFailures} failure record(s) in the signed artifact`);
    }
    if (derivedFailures > 0) result.warnings.push(`${derivedFailures} failure record(s) present (explicit gaps)`);
    if (envelope.disclosure && envelope.disclosure.redactions && envelope.disclosure.redactions.length > 0) result.warnings.push('disclosure contains redactions');

    result.sealed_events = sealed.entries.length;
    result.export_receipts = exp.entries.length;

    // Every deterministic (hash / structure / artifact-binding) check above passed, so any tampering
    // would already have thrown. If the runtime couldn't run the Ed25519 checks, the verdict is
    // "inconclusive" — not a pass: contents are internally consistent and untampered, but device
    // authorship was not cryptographically confirmed here.
    if (!sigCheckable) {
      result.status = 'inconclusive';
      result.ok = false;
      result.inconclusive = true;
      result.warnings.unshift('signatures not checked: this browser lacks Ed25519 Web Crypto support');
      result.error = 'This browser cannot check Ed25519 signatures, so device authorship was not confirmed. ' +
        'The bundle was NOT rejected — its structure, hash chains, fingerprint, and the artifact-to-signed-hash ' +
        'binding all checked out, so any tampering would have been caught. To confirm the signatures too, reopen ' +
        'this page in a current Chrome, Edge, Firefox, or Safari 17+, or run the securaCV Rust verifier.';
      return result;
    }

    result.ok = true;
    result.status = result.warnings.length === 0 ? 'ok' : 'valid_with_warnings';
    return result;
  } catch (err) {
    result.ok = false;
    result.status = 'compromised';
    result.error = err.message || String(err);
    result.failure = err.failure || null;
    return result;
  }
}

// ---- export-bundle verification ------------------------------------------
// Mirrors the Rust `verify_export_bundle` (src/lib.rs) check-for-check and in
// the same order: receipt entry hash → signature → artifact binding. Pinned to
// the same fixture as the Rust side (tests/fixtures/export_bundle/).
//
// Trust caveat, mirrored from `export_verify`: the bundle carries its own
// device key, so without a caller-supplied trusted key the verdict means
// "internally consistent and signed by the key the bundle names" — authorship
// is self-attested, not confirmed against an external identity. Passing
// `opts.trustedDeviceKeyHex` upgrades the verdict to confirmed authorship
// (or fails it, if the keys differ).

function looksLikeExportBundle(obj) {
  return !!(obj && typeof obj === 'object' && obj.artifact && obj.receipt_entry && obj.device_public_key);
}

function looksLikeEnvelope(obj) {
  return !!(obj && typeof obj === 'object' && obj.envelope_format === ENVELOPE_FORMAT);
}

async function verifyExportBundle(bundle, opts = {}) {
  const result = {
    kind: 'export_bundle',
    ok: false, status: 'compromised', checks: [], warnings: [], error: null,
    events: 0, failures: 0, buckets: 0, batches: 0,
    authorship: 'bundle', device_public_key: null, artifact_hash: null, entry_hash: null,
  };
  try {
    if (!looksLikeExportBundle(bundle)) {
      throw new Error('not an export bundle: missing artifact / receipt_entry / device_public_key');
    }
    const pubKey = toBytes(bundle.device_public_key);
    if (pubKey.length !== 32) throw new Error('device_public_key must be 32 bytes');
    result.device_public_key = bytesToHex(pubKey);
    result.checks.push('Export bundle structure recognized');

    // Authorship: compare the bundle's key against a caller-supplied trusted
    // key BEFORE the signature check, so "verified" means verified under the
    // key the caller trusts — the same semantics as the Rust `export_verify`.
    const trusted = trustedKeyBytes(opts);
    if (trusted) {
      if (!bytesEqual(trusted, pubKey)) {
        throw new Error('device key mismatch: this bundle names a different device key than the one you supplied');
      }
      result.authorship = 'trusted';
      result.checks.push('Bundle device key matches the trusted key you supplied');
    }

    // 1. Entry hash: serialize the receipt in serde field order (NOT the input
    //    JSON's key order) so a key-reordered-but-equivalent bundle still
    //    re-derives the signed entry_hash.
    const rEntry = bundle.receipt_entry;
    let computedEntryHash;
    try {
      computedEntryHash = await hashEntry(toBytes(rEntry.prev_hash), serExportReceipt(rEntry.receipt));
    } catch (_) {
      throw receiptMismatchError(rEntry.receipt);
    }
    if (!bytesEqual(computedEntryHash, toBytes(rEntry.entry_hash))) {
      throw receiptMismatchError(rEntry.receipt);
    }
    result.entry_hash = bytesToHex(computedEntryHash);
    result.checks.push('Export receipt entry hash recomputed and matches');

    // 2. Signature (domain-separated) under the device key.
    const sigCheckable = await ed25519Supported();
    if (sigCheckable) {
      const msg = await domainSeparatedHash(V1_MANIFEST.signature_domains.export_receipt, toBytes(rEntry.entry_hash));
      const sig = Uint8Array.from(rEntry.signatures.ed25519_signature);
      if (!(await verifyEd25519(pubKey, sig, msg))) throw new Error('export receipt signature verification failed');
      result.checks.push(result.authorship === 'trusted'
        ? 'Export receipt signature valid (authorship confirmed against your trusted key)'
        : 'Export receipt signature valid under the device key named in the bundle');
    }

    // 3. Artifact binding: recompute the artifact hash exactly as the device
    //    did (serde-faithful bytes) and require it to equal the signed hash.
    const artifactHash = await sha256(utf8(serExportArtifact(bundle.artifact)));
    if (!bytesEqual(artifactHash, toBytes(rEntry.receipt.artifact_hash))) {
      throw new Error('export artifact hash mismatch');
    }
    result.artifact_hash = bytesToHex(artifactHash);
    result.checks.push('Human-readable artifact bound to the signed export hash');

    // Structural export-authorization rules (R0, R1, R6), as Rust's verify_export_bundle.
    checkReceiptAuthorizationShape(rEntry.receipt);
    for (const line of receiptDisclosureLines(rEntry.receipt)) result.checks.push(line);

    if (result.authorship !== 'trusted') {
      result.warnings.push('device key taken from the bundle itself — authorship is self-attested; compare the key against one published by the device owner, or supply it to confirm');
    }
    if (bundle.pq_public_key) result.warnings.push('post-quantum signatures present but not verified in this offline viewer');

    // Content stats (display only — the checks above are what prove them).
    for (const batch of bundle.artifact.batches || []) {
      result.batches++;
      for (const bucket of batch.buckets || []) {
        result.buckets++;
        result.events += (bucket.events || []).length;
        result.failures += (bucket.failures || []).length;
      }
    }
    if (result.failures > 0) result.warnings.push(`${result.failures} failure record(s) present (explicit gaps)`);

    // Same inconclusive semantics as the envelope path: deterministic checks
    // all passed but device authorship was not cryptographically confirmed.
    if (!sigCheckable) {
      result.status = 'inconclusive';
      result.ok = false;
      result.inconclusive = true;
      result.warnings.unshift('signatures not checked: this browser lacks Ed25519 Web Crypto support');
      result.error = 'This browser cannot check Ed25519 signatures, so device authorship was not confirmed. ' +
        'The bundle was NOT rejected — its receipt hash and the artifact-to-signed-hash binding both checked out, ' +
        'so any tampering would have been caught. To confirm the signature too, reopen this page in a current ' +
        'Chrome, Edge, Firefox, or Safari 17+, or run the securaCV Rust verifier (export_verify).';
      return result;
    }

    result.ok = true;
    result.status = result.warnings.length === 0 ? 'ok' : 'valid_with_warnings';
    return result;
  } catch (err) {
    result.ok = false;
    result.status = 'compromised';
    result.error = err.message || String(err);
    result.failure = err.failure || null;
    return result;
  }
}

const api = {
  verifyEnvelope,
  verifyExportBundle,
  looksLikeExportBundle,
  looksLikeEnvelope,
  ed25519Supported,
  computeWholeEnvelopeDigest,
  canonicalize,
  canonicalBytes,
  domainSeparatedHash,
  approvalsCommitment,
  bytesToHex,
  hexToBytes,
  V1_MANIFEST,
  ENVELOPE_FORMAT,
  ENVELOPE_VERSION,
  // Low-level primitives reused by the envelope *builder* (canary-vision bridge) so that
  // construction and verification share one implementation — the bytes a device signs are
  // produced by the exact code that later checks them. See canary-vision/device-api/lib/envelope-bridge.js.
  sha256,
  hashEntry,
  serExportEvent,
  serExportFailure,
  serExportArtifact,
  serExportReceipt,
  serOperatorContext,
  serExportContext,
  checkReceiptAuthorizationShape,
  checkRawAuthorizingReceipt,
  checkExportAuthorizations,
  unknownReceiptFields,
  displaySafe,
  serSealedEvent,
  serSealedFailure,
  utf8,
};

if (typeof module !== 'undefined' && module.exports) module.exports = api;
if (typeof globalThis !== 'undefined') globalThis.SecuraCVVerify = api;
