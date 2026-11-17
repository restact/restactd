// VALIDATE's answer, parsed with no dependency on the transpiled components.

export const ENVELOPE_VERSION = 2;

/** Parses VALIDATE's answer: version, sha256, the import list, the function list, artifact. */
export function parseEnvelope(b) {
  if (b[0] !== ENVELOPE_VERSION) throw new Error(`envelope version ${b[0]}, expected ${ENVELOPE_VERSION}`);
  const dv = new DataView(b.buffer, b.byteOffset, b.byteLength);
  let at = 1 + 32;
  for (let list = 0; list < 2; list++) {
    const n = dv.getUint32(at, true);
    at += 4;
    for (let i = 0; i < n; i++) at += 2 + dv.getUint16(at, true);
  }
  return { sha256: b.subarray(1, 33), artifact: b.subarray(at) };
}
