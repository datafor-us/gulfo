// The site's sections are the outer groups of the sidebar in astro.config.mjs. Each page shows links to
// all of them at the top, and in the sidebar only the pages of its own.
import { defineRouteMiddleware, type StarlightRouteData } from '@astrojs/starlight/route-data';

type Entry = StarlightRouteData['sidebar'][number];

const links = (entry: Entry): Extract<Entry, { type: 'link' }>[] => (entry.type === 'link' ? [entry] : entry.entries.flatMap(links));

export const onRequest = defineRouteMiddleware(({ locals }) => {
  const route = locals.starlightRoute;
  let own: Entry | undefined;
  locals.sections = route.sidebar.map((section) => {
    const pages = links(section);
    const current = pages.some((page) => page.isCurrent);
    if (current) own = section;
    return { label: section.label, href: pages[0]!.href, current };
  });
  locals.sections.push({ label: 'Explorer', href: `${import.meta.env.BASE_URL.replace(/\/$/, '')}/explorer/`, current: false });

  if (own?.type !== 'group') return;
  route.sidebar = own.entries;
  // "Next" goes through a section, and stops at its end
  const hrefs = new Set(links(own).map((page) => page.href));
  for (const way of ['prev', 'next'] as const) {
    if (!hrefs.has(route.pagination[way]?.href ?? '')) route.pagination[way] = undefined;
  }
});
