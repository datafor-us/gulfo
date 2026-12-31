import type { About, Attribution, DimInfo, LevelStorage, LogEntry, Scalar, State, Storage } from '@gulfo/client';
import { cn } from 'cn';
import { XIcon } from 'lucide-react';
import { useEffect, useState, type ReactNode } from 'react';

import { replaceable } from '@/components/custom';
import { Code } from '@/components/copy';
import { Button } from '@/components/ui/button';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs';
import type { Opened } from '@/lib/explorer';
import { brief, bytes, count, readable, titled } from '@/lib/labels';
import { useFeature, useLoaded, usePane, useView } from '@/lib/use';

/** What the file holds, for those who want to know the data or the format. */
export function DefaultDetails({ close }: { close(): void }) {
  const opened = useView((v) => v.opened)!;
  const { state, grid } = usePane();
  const requests = useFeature('requests');
  const read = state?.read;
  const about = useLoaded(async (signal) => (read ? opened.source.about(read.dataset, read.array, signal) : undefined), [opened, read?.dataset, read?.array]);
  const [tab, setTab] = useState('about');
  const a = about.value;
  return (
    <aside aria-label="Details" className="flex min-h-0 flex-col border-l bg-background max-xl:absolute max-xl:inset-y-0 max-xl:right-0 max-xl:z-30 max-xl:w-full max-xl:shadow-lg sm:max-xl:w-104 xl:w-104 xl:shrink-0">
      <div className="flex items-center justify-between pt-2 pr-2 pl-4">
        <h2 className="text-sm font-semibold">Details</h2>
        <Button variant="ghost" size="icon-sm" aria-label="Close details" onClick={close}>
          <XIcon />
        </Button>
      </div>
      <Tabs value={tab} onValueChange={(v) => setTab(v as string)} className="min-h-0 flex-1 gap-0">
        <div className="border-b px-3 pb-2">
          <TabsList className="w-full">
            <TabsTrigger value="about">About</TabsTrigger>
            <TabsTrigger value="structure">Structure</TabsTrigger>
            <TabsTrigger value="grid">Grid</TabsTrigger>
            <TabsTrigger value="storage">Storage</TabsTrigger>
            <TabsTrigger value="json">JSON</TabsTrigger>
            {requests && <TabsTrigger value="log">Requests</TabsTrigger>}
          </TabsList>
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto p-4 text-sm">
          {about.error && <p className="text-destructive">{about.error}</p>}
          <TabsContent value="about">{a && <AboutTab opened={opened} about={a} credits={state?.array?.attribution} />}</TabsContent>
          <TabsContent value="structure">{a && <StructureTab about={a} />}</TabsContent>
          <TabsContent value="grid">{a && grid && <GridTab about={a} detail={grid} />}</TabsContent>
          <TabsContent value="storage">{read && <StorageTab opened={opened} state={state} />}</TabsContent>
          <TabsContent value="json">{a && <JsonTab opened={opened} state={state!} about={a} />}</TabsContent>
          {requests && (
            <TabsContent value="log">
              <LogTab opened={opened} />
            </TabsContent>
          )}
        </div>
      </Tabs>
    </aside>
  );
}

export const Details = replaceable('Details', DefaultDetails);

function Part({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="mb-6 last:mb-0">
      <h3 className="mb-2 font-medium">{title}</h3>
      {children}
    </section>
  );
}

function Facts({ rows }: { rows: [string, ReactNode][] }) {
  const given = rows.filter(([, v]) => v !== undefined && v !== null && v !== false && v !== '');
  return (
    <dl className="grid grid-cols-[minmax(6rem,auto)_1fr] gap-x-4 gap-y-1.5">
      {given.map(([k, v]) => (
        <div key={k} className="contents">
          <dt className="text-muted-foreground">{k}</dt>
          <dd className="min-w-0 break-words tabular-nums">{v}</dd>
        </div>
      ))}
    </dl>
  );
}

const LINK = /(https?:\/\/[^\s<>"')\]]*[^\s<>"')\].,;:])/;

/** An attribute's value; web addresses in it are links. */
function Value({ v }: { v: unknown }) {
  if (typeof v === 'string') {
    return v.split(LINK).map((t, i) =>
      i % 2 ? (
        <a key={i} href={t} target="_blank" rel="noreferrer" className="underline underline-offset-2">
          {t}
        </a>
      ) : (
        t
      ),
    );
  }
  if (typeof v !== 'object' || v === null) return String(v);
  if (Array.isArray(v) && v.every((x) => typeof x !== 'object')) return v.join(', ');
  const text = JSON.stringify(v);
  if (text.length < 80) return <code className="text-xs">{text}</code>;
  return (
    <details>
      <summary className="cursor-pointer text-muted-foreground">Show</summary>
      <pre className="mt-1 overflow-x-auto rounded-md bg-muted p-2 text-xs">{JSON.stringify(v, null, 2)}</pre>
    </details>
  );
}

const attrs = (a: Record<string, unknown> | undefined, but: string[] = []): [string, ReactNode][] =>
  Object.entries(a ?? {})
    .filter(([k]) => !but.includes(k))
    .map(([k, v]) => [k, <Value v={v} />]);

const KINDS: Record<string, string> = { file: 'File', collection: 'Collection of files', analysis: 'Analysis, computed when it is read', library: 'Library', server: 'Gulfo server' };

const Credits = ({ of }: { of: Attribution[] }) =>
  of.map(({ text, url }, i) => (
    <div key={i}>
      {url ? (
        <a href={url} target="_blank" rel="noreferrer" className="underline underline-offset-2">
          {text}
        </a>
      ) : (
        text
      )}
    </div>
  ));

function AboutTab({ opened, about: { dataset, array }, credits = [] }: { opened: Opened; about: About; credits?: Attribution[] }) {
  const { info } = opened.source;
  const text = dataset.description ?? (dataset.attrs.description as string | undefined);
  return (
    <>
      <Part title={dataset.title}>
        {text && <p className="mb-3 whitespace-pre-line">{text}</p>}
        <Facts
          rows={[
            ['Kind', KINDS[dataset.kind] ?? dataset.kind],
            ['Location', opened.url ? <Value v={dataset.location} /> : dataset.location.replace('http://local.invalid/', '')],
            ['Files', dataset.members && count(dataset.members.length)],
            ...attrs(dataset.params).map(([k, v]): [string, ReactNode] => [titled(k), v]),
            ['Attribution', credits.length > 0 && <Credits of={credits} />],
            ...attrs(dataset.attrs, ['description', 'title', 'attribution']),
          ]}
        />
      </Part>
      <Part title={array.title}>
        <Facts rows={attrs(array.attrs, ['attribution'])} />
        {!Object.keys(array.attrs).length && <p className="text-muted-foreground">It has no attributes.</p>}
      </Part>
      <Part title="Source">
        {info.description && <p className="mb-3 whitespace-pre-line">{info.description}</p>}
        <Facts
          rows={[
            ['Title', info.title],
            ['Kind', KINDS[info.kind] ?? info.kind],
            ['Address', opened.url && <Value v={opened.url} />],
            ['Read by', info.served ? 'The Gulfo server, which sends the parts that are needed' : opened.url ? 'This page, straight from the files' : 'This page, from your computer'],
          ]}
        />
      </Part>
    </>
  );
}

const DIMS = { entry: 'The rows of the catalog', axis: 'An axis of the array', spatial: 'Of the grid' };

const text = (v: Scalar | undefined) => (typeof v === 'string' ? readable([v])[0]! : String(v));

function StructureTab({ about: { dataset, array, dims, catalog } }: { about: About }) {
  return (
    <>
      <Part title="Array">
        <Facts
          rows={[
            ['Name', <code>{array.name}</code>],
            ['Type', <code>{array.dtype}</code>],
            ['Missing', array.fill_value === null ? 'No fill value' : <code>{String(array.fill_value)}</code>],
            ['Shape', array.shape.length ? array.shape.map(count).join(' × ') : undefined],
            ['Overviews', array.levels > 1 ? `${array.levels - 1}${array.overview ? `, by ${array.overview}` : ''}` : 'None'],
            ['Entries', count(catalog.rows)],
            ['Coverage', array.coverage === null ? undefined : `${(array.coverage * 100).toFixed(array.coverage < 1 && array.coverage > 0.995 ? 2 : 0)}% of the entries have data`],
            ['Other arrays', dataset.arrays.length > 1 ? dataset.arrays.filter((n) => n !== array.name).join(', ') : undefined],
          ]}
        />
      </Part>
      <Part title="Dimensions">
        <ul className="flex flex-col gap-3">
          {dims.map((d) => (
            <Dim key={d.name} d={d} />
          ))}
        </ul>
      </Part>
      {catalog.columns.length > 0 && (
        <Part title="Catalog">
          <p className="mb-2 text-muted-foreground">A table that tells what each of the {count(catalog.rows)} entries is.</p>
          <ul className="flex flex-col gap-3">
            {catalog.columns.map((c) => (
              <Dim key={c.name} d={{ size: undefined, ...c }} />
            ))}
          </ul>
        </Part>
      )}
    </>
  );
}

function Dim({ d }: { d: Partial<DimInfo> & { name: string } }) {
  const n = d.size ?? d.distinct;
  const values = d.values && readable(d.values.map(String));
  return (
    <li className="rounded-lg border p-2.5">
      <div className="flex items-baseline gap-2">
        <span className="font-medium">{(d.attrs?.long_name as string | undefined) ?? d.name}</span>
        <code className="text-xs text-muted-foreground">{d.dtype}</code>
        {n !== undefined && <span className="ml-auto text-muted-foreground tabular-nums">{count(n)}</span>}
      </div>
      {d.kind && <p className="text-xs text-muted-foreground">{DIMS[d.kind]}</p>}
      {values ? (
        <p className="mt-1 line-clamp-4 break-words tabular-nums">{values.join(', ')}</p>
      ) : (
        d.first !== undefined && (
          <p className="mt-1 tabular-nums">
            {text(d.first)} to {text(d.last)}
          </p>
        )
      )}
    </li>
  );
}

const GRIDS = { regular: 'Regular, of pixels', irregular: 'Irregular, of polygons', subset: 'Part of a grid of polygons' };

function GridTab({ about: { grid }, detail }: { about: About; detail: NonNullable<ReturnType<typeof usePane>['grid']> }) {
  const { crs, extent, sizes, cells } = detail;
  const unit = crs.geographic ? '°' : crs.metres_per_unit === 1 ? ' m' : Math.abs(crs.metres_per_unit - 0.3048) < 1e-5 ? ' ft' : ' units';
  const regular = grid.type === 'regular';
  const size = (x: number) => `${Number(x.toPrecision(6))}${unit}`;
  return (
    <>
      <Part title="Grid">
        <Facts
          rows={[
            ['Kind', GRIDS[grid.type]],
            ['CRS', crs.code.length > 60 ? <Value v={{ definition: crs.code }} /> : crs.code],
            [regular ? 'Pixel size' : 'Typical cell', sizes[0] && (regular ? '' : 'About ') + size(regular ? sizes[0] : Number(sizes[0].toPrecision(2)))],
            [regular ? 'Rows × columns' : 'Cells', regular ? grid.shapes[0]!.map(count).join(' × ') : count(cells?.[0] ?? grid.shapes[0]![0]!)],
            ['Extent', extent && extent.map((x) => Number(x.toPrecision(9))).join(', ')],
            ['Transform', grid.transform?.join(', ')],
            ['Fingerprint', <code className="text-xs break-all">{grid.fingerprint}</code>],
          ]}
        />
      </Part>
      {grid.levels > 1 && (
        <Part title="Levels">
          <p className="mb-2 text-muted-foreground">Smaller versions, for when the map is zoomed out.</p>
          <Table head={['Level', regular ? 'Rows × columns' : 'Cells', regular ? 'Pixel size' : 'Typical cell']} rows={grid.shapes.map((s, i) => [i ? i : '0 (full)', s.map(count).join(' × '), sizes[i] ? size(Number(sizes[i].toPrecision(3))) : '–'])} />
        </Part>
      )}
    </>
  );
}

function Table({ head, rows }: { head: string[]; rows: ReactNode[][] }) {
  return (
    <div className="overflow-x-auto rounded-lg border">
      <table className="w-full tabular-nums">
        <thead className="bg-muted text-left text-xs">
          <tr>
            {head.map((h) => (
              <th key={h} className="px-2 py-1.5 font-medium">
                {h}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((r, i) => (
            <tr key={i} className="border-t">
              {r.map((c, k) => (
                <td key={k} className="px-2 py-1.5">
                  {c}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** A codec pipeline in the order that data goes through it. */
function pipeline(p: unknown): string {
  const steps = Array.isArray(p) ? p : typeof p === 'object' && p !== null && Array.isArray((p as { codecs?: unknown }).codecs) ? (p as { codecs: unknown[] }).codecs : [p];
  return steps
    .map((s) => {
      if (typeof s !== 'object' || s === null) return String(s);
      const { codec, name, id, type, ...rest } = s as Record<string, unknown>;
      const title = codec ?? name ?? id ?? type;
      const more = Object.entries(rest).map(([k, v]) => `${k} ${typeof v === 'object' ? JSON.stringify(v) : v}`);
      return title === undefined ? JSON.stringify(s) : `${title}${more.length ? ` (${more.join(', ')})` : ''}`;
    })
    .join(' → ');
}

function StorageTab({ opened, state }: { opened: Opened; state: State }) {
  const read = state.read!;
  const { value: s, error, loading } = useLoaded((signal) => opened.source.storage(read, signal), [opened, read.dataset, read.array, read.entry]);
  if (error && opened.source.info.served && /HTTP 40[34]$/.test(error)) {
    return <p className="text-muted-foreground">How values are stored is told by the file itself, which this server doesn't share.</p>;
  }
  if (error) return <p className="text-destructive">{error}</p>;
  if (s === undefined) return <p className="text-muted-foreground">Reading…</p>;
  if (s === null) return <p className="text-muted-foreground">An analysis stores nothing: its values are computed from its inputs when they are read.</p>;
  const all = total(s.levels);
  return (
    <div className={cn(loading && 'opacity-60')}>
      <Part title="This array">
        <Facts
          rows={[
            ['Chunks', s.array.chunks.length ? `${s.array.chunks.map(count).join(' × ')} (${s.array.dims.join(' × ')})` : undefined],
            ['Encoding', s.array.pipelines?.length ? s.array.pipelines.map((p, i) => <div key={i}>{pipeline(p)}</div>) : undefined],
            ['Stored', all && bytes(all.bytes)],
            ['Decoded', all && bytes(all.raw)],
            ['Ratio', all && all.bytes > 0 && `${brief(Number((all.raw / all.bytes).toPrecision(3)))} times smaller`],
          ]}
        />
        {s.levels.length > 0 && (
          <div className="mt-3">
            <Table
              head={['Level', 'Chunks', 'With data', 'Stored', 'Decoded']}
              rows={s.levels.map((l) => [l.level, count(l.chunks), l.stored === undefined ? '–' : count(l.stored), l.bytes === undefined ? '–' : bytes(l.bytes), l.raw === undefined ? '–' : bytes(l.raw)])}
            />
          </div>
        )}
      </Part>
      <Part title="File">
        <Facts
          rows={[
            ['Location', opened.url ? <Value v={s.file.location} /> : s.file.location.replace('http://local.invalid/', '')],
            ['Size', bytes(s.file.size)],
            ['Unused', s.file.live < s.file.size * 0.99 && `${bytes(s.file.size - s.file.live)}, which compacting would free`],
            ['Written by', s.file.created_by],
            ['Generation', s.file.generation],
            ['UUID', s.file.uuid && <code className="text-xs">{s.file.uuid}</code>],
          ]}
        />
      </Part>
    </div>
  );
}

function total(levels: LevelStorage[]): { bytes: number; raw: number } | undefined {
  if (!levels.length || levels.some((l) => l.bytes === undefined || l.raw === undefined)) return undefined;
  return { bytes: levels.reduce((n, l) => n + l.bytes!, 0), raw: levels.reduce((n, l) => n + l.raw!, 0) };
}

function JsonTab({ opened, state, about }: { opened: Opened; state: State; about: About }) {
  const { value: storage } = useLoaded<Storage | null>((signal) => opened.source.storage(state.read!, signal), [opened, state.read]);
  const json = (v: unknown) => JSON.stringify(v, null, 2);
  return (
    <>
      <Part title="Dataset">
        <Code label="the dataset as JSON" text={json(about)} />
      </Part>
      <Part title="Selection">
        <Code label="the selection as JSON" text={json({ selection: state.selection, read: state.read, style: state.style, display: state.display })} />
      </Part>
      {storage && (
        <Part title="Storage">
          <Code label="the storage as JSON" text={json(storage)} />
        </Part>
      )}
    </>
  );
}

/** The part of an address that tells requests apart. */
function short(url: string): string {
  const u = new URL(url);
  return decodeURIComponent(u.pathname.split('/').slice(-2).join('/')) + decodeURIComponent(u.search);
}

function LogTab({ opened }: { opened: Opened }) {
  const { source } = opened;
  const [log, setLog] = useState<LogEntry[]>(() => [...source.log]);
  const [from, setFrom] = useState(0);
  useEffect(() => {
    let frame = 0;
    const stop = source.onRequest(() => {
      frame ||= requestAnimationFrame(() => {
        frame = 0;
        setLog([...source.log]);
      });
    });
    return () => {
      stop();
      cancelAnimationFrame(frame);
    };
  }, [source]);
  const seen = log.filter((l) => l.start > from);
  const sum = seen.reduce((n, l) => n + l.bytes, 0);
  return (
    <>
      <div className="mb-3 flex items-end gap-6">
        <div>
          <div className="text-xs text-muted-foreground">Requests</div>
          <div className="text-xl font-semibold tabular-nums">{count(seen.length)}</div>
        </div>
        <div>
          <div className="text-xs text-muted-foreground">Received</div>
          <div className="text-xl font-semibold tabular-nums">{bytes(sum)}</div>
        </div>
        <Button variant="outline" size="sm" className="ml-auto" onClick={() => setFrom(log[log.length - 1]?.start ?? 0)}>
          Clear
        </Button>
      </div>
      <p className="mb-3 text-muted-foreground">{opened.url ? 'What this page asked for to show the data. Basemap tiles are left out.' : 'The parts of your files that were read. Nothing was sent anywhere.'}</p>
      <ol className="divide-y rounded-lg border text-xs">
        {seen
          .slice(-200)
          .reverse()
          .map((l, i) => (
            <li key={`${l.start} ${i}`} className="px-2.5 py-1.5">
              <div className="truncate" title={l.url}>
                {l.method !== 'GET' && `${l.method} `}
                {short(l.url)}
              </div>
              <div className={cn('flex gap-3 text-muted-foreground tabular-nums', (l.error || l.status >= 400) && 'text-destructive')}>
                <span>{l.error ?? l.status}</span>
                <span>{bytes(l.bytes)}</span>
                <span>{Math.round(l.ms)} ms</span>
                {l.range && <span className="ml-auto truncate">{l.range.replace('bytes=', 'bytes ')}</span>}
              </div>
            </li>
          ))}
      </ol>
    </>
  );
}
