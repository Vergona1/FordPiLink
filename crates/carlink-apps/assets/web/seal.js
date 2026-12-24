// Seals what the setup page sends (the other side is src/seal.rs).
//
// WebCrypto does not exist on a plain-HTTP page, so the few primitives needed
// are here: SHA-256 (FIPS 180-4), HMAC (RFC 2104), HKDF (RFC 5869) and
// ChaCha20-Poly1305 (RFC 8439). tests/web/seal.test.mjs checks them against
// the vectors of those documents and against the Rust side.
(() => {
  "use strict";

  const LABEL = "carlink-setup-v1";
  const ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

  const bytes = (text) => new TextEncoder().encode(text);

  function concat(...parts) {
    const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let at = 0;
    for (const p of parts) { out.set(p, at); at += p.length; }
    return out;
  }

  // Unpadded base64url.
  function encode(data) {
    let out = "";
    for (let i = 0; i < data.length; i += 3) {
      const left = data.length - i;
      const n = (data[i] << 16) | ((data[i + 1] || 0) << 8) | (data[i + 2] || 0);
      out += ALPHABET[n >> 18] + ALPHABET[(n >> 12) & 63];
      if (left > 1) out += ALPHABET[(n >> 6) & 63];
      if (left > 2) out += ALPHABET[n & 63];
    }
    return out;
  }

  function decode(text) {
    const out = [];
    let bits = 0;
    let held = 0;
    for (const c of text) {
      const value = ALPHABET.indexOf(c);
      if (value < 0) throw new Error("not base64url");
      bits = ((bits << 6) | value) & 0xffff;
      held += 6;
      if (held >= 8) { held -= 8; out.push((bits >> held) & 255); }
    }
    return new Uint8Array(out);
  }

  // The SHA-256 constants are the first 32 bits of the fractional parts of the
  // square and cube roots of the first primes.
  const K = [];
  const H0 = [];
  for (let n = 2; K.length < 64; n++) {
    let prime = true;
    for (let d = 2; d * d <= n; d++) if (n % d === 0) { prime = false; break; }
    if (!prime) continue;
    const fraction = (x) => ((x - Math.floor(x)) * 0x100000000) >>> 0;
    if (H0.length < 8) H0.push(fraction(Math.sqrt(n)));
    K.push(fraction(Math.cbrt(n)));
  }

  function sha256(data) {
    const length = data.length;
    const padded = new Uint8Array(((length + 72) >> 6) << 6);
    padded.set(data);
    padded[length] = 0x80;
    const view = new DataView(padded.buffer);
    view.setUint32(padded.length - 8, Math.floor(length / 0x20000000));
    view.setUint32(padded.length - 4, (length << 3) >>> 0);
    const h = H0.slice();
    const w = new Uint32Array(64);
    const rotr = (x, n) => (x >>> n) | (x << (32 - n));
    for (let at = 0; at < padded.length; at += 64) {
      for (let i = 0; i < 16; i++) w[i] = view.getUint32(at + i * 4);
      for (let i = 16; i < 64; i++) {
        const s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >>> 3);
        const s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >>> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
      }
      let [a, b, c, d, e, f, g, last] = h;
      for (let i = 0; i < 64; i++) {
        const s1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
        const t1 = (last + s1 + ((e & f) ^ (~e & g)) + K[i] + w[i]) | 0;
        const s0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
        const t2 = (s0 + ((a & b) ^ (a & c) ^ (b & c))) | 0;
        last = g; g = f; f = e; e = (d + t1) | 0;
        d = c; c = b; b = a; a = (t1 + t2) | 0;
      }
      [a, b, c, d, e, f, g, last].forEach((x, i) => { h[i] = (h[i] + x) >>> 0; });
    }
    const out = new DataView(new ArrayBuffer(32));
    h.forEach((x, i) => out.setUint32(i * 4, x));
    return new Uint8Array(out.buffer);
  }

  function hmac(key, data) {
    const block = new Uint8Array(64);
    block.set(key.length > 64 ? sha256(key) : key);
    const inner = sha256(concat(block.map((b) => b ^ 0x36), data));
    return sha256(concat(block.map((b) => b ^ 0x5c), inner));
  }

  function hkdf(ikm, salt, info, length) {
    const prk = hmac(salt, ikm);
    let block = new Uint8Array(0);
    let out = block;
    for (let i = 1; out.length < length; i++) {
      block = hmac(prk, concat(block, info, new Uint8Array([i])));
      out = concat(out, block);
    }
    return out.slice(0, length);
  }

  function chachaBlock(key, counter, nonce) {
    const k = new DataView(key.buffer, key.byteOffset, 32);
    const n = new DataView(nonce.buffer, nonce.byteOffset, 12);
    const start = new Uint32Array(16);
    start.set([0x61707865, 0x3320646e, 0x79622d32, 0x6b206574]);
    for (let i = 0; i < 8; i++) start[4 + i] = k.getUint32(i * 4, true);
    start[12] = counter;
    for (let i = 0; i < 3; i++) start[13 + i] = n.getUint32(i * 4, true);
    const s = start.slice();
    const rotl = (x, by) => (x << by) | (x >>> (32 - by));
    const quarter = (a, b, c, d) => {
      s[a] += s[b]; s[d] = rotl(s[d] ^ s[a], 16);
      s[c] += s[d]; s[b] = rotl(s[b] ^ s[c], 12);
      s[a] += s[b]; s[d] = rotl(s[d] ^ s[a], 8);
      s[c] += s[d]; s[b] = rotl(s[b] ^ s[c], 7);
    };
    for (let round = 0; round < 10; round++) {
      quarter(0, 4, 8, 12); quarter(1, 5, 9, 13); quarter(2, 6, 10, 14); quarter(3, 7, 11, 15);
      quarter(0, 5, 10, 15); quarter(1, 6, 11, 12); quarter(2, 7, 8, 13); quarter(3, 4, 9, 14);
    }
    const out = new DataView(new ArrayBuffer(64));
    for (let i = 0; i < 16; i++) out.setUint32(i * 4, s[i] + start[i], true);
    return new Uint8Array(out.buffer);
  }

  function chacha20(key, counter, nonce, data) {
    const out = new Uint8Array(data.length);
    for (let at = 0; at < data.length; at += 64) {
      const pad = chachaBlock(key, counter + at / 64, nonce);
      for (let i = at; i < Math.min(at + 64, data.length); i++) out[i] = data[i] ^ pad[i - at];
    }
    return out;
  }

  const little = (data) => data.reduceRight((n, b) => (n << 8n) | BigInt(b), 0n);

  function littleBytes(value, length) {
    const out = new Uint8Array(length);
    for (let i = 0; i < length; i++) { out[i] = Number(value & 255n); value >>= 8n; }
    return out;
  }

  function poly1305(key, data) {
    const p = (1n << 130n) - 5n;
    const r = little(key.slice(0, 16)) & 0x0ffffffc0ffffffc0ffffffc0fffffffn;
    let sum = 0n;
    for (let at = 0; at < data.length; at += 16) {
      const block = data.slice(at, at + 16);
      sum = ((sum + little(block) + (1n << BigInt(8 * block.length))) * r) % p;
    }
    return littleBytes(sum + little(key.slice(16, 32)), 16);
  }

  // ChaCha20-Poly1305: ciphertext, then the 16-byte tag.
  function aeadSeal(key, nonce, aad, text) {
    const box = chacha20(key, 1, nonce, text);
    const pad = (data) => new Uint8Array((16 - (data.length % 16)) % 16);
    const tag = poly1305(
      chachaBlock(key, 0, nonce).slice(0, 32),
      concat(aad, pad(aad), box, pad(box),
        littleBytes(BigInt(aad.length), 8), littleBytes(BigInt(box.length), 8)),
    );
    return concat(box, tag);
  }

  const derive = (secret, info) => encode(hkdf(bytes(secret), bytes(LABEL), bytes(info), 32));

  globalThis.carlinkSeal = {
    // Shows the car that this page read the QR code.
    proof: (secret) => derive(secret, "pair"),
    // The key of this browser, base64url.
    deviceKey: (secret) => derive(secret, "device key"),
    // One sealed message, as the API takes it.
    seal(key, purpose, deviceId, counter, text, nonce) {
      const n = nonce || crypto.getRandomValues(new Uint8Array(12));
      const aad = bytes(LABEL + "|" + purpose + "|" + deviceId + "|" + counter);
      return { counter, nonce: encode(n), box: encode(aeadSeal(decode(key), n, aad, bytes(text))) };
    },
    // For the tests.
    parts: { encode, decode, sha256, hmac, hkdf, chacha20, poly1305, aeadSeal },
  };
})();
