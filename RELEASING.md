# Releasing

Releases are made by [Release Please](https://github.com/googleapis/release-please) and
`.github/workflows/release.yml`.

1. Every push to `main` updates an open release PR. It bumps the version in `Cargo.toml` and of the
   workspace crates in `Cargo.lock`, and adds the conventional commits since the last release to
   `CHANGELOG.md`. The Python package takes its version from `Cargo.toml`.
2. Merging the release PR tags the release (`v0.2.0`) and creates the GitHub release. The workflow
   then builds the wheels and sdist (`wheels.yml`). If they all build, it publishes:
   - the `gulfo` and `gulfo-c` crates to crates.io (`gulfo-py` isn't published);
   - the `gulfo` wheels and sdist to PyPI;
   - the wheels and sdist as assets of the GitHub release.

The `gulfo-reference` package in `reference/` isn't released.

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
- **Settings → Environments:** create `pypi` and `crates-io`. Adding yourself as a required
  reviewer to each makes every publish wait for your approval.
- **Optional, so CI runs on release PRs:** PRs opened with the default `GITHUB_TOKEN` don't trigger
  other workflows. Create a fine-grained personal access token for this repository with *Contents*,
  *Pull requests* and *Issues* set to read and write. Save it as the repository secret
  `RELEASE_PLEASE_TOKEN`. Without it, you can still run CI on the release PR by closing and
  reopening the PR.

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

## If a publish fails

Rerun the failed job from the workflow run. `cargo publish --workspace` stops at a crate whose
version is already on crates.io. If `gulfo` was published but `gulfo-c` wasn't, publish the rest
by hand from the release tag: `cargo publish -p gulfo-c`. Neither registry lets you replace a
published version, so fix the problem in a new patch release.
