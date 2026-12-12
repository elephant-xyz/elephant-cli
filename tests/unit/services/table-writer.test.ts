import { describe, it, expect, afterEach, vi } from 'vitest';
import { promises as fsPromises } from 'fs';
import { randomBytes } from 'crypto';
import os from 'os';
import path from 'path';
import { TableWriter } from '../../../src/services/tables-export.service.js';

vi.mock('../../../src/utils/logger.js', () => ({
  logger: { info: vi.fn(), debug: vi.fn(), error: vi.fn(), warn: vi.fn() },
}));

const made: string[] = [];
afterEach(async () => {
  await Promise.all(
    made
      .splice(0)
      .map((dir) => fsPromises.rm(dir, { recursive: true, force: true }))
  );
});

describe('TableWriter', () => {
  it('keeps every part, footer included, at or under the cap when rows carry large strings', async () => {
    const dir = await fsPromises.mkdtemp(
      path.join(os.tmpdir(), 'table-writer-')
    );
    made.push(dir);
    const cap = 1 << 20;
    const writer = new TableWriter(
      dir,
      {
        name: 'source_document',
        columns: [
          { name: 'name', kind: 'STRING' },
          { name: 'content', kind: 'STRING' },
        ],
        source: 'test',
      },
      cap,
      []
    );
    // Small rows flushed a few at a time, the way the export drains a table
    // that holds little of the shared budget: thousands of row groups, each
    // adding its metadata and min/max statistics to the footer.
    const rows = 20000;
    for (let row = 0; row < rows; row++) {
      await writer.push([`page-${row}`, randomBytes(150).toString('base64')]);
      if (row % 4 === 3) {
        await writer.flush();
      }
    }
    await writer.seal();

    expect(writer.parts.length).toBeGreaterThan(1);
    expect(writer.rowCount).toBe(rows);
    for (const part of writer.parts) {
      expect(part.bytes).toBeLessThanOrEqual(cap);
    }
  });
});
