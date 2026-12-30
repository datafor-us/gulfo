import { createRoot } from 'react-dom/client';

import { App } from '@/App';
import { Guard } from '@/components/guard';
import type { ExplorerApi } from '@/lib/api';
import { Explorer } from '@/lib/explorer';
import { settle, type ExplorerOptions } from '@/lib/options';
import { ExplorerContext } from '@/lib/use';

import '@/index.css';

/** Show Gulfo Explorer in an element of the page, which it fills: give a CSS selector or the element. */
export function createExplorer(target: string | Element, options: ExplorerOptions = {}): ExplorerApi {
  const el = typeof target === 'string' ? document.querySelector(target) : target;
  if (!el) throw new Error(`createExplorer: the page has no element ${target}`);
  const { settings, problems } = settle(options);
  document.title = settings.title;
  const explorer = new Explorer(settings);
  const root = createRoot(el);
  explorer.onDestroy(() => root.unmount());
  if (!webgl2()) {
    root.render(
      <main role="alert" className="mx-auto max-w-lg space-y-2 p-8 text-sm">
        <h1 className="text-lg font-semibold">{settings.title} can't draw maps in this browser</h1>
        <p>Its maps need WebGL 2, which this browser doesn't have or has turned off.</p>
        <p>An up-to-date browser with hardware acceleration turned on in its settings should work.</p>
      </main>,
    );
    return explorer;
  }
  root.render(
    <Guard what={settings.title}>
      <ExplorerContext value={explorer}>
        <App problems={problems} />
      </ExplorerContext>
    </Guard>,
  );
  void explorer.start();
  return explorer;
}

function webgl2(): boolean {
  const gl = document.createElement('canvas').getContext('webgl2');
  gl?.getExtension('WEBGL_lose_context')?.loseContext();
  return !!gl;
}
