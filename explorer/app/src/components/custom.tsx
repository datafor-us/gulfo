// What a page can put in place of the Explorer's own components, or beside them.

import type { ComponentType, ReactNode } from 'react';

import { Guard } from '@/components/guard';
import type { ComponentProps, Components } from '@/lib/options';
import { useExplorer } from '@/lib/use';

/** `Default`, unless the page has a component of its own by that name, or null for none. */
export function replaceable<K extends keyof ComponentProps>(name: K, Default: ComponentType<ComponentProps[K]>): (props: ComponentProps[K]) => ReactNode {
  return function Replaceable(props) {
    const own: Components[K] = useExplorer().options.components[name];
    if (own === null) return null;
    if (own === undefined) return <Default {...props} />;
    const Own = own as ComponentType<ComponentProps[K]>;
    return (
      <Guard what={name}>
        <Own {...props} />
      </Guard>
    );
  };
}

/** The page's additions to the header. */
export function HeaderItems() {
  return useExplorer().options.headerItems.map(({ id, component: Item }) => (
    <Guard key={id} what={id}>
      <Item />
    </Guard>
  ));
}

/** The page's sections below the legend. */
export function SidebarPanels() {
  const { panels } = useExplorer().options;
  return panels
    .filter((p) => p.position === 'sidebar')
    .map(({ id, title, component: Panel }) => (
      <section key={id} aria-label={title}>
        <h2 className="mb-2 text-sm font-medium break-words">{title}</h2>
        <Guard what={title}>
          <Panel />
        </Guard>
      </section>
    ));
}
