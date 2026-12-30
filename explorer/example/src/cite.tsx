import { Button, useExplorer } from '@gulfo/explorer';
import { useState } from 'react';

/** Copies a reference that leads back to just what the page shows. */
export function Cite() {
  const explorer = useExplorer();
  const [said, say] = useState<string>();
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(`Estuary atlas, ${new Date().getFullYear()}. ${explorer.link}`);
      say('Copied');
    } catch {
      say("Can't copy here");
    }
    setTimeout(() => say(undefined), 2000);
  };
  return (
    <Button variant="ghost" size="sm" onClick={() => void copy()}>
      {said ?? 'Cite'}
    </Button>
  );
}
