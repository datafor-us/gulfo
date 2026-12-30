import { DownloadIcon, ImageIcon } from 'lucide-react';
import { useState } from 'react';

import { Code } from '@/components/copy';
import { Button } from '@/components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from '@/components/ui/dialog';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs';
import { downloads, javascript, python } from '@/lib/snippets';
import { useExplorer, usePane, useView } from '@/lib/use';

/** Ways to have what is on the map elsewhere. */
export function UseThis({ close }: { close(): void }) {
  const explorer = useExplorer();
  const opened = useView((v) => v.opened);
  const active = useView((v) => v.active);
  const { state } = usePane();
  const [failed, setFailed] = useState<string>();
  if (!opened || !state?.read) return null;
  const { source, url, grids } = opened;
  const files = downloads(state);
  const { wms, xyz } = state.maps ?? {};
  const address = url ?? 'the folder or file';

  const picture = async () => {
    try {
      const blob = await explorer.maps[active]!.image();
      const a = document.createElement('a');
      a.href = URL.createObjectURL(blob);
      a.download = `${(state.name ?? 'map').replace(/[^\p{L}\p{N}]+/gu, '-').replace(/^-|-$/g, '')}.png`;
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 10_000);
    } catch (e) {
      setFailed((e as Error).message);
    }
  };

  return (
    <Dialog open onOpenChange={(o: boolean) => o || close()}>
      <DialogContent className="flex max-h-[90dvh] flex-col sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>Use this data</DialogTitle>
          <DialogDescription>{state.name}</DialogDescription>
        </DialogHeader>
        <Tabs defaultValue="python" className="min-h-0 min-w-0">
          <TabsList className="max-w-full overflow-x-auto">
            <TabsTrigger value="python">Python</TabsTrigger>
            <TabsTrigger value="qgis">QGIS</TabsTrigger>
            <TabsTrigger value="js">JavaScript</TabsTrigger>
            <TabsTrigger value="link">Addresses</TabsTrigger>
            <TabsTrigger value="files">Download</TabsTrigger>
          </TabsList>
          <div className="min-h-48 overflow-y-auto pt-2 text-sm">
            <TabsContent value="python" className="flex flex-col gap-2">
              <p className="text-muted-foreground">Values of this map as a NumPy array, with the gulfo package.</p>
              <Code label="the Python code" text={python(source.info, address, state, grids)} />
            </TabsContent>
            <TabsContent value="qgis" className="flex flex-col gap-3">
              <p>With the Gulfo plugin: in the Gulfo panel, choose “New Connection” and enter this address.</p>
              <Code label="the address" text={address} />
              {wms && (
                <>
                  <p>Without the plugin: add a WMS connection to this address. It gives pictures of the maps rather than values.</p>
                  <Code label="the WMS address" text={wms} />
                </>
              )}
            </TabsContent>
            <TabsContent value="js" className="flex flex-col gap-2">
              <p className="text-muted-foreground">Values of this map as a typed array, in a web page.</p>
              <Code label="the JavaScript code" text={javascript(address, state, grids)} />
            </TabsContent>
            <TabsContent value="link" className="flex flex-col gap-3">
              {url && (
                <>
                  <p>This page, as it is now</p>
                  <Code label="the link to this page" text={explorer.link} />
                </>
              )}
              <p>The data</p>
              <Code label="the address of the data" text={address} />
              {xyz && (
                <>
                  <p>Map tiles, for web maps</p>
                  <Code label="the address of the tiles" text={xyz} />
                </>
              )}
            </TabsContent>
            <TabsContent value="files" className="flex flex-col gap-2">
              <ul className="divide-y rounded-lg border">
                <li>
                  <button type="button" className="flex w-full items-center gap-3 px-3 py-2.5 text-left hover:bg-muted" onClick={() => void picture()}>
                    <ImageIcon className="size-4 text-muted-foreground" />
                    <span>
                      <span className="font-medium">Picture</span> <span className="block text-muted-foreground">The map as it is on the screen (PNG)</span>
                    </span>
                  </button>
                </li>
                {files.map((f) => (
                  <li key={f.title}>
                    <a href={f.url} className="flex items-center gap-3 px-3 py-2.5 hover:bg-muted">
                      <DownloadIcon className="size-4 text-muted-foreground" />
                      <span>
                        <span className="font-medium">{f.title}</span> <span className="block text-muted-foreground">{f.note}</span>
                      </span>
                    </a>
                  </li>
                ))}
              </ul>
              {!files.length && <p className="text-muted-foreground">Files in other formats need a Gulfo server; this source is read without one.</p>}
              {failed && (
                <p role="alert" className="text-destructive">
                  The picture couldn't be made: {failed}
                </p>
              )}
            </TabsContent>
          </div>
        </Tabs>
        <Button variant="outline" className="self-end" onClick={close}>
          Close
        </Button>
      </DialogContent>
    </Dialog>
  );
}
