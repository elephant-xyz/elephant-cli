import {
  createReadStream,
  createWriteStream,
  promises as fsPromises,
} from 'fs';
import path from 'path';
import { Readable } from 'stream';
import { pipeline } from 'stream/promises';
import { constants as zlib, zstdCompressSync } from 'zlib';
// @ipld/car is pinned to 5.4.4, the last release on multiformats 13 (what the rest of the tree uses).
import { CarWriter } from '@ipld/car';
import * as dagJSON from '@ipld/dag-json';
import { CID } from 'multiformats/cid';
import { sha256 } from 'multiformats/hashes/sha2';
import { importer } from 'ipfs-unixfs-importer';
import { ParquetWriter, fileWriter } from 'hyparquet-writer';
import { walkIndex } from './car-validator.service.js';
import { decodeDagJson } from './cid-calculator.service.js';
import { JSONSchema, SchemaCacheService } from './schema-cache.service.js';
import { schemaManifestUrl } from '../config/constants.js';
import { logger } from '../utils/logger.js';
import { BigSet, cidKey, LargeCarReader } from '../utils/large-car.js';
import { isPacked, unpackStrict } from '../utils/packed-data-group.js';

export interface ExportTablesOptions {
  /** County CAR written by `hash --output-car`. */
  input: string;
  /** Directory that receives `<table>/part-NNNNN.parquet` and `tables.car`. */
  output: string;
  /** Cap on the bytes of one part; default 1 GiB. */
  partSize?: number;
  /** Atlas county page (`counties/<STATE>/<county>.json`) to create or update with this export. */
  atlasPage?: string;
  /** Required with `atlasPage` when the page does not exist; must match it when it does. */
  county?: string;
  state?: string;
  fips?: string;
}

export interface ExportTablesResult {
  output: string;
  car: string;
  /** CID of the `CountyTables` block, the single root of `tables.car`. */
  root: string;
  countyRoot: string;
  partSizeBytes: number;
  /** Always `zstd`; recorded so a consumer sees it without opening a part. */
  codec: 'zstd';
  tables: Record<string, { rows: number; parts: number }>;
  parts: number;
  exportedAt: string;
  /** Set when `atlasPage` was written: the file and the group key registered in it. */
  atlas?: { page: string; group: string };
}

type Kind = 'STRING' | 'DOUBLE' | 'INT64' | 'BOOLEAN';
type Cell = string | number | bigint | boolean | null;
type Options = ConstructorParameters<typeof ParquetWriter>[0];
type Schema = Options['schema'];
type Meta = NonNullable<
  ConstructorParameters<typeof ParquetWriter>[0]['kvMetadata']
>;

interface Column {
  name: string;
  kind: Kind;
}

interface Table {
  name: string;
  columns: Column[];
  /** What defined the table: a class schema CID, `relationship <key>` or `the county index`. */
  source: string;
}

interface Part {
  cid: CID;
  rows: number;
  bytes: number;
}

/** Every page is Zstd level 3 through node:zlib. */
const ZSTD: Pick<Options, 'codec' | 'compressors'> = {
  codec: 'ZSTD',
  compressors: {
    ZSTD: (input) =>
      zstdCompressSync(input, {
        params: { [zlib.ZSTD_c_compressionLevel]: 3 },
      }),
  },
};

const KINDS: Record<string, Kind> = {
  number: 'DOUBLE',
  integer: 'INT64',
  boolean: 'BOOLEAN',
};
const EXTRAS = ['cid', 'property_cid', 'data_group_cid', 'request_identifier'];
const RELATIONSHIP: Column[] = [
  'relationship_cid',
  'from_cid',
  'to_cid',
  'property_cid',
  'data_group_cid',
].map((name) => ({ name, kind: 'STRING' }));

/** An Atlas county page: `groups` keys one archive per data group, snake_cased from the schema title. */
interface AtlasPage {
  county: string;
  state: string;
  fips: string;
  groups: Record<string, { cid: string; schema: string; tables: string }>;
}

/** `Property Improvement` -> `property_improvement`; empty when the schema has no title. */
function snake(schema: JSONSchema): string {
  const title = typeof schema.title === 'string' ? schema.title : '';
  return title.trim().replace(/\s+/g, '_').toLowerCase();
}

/**
 * The page at `file` checked against the county the options name, or the
 * options alone when there is no file yet. Every one of county, state and
 * fips must be known, and a given option must equal what the file records.
 */
async function atlasPage(
  options: ExportTablesOptions,
  file: string
): Promise<AtlasPage> {
  const text = await fsPromises.readFile(file, 'utf-8').catch(() => undefined);
  const found =
    text === undefined ? undefined : (JSON.parse(text) as Partial<AtlasPage>);
  const page = {
    county: options.county ?? found?.county,
    state: options.state ?? found?.state,
    fips: options.fips ?? found?.fips,
  };
  for (const [key, value] of Object.entries(page)) {
    const known = found?.[key as keyof typeof page];
    if (typeof value !== 'string') {
      throw new Error(`--${key} is required to create ${file}`);
    }
    if (found && known !== value) {
      throw new Error(
        `--${key} ${value} does not match ${key} ${JSON.stringify(known)} in ${file}`
      );
    }
  }
  if (!/^\d{5}$/.test(String(page.fips))) {
    throw new Error(`--fips must be five digits, got ${page.fips}`);
  }
  if (!/^[A-Z]{2}$/.test(String(page.state))) {
    throw new Error(`--state must be a two-letter code, got ${page.state}`);
  }
  return {
    ...found,
    ...(page as { county: string; state: string; fips: string }),
    groups: found?.groups ?? {},
  };
}

/** `groups[key]` set on the page, other groups kept, keys sorted, 2-space indent, trailing newline. */
async function writeAtlasPage(
  file: string,
  page: AtlasPage,
  key: string,
  group: AtlasPage['groups'][string]
): Promise<{ page: string; group: string }> {
  const groups = Object.fromEntries(
    Object.entries({ ...page.groups, [key]: group }).sort(([left], [right]) =>
      left.localeCompare(right)
    )
  );
  await fsPromises.mkdir(path.dirname(file), { recursive: true });
  await fsPromises.writeFile(
    file,
    `${JSON.stringify({ ...page, groups }, null, 2)}\n`
  );
  logger.info(`Atlas page written: ${file} group ${key}`);
  return { page: file, group: key };
}

/** Parquet kind of a class property: the first non-null JSON type; objects, arrays and untyped values are UTF8 JSON. */
function kind(property: JSONSchema | undefined): Kind {
  const type = ([] as unknown[])
    .concat(property?.type ?? [])
    .find((item) => item !== 'null');
  return KINDS[String(type)] ?? 'STRING';
}

function cell(value: unknown, column: Column, where: string): Cell {
  if (value === null || value === undefined) {
    return null;
  }
  const link = CID.asCID(value);
  if (column.kind === 'STRING') {
    return typeof value === 'string'
      ? value
      : link
        ? link.toString()
        : JSON.stringify(value);
  }
  if (column.kind === 'BOOLEAN' && typeof value === 'boolean') {
    return value;
  }
  if (column.kind === 'DOUBLE' && typeof value === 'number') {
    return value;
  }
  if (column.kind === 'INT64' && Number.isInteger(value)) {
    return BigInt(value as number);
  }
  throw new Error(
    `${where}: column ${column.name} expects ${column.kind}, got ${JSON.stringify(value)}`
  );
}

/** UnixFS file CID of `file` as kubo's `add --cid-version 1 --raw-leaves` computes it; blocks are hashed, not kept. */
async function fileCid(file: string): Promise<CID> {
  // ponytail: parts are re-read to hash; hash the writer's flushed chunks if a county export is measured disk-bound
  const sink = { put: async (cid: CID) => cid };
  const source = [{ content: createReadStream(file) }];
  for await (const entry of importer(source, sink, {
    cidVersion: 1,
    rawLeaves: true,
  })) {
    return entry.cid;
  }
  throw new Error(`Importer produced no CID for ${file}`);
}

/**
 * Footer bytes one column adds per row group: chunk metadata, offset index
 * and min/max statistics measure about 80 with hyparquet-writer; twice that
 * leaves room for wider statistics.
 */
const COLUMN_FOOTER = 160;

/**
 * Rows of one table, streamed into `part-NNNNN.parquet` files. Pending rows
 * become a row group on `flush()`; a part is sealed when the next row's
 * estimated bytes would push it past the cap, so the split depends only on
 * the rows and the same input always yields the same parts. The estimate
 * counts the footer: a table drained in many small row groups adds metadata
 * for each one, which otherwise lands after the last check and pushes the
 * part over the cap.
 */
export class TableWriter {
  private rows: Cell[][] = [];
  private pending = 0;
  /** Footer bytes of the open part's flushed row groups, plus the one the pending rows will add. */
  private footer = 0;
  private part?: {
    file: string;
    writer: ReturnType<typeof fileWriter>;
    parquet: ParquetWriter;
    rows: number;
  };
  readonly parts: Part[] = [];
  private readonly schema: Schema;

  constructor(
    private readonly dir: string,
    readonly table: Table,
    private readonly cap: number,
    private readonly meta: Meta
  ) {
    this.schema = [
      { name: 'root', num_children: table.columns.length },
      ...table.columns.map((column) =>
        column.kind === 'STRING'
          ? {
              name: column.name,
              type: 'BYTE_ARRAY' as const,
              converted_type: 'UTF8' as const,
              repetition_type: 'OPTIONAL' as const,
            }
          : {
              name: column.name,
              type: column.kind,
              repetition_type: 'OPTIONAL' as const,
            }
      ),
    ];
  }

  get rowCount(): number {
    return this.parts.reduce((sum, part) => sum + part.rows, 0);
  }

  async push(values: Cell[]): Promise<void> {
    // A string costs its UTF-8 bytes plus a 4-byte length prefix.
    const size = values.reduce<number>(
      (sum, value) =>
        sum + (typeof value === 'string' ? Buffer.byteLength(value) + 4 : 8),
      8
    );
    const group = this.rows.length === 0 ? this.groupFooter : 0;
    const held = (this.part?.writer.offset ?? 0) + this.footer + this.pending;
    if (held > 0 && held + group + size > this.cap) {
      await this.seal();
    }
    if (this.rows.length === 0) {
      this.footer += this.groupFooter;
    }
    this.rows.push(values);
    this.pending += size;
  }

  private get groupFooter(): number {
    return 64 + COLUMN_FOOTER * this.table.columns.length;
  }

  get held(): number {
    return this.pending;
  }

  async flush(): Promise<void> {
    if (this.rows.length === 0) {
      return;
    }
    const part = this.part ?? (await this.open());
    await part.parquet.write({
      columnData: this.table.columns.map((column, index) => ({
        name: column.name,
        data: this.rows.map((row) => row[index]),
        codec: ZSTD.codec,
      })),
      rowGroupSize: this.rows.length,
    });
    part.rows += this.rows.length;
    this.rows = [];
    this.pending = 0;
  }

  private async open() {
    const index = this.parts.length;
    const file = path.join(
      this.dir,
      this.table.name,
      `part-${String(index).padStart(5, '0')}.parquet`
    );
    await fsPromises.mkdir(path.dirname(file), { recursive: true });
    const writer = fileWriter(file);
    this.part = {
      file,
      writer,
      parquet: new ParquetWriter({
        ...ZSTD,
        writer,
        schema: this.schema,
        kvMetadata: [
          ...this.meta,
          { key: 'elephant.table', value: this.table.name },
          { key: 'elephant.part', value: String(index) },
        ],
      }),
      rows: 0,
    };
    return this.part;
  }

  async seal(): Promise<void> {
    await this.flush();
    const part = this.part;
    if (!part) {
      return;
    }
    this.part = undefined;
    this.footer = 0;
    await part.parquet.finish();
    const cid = await fileCid(part.file);
    const bytes = (await fsPromises.stat(part.file)).size;
    this.parts.push({ cid, rows: part.rows, bytes });
    logger.info(
      `Sealed ${path.relative(this.dir, part.file)} (${part.rows} rows, ${bytes} bytes, ${cid})`
    );
  }
}

/**
 * Walk a county CAR (root -> shards -> data-group roots -> relationships ->
 * entities; a packed root carries the last two inside itself) and write one
 * Parquet table per lexicon class, one per
 * relationship type, and `properties` from the index. The table of an entity
 * is the class its relationship schema names for that end (`from`/`to`
 * `cid` -> class schema `title`), never the file name. `tables.car` holds one
 * dag-json `CountyTables` block whose part links are UnixFS file CIDs, so a
 * kubo `add --cid-version 1 --raw-leaves` of a part returns the recorded CID.
 * Pages are Zstd level 3 through node:zlib.
 */
export async function exportTables(
  options: ExportTablesOptions,
  services: { schemaCacheService: SchemaCacheService }
): Promise<ExportTablesResult> {
  const cap = options.partSize ?? 1 << 30;
  await fsPromises.mkdir(options.output, { recursive: true });
  const reader = await LargeCarReader.fromFile(options.input);
  const run = async (): Promise<ExportTablesResult> => {
    const fail = (message: string): never => {
      throw new Error(message);
    };
    const index = await walkIndex(
      reader,
      async (check, row) => fail(`${check}: ${row.message} (${row.block})`),
      async (_check, link, from) =>
        (await reader.has(link)) ||
        fail(`link ${link} from ${from} is not in the car`)
    );
    if (!index) {
      return fail(`${options.input} has no usable county index`);
    }
    const countyRoot = index.root.toString();
    const meta: Meta = [
      { key: 'elephant.county_root', value: countyRoot },
      { key: 'elephant.manifest_url', value: schemaManifestUrl() },
      { key: 'elephant.part_size_bytes', value: String(cap) },
    ];

    const decode = (cid: CID, bytes?: Uint8Array): Record<string, unknown> => {
      const value =
        bytes && cid.code === dagJSON.code ? decodeDagJson(bytes) : undefined;
      if (!value || typeof value !== 'object') {
        return fail(`block ${cid} is not a dag-json object in the car`);
      }
      return value as Record<string, unknown>;
    };
    // `unpacked`: the blocks of a packed data-group root, which are in no other place.
    const block = async (cid: CID, unpacked?: Map<string, Uint8Array>) =>
      decode(
        cid,
        unpacked ? unpacked.get(cid.toString()) : (await reader.get(cid))?.bytes
      );

    // Schemas are resolved once per CID; the class chain comes from the schema, never from a name.
    const classes = new Map<string, Table>();
    const clazz = async (cid: string): Promise<Table> => {
      const known = classes.get(cid);
      if (known) {
        return known;
      }
      const schema = await services.schemaCacheService.get(cid);
      const name = snake(schema);
      if (!name) {
        return fail(`class schema ${cid} has no title`);
      }
      // A class whose fields live in oneOf/anyOf variants (address: an unnormalized form or a
      // structured form) has no top-level `properties`; take the union of its variants' fields,
      // or its table gets no data columns and every value is dropped from the export.
      const variants = [schema.oneOf, schema.anyOf].flatMap((list) =>
        Array.isArray(list) ? (list as JSONSchema[]) : []
      );
      const fields: Record<string, JSONSchema> = {
        ...(schema.properties ?? {}),
      };
      for (const variant of variants) {
        for (const [field, property] of Object.entries(
          variant?.properties ?? {}
        )) {
          fields[field] ??= property;
        }
      }
      const columns = Object.entries(fields).map(
        ([field, property]): Column => ({ name: field, kind: kind(property) })
      );
      for (const extra of EXTRAS) {
        if (!columns.some((column) => column.name === extra)) {
          columns.push({ name: extra, kind: 'STRING' });
        }
      }
      const table = { name, columns, source: cid };
      classes.set(cid, table);
      return table;
    };
    const chains = new Map<string, Map<string, { from: Table; to: Table }>>();
    const chain = async (cid: string) => {
      const known = chains.get(cid);
      if (known) {
        return known;
      }
      const schema = await services.schemaCacheService.get(cid);
      const ends = new Map<string, { from: Table; to: Table }>();
      for (const [key, reference] of Object.entries(
        schema.properties?.relationships?.properties ?? {}
      )) {
        // A single link keeps `cid` on the property; an array of links keeps it on `items`.
        const pointer =
          reference.cid ?? (reference.items as JSONSchema | undefined)?.cid;
        const relationship =
          typeof pointer === 'string'
            ? await services.schemaCacheService.get(pointer)
            : undefined;
        const from = relationship?.properties?.from?.cid;
        const to = relationship?.properties?.to?.cid;
        if (typeof from !== 'string' || typeof to !== 'string') {
          return fail(
            `relationship ${key} of data group ${cid} does not name from/to class schemas`
          );
        }
        ends.set(key, { from: await clazz(from), to: await clazz(to) });
      }
      chains.set(cid, ends);
      return ends;
    };

    // ponytail: one writer per table, parts split by size; add parallel writers if a county export is measured too slow
    const writers = new Map<string, TableWriter>();
    // Keyed by name; a second definition with other columns (two class schemas
    // with one title, or a class named like a relationship key or `properties`)
    // fails before any misaligned row is written.
    const signature = (table: Table) =>
      table.columns.map((column) => `${column.name}:${column.kind}`).join(',');
    const writer = (table: Table): TableWriter => {
      const known = writers.get(table.name);
      if (known && signature(known.table) !== signature(table)) {
        return fail(
          `table ${table.name} has two schemas in this car: ${known.table.source} and ${table.source}`
        );
      }
      if (known) {
        return known;
      }
      const made = new TableWriter(options.output, table, cap, meta);
      writers.set(table.name, made);
      return made;
    };
    // Row groups are cut by total pending bytes across tables so memory stays bounded whatever the table count.
    const budget = 64 << 20;
    const drain = async () => {
      const held = [...writers.values()].reduce(
        (sum, item) => sum + item.held,
        0
      );
      if (held < budget) {
        return;
      }
      for (const item of writers.values()) {
        await item.flush();
      }
    };

    const groups = [
      ...new Set(
        index.entries.flatMap((entry) =>
          entry.groups.map((group) => group.schema)
        )
      ),
    ];
    // The Atlas group is settled before any row is written, so a bad page or
    // an archive with two data groups fails without an hour of export first.
    const file = options.atlasPage;
    const page = file ? await atlasPage(options, file) : undefined;
    const labelled = page
      ? await Promise.all(
          groups.map(async (cid) => ({
            cid,
            label: snake(await services.schemaCacheService.get(cid)),
          }))
        )
      : [];
    const rest = labelled.filter((item) => item.label !== 'seed');
    if (page && rest.length !== 1) {
      return fail(
        `archive carries ${rest.length} data groups; Atlas registers one group per archive`
      );
    }
    const properties = writer({
      name: 'properties',
      columns: ['property_cid', ...groups].map((name) => ({
        name,
        kind: 'STRING',
      })),
      source: 'the county index',
    });
    // ponytail: entity and relationship CIDs seen, so a block shared by several groups lands in one row; spill to disk if a county export is measured too big
    const seen = new BigSet();
    const entity = async (
      table: Table,
      cid: CID,
      property: string,
      group: string,
      unpacked?: Map<string, Uint8Array>
    ) => {
      const key = cid.toString();
      if (seen.has(cidKey(cid))) {
        return;
      }
      seen.add(cidKey(cid));
      const value = await block(cid, unpacked);
      const extras: Record<string, unknown> = {
        cid: key,
        property_cid: property,
        data_group_cid: group,
        request_identifier: value.request_identifier,
      };
      await writer(table).push(
        table.columns.map((column) =>
          cell(
            column.name in extras ? extras[column.name] : value[column.name],
            column,
            `${table.name} ${key}`
          )
        )
      );
    };

    logger.info(
      `Exporting ${index.entries.length} properties from ${options.input}`
    );
    for (const entry of index.entries) {
      const property = entry.property.toString();
      await properties.push([
        property,
        ...groups.map(
          (schema) =>
            entry.groups
              .find((group) => group.schema === schema)
              ?.data.toString() ?? null
        ),
      ]);
      for (const group of entry.groups) {
        // A packed root is read as its linked form, so both layouts give the same rows.
        const bytes = (await reader.get(group.data))?.bytes;
        const found = decode(group.data, bytes);
        const packed = isPacked(found)
          ? await unpackStrict(
              JSON.parse(new TextDecoder().decode(bytes))
            ).catch((error: unknown) =>
              fail(
                `packed data group ${group.data} cannot be read: ${error instanceof Error ? error.message : String(error)}`
              )
            )
          : undefined;
        const root = packed
          ? await block(CID.parse(packed.cid), packed.blocks)
          : found;
        const ends = await chain(group.schema);
        const relationships =
          root.relationships && typeof root.relationships === 'object'
            ? (root.relationships as Record<string, unknown>)
            : {};
        for (const [key, value] of Object.entries(relationships)) {
          const pair = ends.get(key);
          if (!pair) {
            return fail(
              `relationship ${key} in ${group.data} is not in data group schema ${group.schema}`
            );
          }
          for (const item of ([] as unknown[]).concat(value)) {
            const link = CID.asCID(item);
            if (!link || seen.has(link.toString())) {
              continue;
            }
            seen.add(link.toString());
            const relationship = await block(link, packed?.blocks);
            const from = CID.asCID(relationship.from);
            const to = CID.asCID(relationship.to);
            if (!from || !to) {
              return fail(`relationship ${link} does not link from and to`);
            }
            await writer({
              name: key,
              columns: RELATIONSHIP,
              source: `relationship ${key}`,
            }).push([
              link.toString(),
              from.toString(),
              to.toString(),
              property,
              group.schema,
            ]);
            await entity(
              pair.from,
              from,
              property,
              group.schema,
              packed?.blocks
            );
            await entity(pair.to, to, property, group.schema, packed?.blocks);
          }
        }
      }
      await drain();
    }

    const tables: Record<string, { rows: number; parts: Part[] }> = {};
    for (const item of writers.values()) {
      await item.seal();
      tables[item.table.name] = { rows: item.rowCount, parts: item.parts };
    }
    const bytes = dagJSON.encode({
      label: 'CountyTables',
      version: 1,
      county_root: index.root,
      part_size_bytes: cap,
      codec: 'zstd',
      tables,
    });
    const root = CID.create(1, dagJSON.code, await sha256.digest(bytes));
    const car = path.join(options.output, 'tables.car');
    const channel = CarWriter.create([root]);
    const drained = pipeline(
      Readable.from(channel.out),
      createWriteStream(car)
    );
    await channel.writer.put({ cid: root, bytes });
    await channel.writer.close();
    await drained;
    const atlas =
      file && page
        ? await writeAtlasPage(file, page, rest[0].label, {
            cid: countyRoot,
            schema: rest[0].cid,
            tables: root.toString(),
          })
        : undefined;
    return {
      output: options.output,
      car,
      root: root.toString(),
      countyRoot,
      partSizeBytes: cap,
      codec: 'zstd',
      tables: Object.fromEntries(
        Object.entries(tables).map(([name, table]) => [
          name,
          { rows: table.rows, parts: table.parts.length },
        ])
      ),
      parts: Object.values(tables).reduce(
        (sum, table) => sum + table.parts.length,
        0
      ),
      exportedAt: new Date().toISOString(),
      ...(atlas ? { atlas } : {}),
    };
  };
  try {
    return await run();
  } finally {
    await reader.close();
  }
}
