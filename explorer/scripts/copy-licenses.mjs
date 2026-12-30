// Runs before a package is packed, in its directory: every package has the licenses with it.
import { copyFileSync } from 'node:fs';

for (const name of ['LICENSE-MIT', 'LICENSE-APACHE']) copyFileSync(new URL(`../../${name}`, import.meta.url), name);
