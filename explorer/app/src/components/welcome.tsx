import type { Problem } from '@gulfo/client';
import { ArrowRightIcon, FileIcon, FolderIcon } from 'lucide-react';
import { useId, useRef, useState } from 'react';

import { replaceable } from '@/components/custom';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Switch } from '@/components/ui/switch';
import { useExplorer, useFeature, useView } from '@/lib/use';

/** The start page, or what went wrong with opening something. */
export function DefaultWelcome({ over }: { over?: boolean }) {
  const explorer = useExplorer();
  const canOpen = useFeature('open');
  const failure = useView((v) => v.failure);
  if (over) {
    return (
      <Dialog open onOpenChange={(o: boolean) => o || explorer.dismiss()}>
        <DialogContent className="sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>That didn't open</DialogTitle>
            <DialogDescription className="sr-only">Why, and another try</DialogDescription>
          </DialogHeader>
          <Failure />
          {canOpen && <OpenForm key={failure?.url} />}
        </DialogContent>
      </Dialog>
    );
  }
  return (
    <main className="flex flex-1 flex-col items-center overflow-y-auto px-4 py-[8vh]">
      <div className="flex w-full max-w-xl flex-col gap-6">
        {failure ? (
          <Failure />
        ) : canOpen ? (
          <div>
            <h2 className="text-2xl font-semibold">Open Gulfo data</h2>
            <p className="mt-1 text-muted-foreground">Enter the address of a Gulfo server, library, collection, analysis or file.</p>
          </div>
        ) : (
          !explorer.options.examples.length && <p className="text-muted-foreground">There is no data to show: this page names no source.</p>
        )}
        {canOpen && <OpenForm key={failure?.url} />}
        <Examples title={canOpen ? 'Or see an example' : 'Open'} />
      </div>
    </main>
  );
}

export const Welcome = replaceable('Welcome', DefaultWelcome);

/** The datasets that the page offers. */
export function Examples({ title, onOpen }: { title: string; onOpen?(): void }) {
  const explorer = useExplorer();
  const examples = useView((v) => v.examples);
  const failure = useView((v) => v.examplesFailure);
  const opened = useView((v) => v.opened?.url);
  if (failure) return <p className="text-sm text-muted-foreground">The list of examples didn't load: {failure}</p>;
  if (!examples.length) return null;
  return (
    <section aria-label="Examples">
      <h3 className="mb-2 text-sm font-medium">{title}</h3>
      <ul className="divide-y overflow-hidden rounded-lg border">
        {examples.map((e) => (
          <li key={e.url}>
            <button
              type="button"
              className="group flex w-full items-center gap-3 px-3 py-2.5 text-left text-sm hover:bg-muted"
              aria-current={e.url === opened || undefined}
              onClick={() => {
                onOpen?.();
                if (e.url !== opened) void explorer.openUrl(e.url);
              }}
            >
              <span className="min-w-0 flex-1">
                <span className="font-medium">{e.title}</span>
                {e.description && <span className="block text-muted-foreground">{e.description}</span>}
              </span>
              {e.url === opened ? <span className="text-xs text-muted-foreground">Open now</span> : <ArrowRightIcon className="size-4 text-muted-foreground" />}
            </button>
          </li>
        ))}
      </ul>
    </section>
  );
}

const ADVICE: Record<Problem, string> = {
  unreachable:
    "The browser couldn't reach it. Either the address is wrong or the host is down, or the host doesn't let other sites read its files: it has to send the header Access-Control-Allow-Origin. A Gulfo server does with --cors-origin.",
  'no-ranges': 'The host answers with whole files. Gulfo reads parts of files, so the host has to support range requests.',
  'hidden-range': "The host doesn't tell web pages how large its files are. It has to send Access-Control-Expose-Headers: Content-Range.",
};

function Failure() {
  const f = useView((v) => v.failure);
  if (!f) return null;
  return (
    <div role="alert" className="rounded-lg border border-destructive/40 p-3 text-sm">
      <p className="font-medium text-destructive">Could not open {f.url}</p>
      {f.problem && <p className="mt-1">{ADVICE[f.problem]}</p>}
      <p className="mt-1 break-words text-muted-foreground">{f.message}</p>
    </div>
  );
}

export function OpenForm({ onOpen }: { onOpen?(): void }) {
  const explorer = useExplorer();
  const failure = useView((v) => v.failure);
  const opened = useView((v) => v.opened);
  const id = useId();
  const [url, setUrl] = useState(failure?.url ?? opened?.url ?? '');
  const [grids, setGrids] = useState((failure?.grids ?? opened?.grids ?? []).join('\n'));
  const [direct, setDirect] = useState(failure?.direct ?? false);
  // a file can name its grid without holding it
  const wantsGrid = /grid/i.test(failure?.message ?? '');
  const files = useRef<HTMLInputElement>(null);
  const folder = useRef<HTMLInputElement>(null);
  const chosen = (input: HTMLInputElement) => {
    if (!input.files?.length) return;
    onOpen?.();
    void explorer.openChosen(input.files);
    input.value = ''; // so that choosing the same again is a change
  };
  return (
    <form
      className="flex flex-col gap-4"
      onSubmit={(e) => {
        e.preventDefault();
        if (!url.trim()) return;
        onOpen?.();
        void explorer.openUrl(url, { grids: grids.split(/\s+/), direct });
      }}
    >
      <div className="flex gap-2">
        <Input id={id} aria-label="Address" autoFocus className="h-9" placeholder="https://example.org/data/gulfo-library.json" value={url} onChange={(e) => setUrl(e.target.value)} spellCheck={false} />
        <Button type="submit" className="h-9" disabled={!url.trim()}>
          Open
        </Button>
      </div>
      <details open={wantsGrid || undefined} className="text-sm">
        <summary className="cursor-pointer text-muted-foreground">More options</summary>
        <div className="mt-3 flex flex-col gap-4">
          <div className="flex flex-col gap-1.5">
            <Label htmlFor={`${id}g`}>Address of a grid file</Label>
            <Input id={`${id}g`} placeholder="https://example.org/data/cells.grid.gulfo" value={grids} onChange={(e) => setGrids(e.target.value)} spellCheck={false} />
            <p className="text-xs text-muted-foreground">For a file that names its grid without holding it.</p>
          </div>
          <Label className="flex items-start gap-3 font-normal">
            <Switch checked={direct} onCheckedChange={(v: boolean) => setDirect(v)} />
            <span>
              Read files directly
              <span className="mt-1 block text-xs text-muted-foreground">Even when a Gulfo server could answer for them.</span>
            </span>
          </Label>
        </div>
      </details>
      <div className="flex flex-wrap items-center gap-2 border-t pt-4 text-sm">
        <span className="mr-auto text-muted-foreground">Or open files on this computer, or the folder of a library. They aren't uploaded.</span>
        <Button type="button" variant="outline" size="sm" onClick={() => files.current!.click()}>
          <FileIcon /> Files
        </Button>
        <Button type="button" variant="outline" size="sm" onClick={() => folder.current!.click()}>
          <FolderIcon /> Folder
        </Button>
        <input ref={files} type="file" multiple hidden aria-label="Files" onChange={(e) => chosen(e.target)} />
        <input ref={folder} type="file" hidden aria-label="Folder" onChange={(e) => chosen(e.target)} {...{ webkitdirectory: '' }} />
      </div>
    </form>
  );
}
