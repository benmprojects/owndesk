// Writes a release's update.json and its signature (see client/src-tauri/src/update.rs).
//
//   node tools/sign-update.mjs <version> <out folder> <base url> <platform>=<file> [...]
//
// e.g. node tools/sign-update.mjs 0.2.0 dist https://github.com/o/r/releases/download/v0.2.0 \
//        windows-x64=dist/OwnDesk_0.2.0_x64.msi android-arm64=dist/OwnDesk_0.2.0.apk
//
// The private key (PEM, from tools/update-key.mjs) comes from the
// UPDATE_SIGNING_KEY environment variable. Release notes come from
// RELEASE_NOTES, if set.
import { createHash, createPrivateKey, createPublicKey, sign, verify } from 'node:crypto';
import { readFileSync, statSync, writeFileSync } from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const [version, outDir, baseUrl, ...pairs] = process.argv.slice(2);
if (!version || !outDir || !baseUrl || !pairs.length) {
  console.error('usage: node tools/sign-update.mjs <version> <out folder> <base url> <platform>=<file> [...]');
  process.exit(2);
}
const pem = process.env.UPDATE_SIGNING_KEY;
if (!pem || !pem.includes('PRIVATE KEY')) {
  console.error('UPDATE_SIGNING_KEY is not set (it should hold the private key made by tools/update-key.mjs).');
  process.exit(1);
}
const key = createPrivateKey(pem);

// Refuse to sign with a key the apps would not accept.
const expected = readFileSync(join(dirname(fileURLToPath(import.meta.url)), '..', 'client', 'src-tauri', 'update-key.txt'), 'utf8').trim();
const mine = createPublicKey(key).export({ type: 'spki', format: 'der' }).subarray(-32).toString('base64');
if (mine !== expected) {
  console.error('UPDATE_SIGNING_KEY does not match client/src-tauri/update-key.txt: the apps would refuse this release.');
  process.exit(1);
}

const files = {};
for (const pair of pairs) {
  const at = pair.indexOf('=');
  const platform = pair.slice(0, at), file = pair.slice(at + 1);
  files[platform] = {
    url: `${baseUrl}/${encodeURIComponent(basename(file))}`,
    sha256: createHash('sha256').update(readFileSync(file)).digest('hex'),
    size: statSync(file).size,
  };
}
const text = Buffer.from(JSON.stringify({ version, notes: process.env.RELEASE_NOTES || '', files }, null, 2) + '\n');
const signature = sign(null, text, key);
if (!verify(null, text, createPublicKey(key), signature)) throw new Error('the signature did not verify');
writeFileSync(join(outDir, 'update.json'), text);
writeFileSync(join(outDir, 'update.json.sig'), signature.toString('base64') + '\n');
console.log(`update.json for ${version}: ${Object.keys(files).join(', ')}`);
