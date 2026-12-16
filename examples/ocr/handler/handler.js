// Read a scanned mortgage with OCR and pull the parcel number out of its text.
//
// `readCaptureBytes(name)` gives the capture's bytes as they are on disk; `ocr(bytes)` gives the
// text of a PDF or an image, one string per page, in page order.
const PATTERNS = [
  // `PARCEL NO. 167445-1805`, `Parcel Identification Number: 012345-0000`
  /Parcel\s+(?:Identification\s+Number|ID|No\.?|Number)\s*[:#.]?\s*([0-9][0-9-]*[0-9])/i,
  // Duval's page 1: `Real Property tax identification number is 1674451805.`
  /tax\s+identification\s+number(?:\s+is)?\s*[:#]?\s*([0-9][0-9-]*[0-9])/i,
];

export async function handler({ readCaptureBytes, ocr, writeJson, logger }) {
  const pages = ocr(readCaptureBytes('document'));
  pages.forEach((text, at) => logger.info(`--- page ${at + 1} of ${pages.length} ---\n${text}`));
  const text = pages.join('\n');
  const found = PATTERNS.map((pattern) => text.match(pattern)).find(Boolean);
  if (!found) throw new Error('No parcel number in the OCR text');
  await writeJson('parcel', { parcel_identifier: found[1] });
}
