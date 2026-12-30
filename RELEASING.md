# Releasing

Releases are made by [Release Please](https://github.com/googleapis/release-please) and
`.github/workflows/release.yml`.

1. Every push to `main` updates an open release PR. It bumps the version in `Cargo.toml` and of the
   workspace crates in `Cargo.lock`, and adds the conventional commits since the last release to
   `CHANGELOG.md`. The Python package takes its version from `Cargo.toml`. The npm packages in
   `explorer/` get the same version, and `explorer/template` asks for it.
2. Merging the release PR tags the release (`v0.2.0`) and creates the GitHub release. The workflow
   then builds the wheels and sdist (`wheels.yml`) and the npm packages. If they all build, it publishes:
   - the `gulfo` and `gulfo-c` crates to crates.io (`gulfo-py` isn't published);
   - the `gulfo` wheels and sdist to PyPI;
   - `@gulfo/client`, `@gulfo/map` and `@gulfo/explorer` to npm;
   - the wheels and sdist as assets of the GitHub release;
   - Gulfo Explorer at <https://datafor-us.github.io/gulfo/> (`pages.yml`).

The `gulfo-reference` package in `reference/` isn't released, and neither is `gulfo-server`.

Version bumps follow the commit types. Before 1.0, `feat` and breaking changes bump the minor
version, and `fix` bumps the patch. To force a version, add `Release-As: 1.0.0` to a commit body.

A crate added on a branch that started before a release keeps the old version in `Cargo.lock`
when the branch is rebased or merged, with no conflict. The pre-push hook catches this. Turn it
on once per clone:

```sh
git config core.hooksPath .githooks
```

## One-time setup

### Repository settings

- **Settings → Actions → General → Workflow permissions:** check *Allow GitHub Actions to create
  and approve pull requests*.
- **Settings → Environments:** create `pypi`, `crates-io` and `npm`. Adding yourself as a required
  reviewer to each makes every publish wait for your approval.
- **Optional, so CI runs on release PRs:** PRs opened with the default `GITHUB_TOKEN` don't trigger
  other workflows. Create a fine-grained personal access token for this repository with *Contents*,
  *Pull requests* and *Issues* set to read and write. Save it as the repository secret
  `RELEASE_PLEASE_TOKEN`. Without it, you can still run CI on the release PR by closing and
  reopening the PR.

- **Settings → Pages → Source:** choose *GitHub Actions*. To publish the Explorer without a release,
  run the workflow *Pages* by hand (**Actions → Pages → Run workflow**), which takes it from `main`. Its
  examples come from the repository `gulfo-sample-data`, which publishes them in the same way.

### PyPI (trusted publishing)

On <https://pypi.org/manage/account/publishing/>, add a *pending publisher*:

| Field | Value |
|---|---|
| PyPI project name | `gulfo` |
| Owner | `datafor-us` |
| Repository | `gulfo` |
| Workflow | `release.yml` |
| Environment | `pypi` |

The first release creates the project.

### crates.io (token for the first release, then trusted publishing)

Trusted publishing can only be set up for crates that already exist, so the first release uses a
token:

1. On <https://crates.io/settings/tokens>, create a token with the `publish-new` and
   `publish-update` scopes and a short expiry. Save it as the secret `CARGO_REGISTRY_TOKEN` in the
   `crates-io` environment.
2. After the first release, open each crate's **Settings → Trusted Publishing** (`gulfo`, then
   `gulfo-c`) and add a GitHub publisher: owner `datafor-us`, repository `gulfo`, workflow
   `release.yml`, environment `crates-io`.
3. Delete the `CARGO_REGISTRY_TOKEN` secret and revoke the token. The workflow uses trusted
   publishing whenever that secret is absent.

### npm (token for the first release, then trusted publishing)

Set this up before the first release with these packages: without it, that job fails. The others don't
wait for it.

1. Create the organization `gulfo` on <https://www.npmjs.com/org/create>. It owns the scope `@gulfo`.
   The packages are public, so the free plan is enough. If the name is taken, the packages need
   another scope.
2. Trusted publishing is set up in a package's settings, so the first release uses a token. Create a
   granular access token that can read and write the packages of the organization and that works
   without a second factor, with a short expiry. Save it as the secret `NPM_TOKEN` in the `npm`
   environment.
3. After the first release, open each package's **Settings → Trusted publishing** and add GitHub
   Actions: organization `datafor-us`, repository `gulfo`, workflow `release.yml`, environment `npm`.
4. Delete the `NPM_TOKEN` secret and revoke the token.

To see what would be published, run `npm run pack` in `explorer/` after a build.

## If a publish fails

Rerun the failed job from the workflow run. `cargo publish --workspace` stops at a crate whose
version is already on crates.io. If `gulfo` was published but `gulfo-c` wasn't, publish the rest
by hand from the release tag: `cargo publish -p gulfo-c`. The npm job skips packages that are
published already. No registry lets you replace a published version, so fix the problem in a new
patch release.
