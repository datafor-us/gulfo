import type { ReactElement } from 'react';

import { Tooltip, TooltipContent, TooltipTrigger } from '@/components/ui/tooltip';

/** A tooltip on a button that has only an icon; `text` should be its `aria-label` too. */
export function Tip({ text, children, side }: { text: string; children: ReactElement; side?: 'top' | 'bottom' | 'left' | 'right' }) {
  return (
    <Tooltip>
      <TooltipTrigger render={children} />
      <TooltipContent side={side}>{text}</TooltipContent>
    </Tooltip>
  );
}
