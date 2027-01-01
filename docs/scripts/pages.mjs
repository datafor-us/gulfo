// Makes the reference, specification and other detailed pages from the documents that live with the
// code, so that each has one source. They go in src/content/docs; its .gitignore lines name them.
// astro.config.mjs calls writePages() each time it's read: for dev, check and build.
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { dirname, join, posix, relative } from 'node:path';
import { fileURLToPath } from 'node:url';
import GithubSlugger, { slug } from 'github-slugger';

const root = fileURLToPath(new URL('../../', import.meta.url));
const out = fileURLToPath(new URL('../src/content/docs/', import.meta.url));
const github = 'https://github.com/datafor-us/gulfo';
const read = (file) => readFileSync(join(root, file), 'utf8');

// ---- What becomes a page

/** Folders that hold only pages made here. What's no longer made is removed from them. */
const MADE = ['reference', 'specification', 'contributing'];

/** Long documents: an overview, and a page for each chapter (##). Text cites them as "SPEC §2.4". */
const SPECS = {
  SPEC: { dir: 'specification/format', title: 'File format', description: 'What is in a Gulfo file, byte by byte.' },
  ANALYSIS: { dir: 'specification/analysis', title: 'Analyses', description: 'What an analysis file can say, and what it computes.' },
  SERVER: { dir: 'reference/server', title: 'Server', description: "Running gulfo-server, and every request it answers." },
};

/**
 * Shorter documents: a page each. `sections` picks some of a document's sections, whose headings move
 * up to fit; `cites` is the specification that a bare "§2.4" means, by default and under some headings.
 */
const PAGES = [
  {
    slug: 'python',
    title: 'Python in depth',
    description: 'Writing, reading, compacting, sharing and analyzing Gulfo data in Python.',
    parts: [{ file: 'README.md', sections: ['Usage'] }],
  },
  {
    slug: 'python-module',
    title: 'More on the Python module',
    description: 'Shared grids, remote files, crosswalks, libraries and the gulfo command.',
    parts: [{ file: 'crates/gulfo-py/README.md', without: ['Development'] }],
  },
  {
    slug: 'reference/explorer',
    title: 'Gulfo Explorer',
    description: "Building the Explorer, its options, and the packages it's made of.",
    parts: [{ file: 'explorer/README.md' }],
  },
  {
    slug: 'viewer',
    title: 'Make your own viewer',
    description: 'From a page with a few options to an application of your own.',
    parts: [{ file: 'explorer/GUIDE.md' }],
  },
  {
    slug: 'contributing/qgis-plugin',
    title: 'QGIS plugin',
    description: 'What the plugin does, how its code is laid out, and how to build and test it.',
    parts: [{ file: 'qgis-plugin/README.md' }],
  },
  {
    slug: 'contributing/building',
    title: 'Building and testing',
    description: 'Running the tests of each part, and building the Python wheels.',
    parts: [
      { file: 'README.md', sections: ['Tests'], keep: true },
      { file: 'crates/gulfo-py/README.md', sections: ['Development'], keep: true, rename: { Development: 'The Python module' } },
      { file: 'README.md', sections: ['License'], keep: true },
    ],
  },
  {
    slug: 'specification/conformance',
    title: 'Testing a reader',
    description: 'A set of files that a reader of Gulfo files must read, or refuse.',
    parts: [{ file: 'conformance/README.md', cites: { '': 'SPEC', 'Expected values for `analysis` cases': 'ANALYSIS' } }],
  },
  {
    slug: 'specification/reference-reader',
    title: 'Reference reader',
    description: 'A second reader, written in Python from the specification alone, to check files with.',
    parts: [{ file: 'reference/README.md' }],
  },
  {
    slug: 'contributing/releasing',
    title: 'Releasing',
    description: 'How a version of Gulfo is published.',
    parts: [{ file: 'RELEASING.md' }],
  },
  {
    slug: 'release-notes',
    title: 'Release notes',
    description: 'What changed in each version of Gulfo.',
    parts: [{ file: 'CHANGELOG.md' }],
    tableOfContents: { maxHeadingLevel: 2 },
  },
];

const PYTHON = 'crates/gulfo-py/python/gulfo';
const PYTHON_PAGES = [
  { slug: 'reference/python', key: 'gulfo', file: '__init__.py', title: 'gulfo', description: 'Every class and function of the Python module.' },
  { slug: 'reference/python-browse', key: 'browse', file: 'browse.py', title: 'gulfo.browse', description: 'For interfaces that let people choose what to see.' },
  { slug: 'reference/python-stream', key: 'stream', file: 'stream.py', title: 'gulfo.stream', description: 'Reading a file as it arrives.' },
];
const HEADER = 'crates/gulfo-c/include/gulfo.h';
const FORTRAN = 'crates/gulfo-c/fortran/gulfo.f90';

/** Every file the pages come from, for the dev server to watch. */
export const sources = [
  ...Object.keys(SPECS).map((name) => `${name}.md`),
  ...PAGES.flatMap((p) => p.parts.map((part) => part.file)),
  ...PYTHON_PAGES.map((p) => `${PYTHON}/${p.file}`),
  `${PYTHON}/_irregular.py`,
  HEADER,
  FORTRAN,
  'docs/scripts/python_api.py',
].map((file) => join(root, file));

// ---- Markdown

/** The document's lines, each with whether it's in a code block. */
function* lines(text) {
  let fence = null;
  for (const line of text.split('\n')) {
    const mark = line.match(/^\s*(?:>\s*)?(`{3,}|~{3,})/)?.[1];
    if (fence) {
      yield [line, true];
      if (mark && mark[0] === fence[0] && mark.length >= fence.length && /^[\s>]*[`~]+\s*$/.test(line)) fence = null;
    } else {
      if (mark) fence = mark;
      yield [line, !!mark];
    }
  }
}

/** Splits at headings of a level: [{ heading, text }], the first without a heading. */
function split(text, level) {
  const mark = `${'#'.repeat(level)} `;
  const parts = [{ heading: '', text: [] }];
  for (const [line, code] of lines(text)) {
    if (!code && line.startsWith(mark)) parts.push({ heading: line.slice(level + 1).trim(), text: [] });
    else parts.at(-1).text.push(line);
  }
  return parts.map((p) => ({ heading: p.heading, text: p.text.join('\n').replace(/\n+---\s*$/, '\n').trim() }));
}

/** Moves headings one level up. */
const raise = (text) => [...lines(text)].map(([line, code]) => (!code && /^##+ /.test(line) ? line.slice(1) : line)).join('\n');

/** Changes the text that isn't code: `change` gets each piece between code spans and links. */
function prose(text, change, link) {
  let heading = '';
  return [...lines(text)]
    .map(([line, code]) => {
      if (code) return line;
      if (/^#+ /.test(line)) {
        heading = line.replace(/^#+ /, '').trim();
        return line;
      }
      return line
        .split(/(`+[^`]+`+|!?\[(?:[^[\]]|\[[^\]]*\])*\]\([^)\s]+\)|<https?:[^>]+>)/)
        .map((piece, i) => {
          if (i % 2 === 0) return change(piece, heading);
          const doc = piece.match(/^`(SPEC|ANALYSIS|SERVER)\.md`$/);
          if (doc) return change(doc[1], heading);
          const m = piece.match(/^(!?\[)(.*)\]\(([^)\s]+)\)$/s);
          return m ? `${m[1]}${m[2].replace(/\b(SPEC|ANALYSIS|SERVER)\.md\b/g, '$1')}](${link(m[3])})` : piece;
        })
        .join('');
    })
    .join('\n');
}

const page = ({ slug: at, title, description, source, body, ...more }) => [
  `${at}.md`,
  `---\n${Object.entries({ title, description, editUrl: `${github}/edit/main/${source}`, ...more })
    .map(([k, v]) => `${k}: ${JSON.stringify(v)}`)
    .join('\n')}\n---\n\n${body.trim()}\n`,
];

// ---- The pages

export function writePages(base) {
  const files = new Map();
  const specs = {};
  for (const [name, spec] of Object.entries(SPECS)) {
    const [intro, ...chapters] = split(read(`${name}.md`).replace(/^# .*\n/, ''), 2);
    const sections = {};
    /** Anchors of the document as one page, as links between files name them */
    const anchors = {};
    const whole = new GithubSlugger();
    const at = chapters.map(({ heading, text }) => {
      const url = `${base}/${spec.dir}/${slug(heading.replace(/^[\d.]+ /, ''))}/`;
      anchors[whole.slug(heading)] = url;
      sections[heading.match(/^(\d+)\./)?.[1]] = url;
      const own = new GithubSlugger();
      for (const [line, code] of lines(text)) {
        const m = !code && line.match(/^#+ (.*)$/);
        if (!m) continue;
        const target = `${url}#${own.slug(m[1])}`;
        anchors[whole.slug(m[1])] = target;
        const number = m[1].match(/^(\d+(?:\.\d+)+) /)?.[1];
        if (number) sections[number] = target;
      }
      return url;
    });
    specs[name] = { ...spec, intro: intro.text, chapters, at, sections, anchors, url: `${base}/${spec.dir}/` };
  }

  // where each document went
  const moved = Object.fromEntries(Object.entries(specs).map(([name, s]) => [`${name}.md`, { url: s.url, anchors: s.anchors }]));
  for (const p of PAGES)
    for (const part of p.parts) {
      const to = (moved[part.file] ??= { anchors: {} });
      const url = `${base}/${p.slug}/`;
      if (!part.sections) to.url = url;
      if (!part.sections && !part.without) moved[posix.dirname(part.file)] ??= { url, anchors: {} };
      for (const s of part.sections ?? []) to.anchors[slug(s)] = part.keep ? `${url}#${slug(part.rename?.[s] ?? s)}` : url;
    }
  delete moved['.'];
  moved[HEADER] = { url: `${base}/reference/c/`, anchors: {} };
  moved[FORTRAN] = { url: `${base}/reference/fortran/`, anchors: {} };

  /** A link in `file`, as it should be in the site. */
  const linkFrom = (file) => (href) => {
    if (/^([a-z]+:|\/)/.test(href)) return href;
    const [path, anchor] = href.split('#');
    const target = path ? posix.normalize(posix.join(posix.dirname(file), path)).replace(/\/$/, '') : file;
    const to = moved[target];
    if (anchor && to?.anchors[anchor]) return to.anchors[anchor];
    if (!path && !specs[file.replace('.md', '')]) return href; // in the same page
    if (to?.url) return to.url + (anchor ? `#${anchor}` : '');
    if (!existsSync(join(root, target))) throw new Error(`${file}: the link ${href} goes nowhere`);
    return `${github}/${statSync(join(root, target)).isDirectory() ? 'tree' : 'blob'}/main/${target}${anchor ? `#${anchor}` : ''}`;
  };

  /** Links "SPEC §2.4", "§2.4" and "SPEC.md" to where they are. `own` is what a bare § means. */
  const cite = (own, file) => (text, heading) =>
    text
      .replace(
        /(?:\b(SPEC|ANALYSIS|SERVER)(?:\.md)? )?§\d+(?:\.\d+)*(?:(?:, |–| and )§?\d+(?:\.\d+)+(?!\d)|(?:, |–| and )§\d+)*(?: in (SPEC|ANALYSIS|SERVER)\.md)?/g,
        (all, before, after) => {
          const name = before ?? after ?? (typeof own === 'object' ? own[heading] ?? own[''] : own);
          if (!name) throw new Error(`${file}: which document is ${all} in?`);
          return all
            .replace(/ in \w+\.md$/, '')
            .replace(/^\w+(\.md)? /, '')
            .replace(/§?(\d+(?:\.\d+)*)/g, (cited, number, i) => {
              const url = specs[name].sections[number];
              if (!url) throw new Error(`${file}: ${name} has no §${number}`);
              return `[${i === 0 && (before || after) ? `${name} ` : ''}${cited}](${url})`;
            });
        },
      )
      .replace(/(?<![[\w/])(SPEC|ANALYSIS|SERVER)(\.md\b|(?! ?§|\w))/g, (_, name) => `[${name}](${specs[name].url})`);

  const add = (p, own) => {
    const [name, text] = page({ ...p, body: prose(p.body, cite(own, p.source), linkFrom(p.source)) });
    files.set(name, text);
  };

  for (const [name, s] of Object.entries(specs)) {
    const list = s.chapters.map((c, i) => `- [${c.heading}](${s.at[i]})`).join('\n');
    // a contents list of the document's own gives way to one of the pages
    const intro = s.intro.replace(/\n(?:## )?Contents:?\n+(?:\d+\. .*\n?)+/, '\n');
    add({ slug: `${s.dir}/index`, title: s.title, description: s.description, source: `${name}.md`, body: `${intro}\n\n## Chapters\n\n${list}` }, name);
    s.chapters.forEach((c, i) =>
      add(
        {
          slug: s.at[i].slice(base.length + 1, -1),
          title: c.heading.replace(/`/g, ''),
          description: `Chapter ${i + 1} of ${s.title}, from Gulfo's specifications.`,
          source: `${name}.md`,
          body: raise(c.text),
        },
        name,
      ),
    );
  }

  for (const { parts, ...p } of PAGES) {
    const bodies = parts.map(({ file, sections, without = [], keep, rename = {}, cites }) => {
      const all = split(read(file).replace(/^# .*\n/, ''), 2);
      const found = sections ? sections.map((s) => all.find((x) => x.heading === s) ?? fail(`${file} has no section ${s}`)) : all.filter((x) => !without.includes(x.heading));
      const text = found
        .map((x) => (x.heading && (keep || !sections) ? `## ${rename[x.heading] ?? x.heading}\n\n${x.text}` : sections ? raise(x.text) : x.text))
        .join('\n\n');
      // the changelog's entries are commits: nothing to cite
      return file === 'CHANGELOG.md' ? text : prose(text, cite(cites ?? 'SPEC', file), linkFrom(file));
    });
    const [name, text] = page({ ...p, source: parts[0].file, body: bodies.join('\n\n') });
    files.set(name, text);
  }

  const api = JSON.parse(execFileSync('python3', [join(root, 'docs/scripts/python_api.py'), join(root, PYTHON)], { encoding: 'utf8', maxBuffer: 1 << 26 }));
  for (const { key, file, ...p } of PYTHON_PAGES) add({ ...p, source: `${PYTHON}/${file}`, body: api[key] }, 'SPEC');
  add({ slug: 'reference/c', title: 'C', description: 'The C interface to Gulfo: opening, creating, writing and reading files.', source: HEADER, body: cPage(read(HEADER)) }, 'SPEC');
  add({ slug: 'reference/fortran', title: 'Fortran', description: 'The Fortran module: opening, creating, writing and reading files.', source: FORTRAN, body: fortranPage(read(FORTRAN)) }, 'SPEC');

  save(files);
  return {
    /** Sidebar entries: an overview and its chapters */
    spec: (name) => ({
      label: specs[name].title,
      collapsed: true,
      items: [{ label: 'Overview', slug: specs[name].dir }, ...specs[name].at.map((url) => url.slice(base.length + 1, -1))],
    }),
  };
}

const fail = (message) => {
  throw new Error(message);
};

const comment = (text) => text.replace(/^\/\*|\*\/$/g, '').replace(/^ ?\* ?/gm, '').trim();

/** A comment from C or Fortran as Markdown: names as code, and what Markdown would read as marks escaped. */
const plain = (text) =>
  text
    .split(/(\bgulfo_\w+(?:\([^()]*\))?|\bGULFO_\w+)/)
    .map((piece, i) => (i % 2 ? `\`${piece.replace(/\s+/g, ' ')}\`` : piece.replace(/([*<_[])/g, '\\$1')))
    .join('');

/** The header: its opening comment, then the code under each of its headings. */
function cPage(text) {
  const [, about] = text.match(/^(\/\*[\s\S]*?\*\/)/) ?? fail(`${HEADER} has no opening comment`);
  const code = text.slice(text.indexOf('typedef struct gulfo_file'), text.lastIndexOf('#ifdef __cplusplus'));
  const parts = code.split(/^\/\* --- (.*?) -*\s?-* ?\*\/$/m);
  const intro = plain(comment(about)).replace(/^Conventions$/m, '## Conventions\n');
  const block = (c) => `\`\`\`c\n${c.trim()}\n\`\`\``;
  let body = `${intro}\n\n## Types and constants\n\n${block(parts[0])}`;
  for (let i = 1; i < parts.length; i += 2) {
    const title = parts[i].replace(/ \(.*\)$/, '');
    body += `\n\n## ${title[0].toUpperCase()}${title.slice(1)}\n\n${block(parts[i + 1])}`;
  }
  return body;
}

/** The module: its opening comment, then each public procedure's comment and arguments. */
function fortranPage(text) {
  const all = text.split('\n');
  const start = all.findIndex((l) => !l.startsWith('!>'));
  const undoc = (l) => l.replace(/^\s*!> ?/, '');
  const open = new Set([...text.matchAll(/^\s*public :: (.*)$/gm)].flatMap((m) => m[1].split(',').map((s) => s.trim())));
  let body = `${plain(all.slice(0, start).map(undoc).join('\n'))}\n\n`;
  const constants = all.filter((l, i) => /^\s*integer, parameter, public/.test(l) || (/&\s*$/.test(all[i - 1] ?? '') && /^\s*GULFO_/.test(l)));
  body += `## Constants\n\n\`\`\`fortran\n${dedent(constants)}\n\`\`\`\n\n## Reading and writing\n`;
  let doc = [];
  for (let i = start; i < all.length; i++) {
    const line = all[i];
    const heading = line.match(/^ {2}! --- (.*?) -+$/)?.[1];
    if (heading && heading !== 'helpers' && /^(library|files|arrays|reading|analyses)/.test(heading)) body += `\n## ${heading[0].toUpperCase()}${heading.slice(1)}\n`;
    if (/^ {2}!>/.test(line)) {
      doc.push(undoc(line));
      continue;
    }
    const name = line.match(/^ {2}(?:[a-z ]+ )?(?:subroutine|function|interface) (\w+)/)?.[1];
    if (name && open.has(name) && doc.length) {
      const code = [line];
      while (/&\s*$/.test(code.at(-1))) code.push(all[++i]);
      const generic = /interface/.test(line);
      while (!generic && /^\s+(?:type\(|character|integer|real|logical|class)[^!]*::/.test(all[i + 1] ?? '')) {
        const declared = [all[++i]];
        while (/&\s*$/.test(declared.at(-1))) declared.push(all[++i]);
        if (/intent\(|optional/.test(declared[0])) code.push(...declared);
      }
      body += `\n### \`${name}\`\n\n${plain(doc.join('\n'))}\n${generic ? '' : `\n\`\`\`fortran\n${dedent(code)}\n\`\`\`\n`}`;
    }
    doc = [];
  }
  return body;
}

function dedent(code) {
  const by = Math.min(...code.filter((l) => l.trim()).map((l) => l.search(/\S/)));
  return code.map((l) => l.slice(by)).join('\n');
}

/** Writes what changed, and removes pages that are gone. */
function save(files) {
  for (const dir of MADE) {
    if (!existsSync(join(out, dir))) continue;
    for (const f of readdirSync(join(out, dir), { recursive: true, withFileTypes: true })) {
      const path = join(f.parentPath, f.name);
      if (f.isFile() && !files.has(relative(out, path))) rmSync(path);
    }
  }
  for (const [name, text] of files) {
    const path = join(out, name);
    if (existsSync(path) && readFileSync(path, 'utf8') === text) continue;
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, text);
  }
}
