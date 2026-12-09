// Makes the release signing key (Ed25519), once.
//
//   node tools/update-key.mjs <where to write the private key>
//
// The public half goes into client/src-tauri/update-key.txt, which is
// compiled into the apps and committed. The private half is written to the
// file you name: put it in the repository's UPDATE_SIGNING_KEY secret, keep a
// copy somewhere safe and offline, and delete the file. Whoever holds it can
// publish updates that every installed copy will accept. If it is lost, apps
// already installed can never be updated again by this route.
import { generateKeyPairSync } from 'node:crypto';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const out = process.argv[2];
if (!out) {
  console.error('usage: node tools/update-key.mjs <private key file>');
  process.exit(2);
}
const publicFile = join(dirname(fileURLToPath(import.meta.url)), '..', 'client', 'src-tauri', 'update-key.txt');
if (existsSync(publicFile) && readFileSync(publicFile, 'utf8').trim() && process.argv[3] !== '--replace') {
  console.error('There is already a key in client/src-tauri/update-key.txt. Replacing it cuts off every app built with it.');
  console.error('Add --replace if that is really what you want.');
  process.exit(1);
}
if (existsSync(out)) {
  console.error(`${out} already exists; choose another file.`);
  process.exit(1);
}
const { publicKey, privateKey } = generateKeyPairSync('ed25519');
// The raw 32-byte public key is the end of its DER encoding.
const raw = publicKey.export({ type: 'spki', format: 'der' }).subarray(-32);
writeFileSync(publicFile, raw.toString('base64') + '\n');
writeFileSync(out, privateKey.export({ type: 'pkcs8', format: 'pem' }), { mode: 0o600 });
console.log(`Public key written to ${publicFile} (commit it).`);
console.log(`Private key written to ${out} (secret; see the top of this file).`);
