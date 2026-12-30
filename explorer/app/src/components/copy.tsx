import { CheckIcon, CopyIcon } from 'lucide-react';
import { useEffect, useState } from 'react';

import { Button } from '@/components/ui/button';

export function CopyButton({ text, label }: { text: string; label: string }) {
  const [done, setDone] = useState<boolean>();
  useEffect(() => {
    if (done === undefined) return;
    const t = setTimeout(() => setDone(undefined), 1500);
    return () => clearTimeout(t);
  }, [done]);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(text);
      setDone(true);
    } catch {
      // pages without https have no clipboard: the text can be selected
      setDone(false);
    }
  };
  return (
    <Button variant="ghost" size="sm" aria-label={label} onClick={() => void copy()}>
      {done ? <CheckIcon /> : <CopyIcon />} {done === undefined ? 'Copy' : done ? 'Copied' : 'Select it to copy'}
    </Button>
  );
}

/** Text to take away, with a button that copies it. */
export function Code({ text, label }: { text: string; label: string }) {
  return (
    <div className="flex min-w-0 items-start rounded-lg border bg-muted/50">
      <pre className="max-h-72 min-w-0 flex-1 overflow-auto p-3 text-xs leading-relaxed select-all" aria-label={label} tabIndex={0}>
        {text}
      </pre>
      <div className="shrink-0 p-1">
        <CopyButton text={text} label={`Copy ${label}`} />
      </div>
    </div>
  );
}
