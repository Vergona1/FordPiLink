// Checks assets/web/seal.js. Run: node --test crates/carlink-apps/tests/web/
import assert from "node:assert/strict";
import { createHash, createHmac, createCipheriv, hkdfSync, randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const asset = new URL("../../assets/web/seal.js", import.meta.url);
vm.runInThisContext(readFileSync(asset, "utf8"));
const { parts, seal, proof, deviceKey } = globalThis.carlinkSeal;

const hex = (data) => Buffer.from(data).toString("hex");
const un = (text) => new Uint8Array(Buffer.from(text.replace(/[\s:]/g, ""), "hex"));
const ascii = (text) => new Uint8Array(Buffer.from(text));
const SUNSCREEN = "Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

test("SHA-256", () => {
  assert.equal(hex(parts.sha256(ascii("abc"))),
    "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
  for (let n = 0; n < 200; n++) {
    const data = new Uint8Array(randomBytes(n));
    assert.equal(hex(parts.sha256(data)), createHash("sha256").update(data).digest("hex"));
  }
});

test("HMAC-SHA-256, RFC 4231", () => {
  const cases = [
    [un("0b".repeat(20)), ascii("Hi There"),
      "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"],
    [ascii("Jefe"), ascii("what do ya want for nothing?"),
      "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"],
    [un("aa".repeat(20)), un("dd".repeat(50)),
      "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"],
    [un("aa".repeat(131)), ascii("Test Using Larger Than Block-Size Key - Hash Key First"),
      "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"],
  ];
  for (const [key, data, want] of cases) {
    assert.equal(hex(parts.hmac(key, data)), want);
    assert.equal(createHmac("sha256", key).update(data).digest("hex"), want);
  }
});

test("HKDF-SHA-256, RFC 5869 A.1 and A.3", () => {
  const ikm = un("0b".repeat(22));
  assert.equal(
    hex(parts.hkdf(ikm, un("000102030405060708090a0b0c"), un("f0f1f2f3f4f5f6f7f8f9"), 42)),
    "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865");
  assert.equal(hex(parts.hkdf(ikm, new Uint8Array(0), new Uint8Array(0), 42)),
    "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8");
});

test("ChaCha20, RFC 8439 2.4.2", () => {
  const key = Uint8Array.from({ length: 32 }, (_, i) => i);
  const out = parts.chacha20(key, 1, un("000000000000004a00000000"), ascii(SUNSCREEN));
  assert.equal(hex(out),
    "6e2e359a2568f98041ba0728dd0d6981e97e7aec1d4360c20a27afccfd9fae0bf91b65c5524733ab8f593dabcd62b3571639d624e65152ab8f530c359f0861d807ca0dbf500d6a6156a38e088a22b65e52bc514d16ccf806818ce91ab77937365af90bbf74a35be6b40b8eedf2785e42874d");
});

test("Poly1305, RFC 8439 2.5.2", () => {
  const key = un("85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b");
  assert.equal(hex(parts.poly1305(key, ascii("Cryptographic Forum Research Group"))),
    "a8061dc1305136c6c22b8baf0c0127a9");
});

test("ChaCha20-Poly1305, RFC 8439 2.8.2", () => {
  const key = Uint8Array.from({ length: 32 }, (_, i) => 0x80 + i);
  const box = parts.aeadSeal(key, un("070000004041424344454647"), un("50515253c0c1c2c3c4c5c6c7"), ascii(SUNSCREEN));
  assert.equal(hex(box),
    "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d63dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b3692ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc3ff4def08e4b7a9de576d26586cec64b61161ae10b594f09e26a7e902ecbd0600691");
});

test("agrees with OpenSSL for every length", () => {
  for (let n = 0; n < 300; n++) {
    const [key, nonce, aad, text] = [32, 12, n % 40, n].map((size) => new Uint8Array(randomBytes(size)));
    const c = createCipheriv("chacha20-poly1305", key, nonce, { authTagLength: 16 });
    c.setAAD(aad, { plaintextLength: text.length });
    const want = Buffer.concat([c.update(text), c.final(), c.getAuthTag()]);
    assert.equal(hex(parts.aeadSeal(key, nonce, aad, text)), hex(want));
    assert.equal(parts.encode(text), Buffer.from(text).toString("base64url"));
    assert.deepEqual(parts.decode(parts.encode(text)), text);
  }
});

test("the fixed vector shared with src/seal.rs", () => {
  const v = JSON.parse(readFileSync(new URL("vector.json", import.meta.url), "utf8"));
  assert.equal(proof(v.secret), v.proof);
  assert.equal(deviceKey(v.secret), v.key);
  // Independent of both implementations under test.
  const key = Buffer.from(hkdfSync("sha256", v.secret, "carlink-setup-v1", "device key", 32));
  assert.equal(key.toString("base64url"), v.key);
  const nonce = Uint8Array.from({ length: 12 }, (_, i) => i);
  assert.deepEqual(seal(v.key, v.purpose, v.device_id, v.envelope.counter, v.text, nonce), v.envelope);
});

test("a nonce is never repeated", () => {
  const key = deviceKey("s");
  assert.notEqual(seal(key, "p", "d", 1, "x").nonce, seal(key, "p", "d", 1, "x").nonce);
});
