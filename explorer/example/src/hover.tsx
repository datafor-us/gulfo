import { shown } from '@gulfo/client';
import { DefaultHoverContent, unitText, useHover, useView, type ComponentProps } from '@gulfo/explorer';
import { useEffect, useState } from 'react';

type Props = ComponentProps['HoverContent'];

/** What the Explorer says at the pointer, and the highest value of the year once the pointer rests. */
export function Hover(props: Props) {
  return (
    <>
      <DefaultHoverContent {...props} />
      <Highest {...props} />
    </>
  );
}

function Highest({ state, hit, pane }: Props) {
  const source = useView((v) => v.opened)?.source;
  // other data takes a request of its own: not one for every move of the pointer
  const rests = useHover(250) !== undefined;
  const [found, set] = useState<{ key: string; text: string }>();

  const daily = state.choices.some((c) => c.key === 'day' && !c.tool);
  const key = JSON.stringify([pane, state.selection.dims?.scenario, hit?.at]);
  const wanted = rests && daily && hit?.value != null && hit.level === 0 && found?.key !== key;
  useEffect(() => {
    if (!wanted || !source || !state.read || !hit) return;
    const c = new AbortController();
    source.series(state.read, 'day', hit.at, c.signal).then(
      ({ data }) => {
        const { scale = 1, units = '' } = state.display ?? {};
        const highest = shown({ scale }, Math.max(...Array.from(data, Number).filter(Number.isFinite)));
        set({ key, text: `Up to ${highest.toFixed(2)} ${unitText(units)} in the year` });
      },
      () => {}, // the pointer moved on
    );
    return () => c.abort();
    // `key` tells of all that the request depends on
  }, [wanted, key, source]);

  return found?.key === key ? <div className="note">{found.text}</div> : null;
}
