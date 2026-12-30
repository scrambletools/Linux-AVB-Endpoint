# avb-endpointd in Omarchy

Omarchy ships packages from its own repository,
[omacom/omarchy-pkgs](https://github.com/omacom/omarchy-pkgs), where each
has a recipe under `pkgbuilds/`. Its menu lists them, beside Arch's own,
under Install > Package. A recipe goes in once, by pull request.
From then on Omarchy's updater looks for new versions by itself, where the
`watch` in [package.json](package.json) says, and opens and merges the
update once it builds.

That watch follows this repository's `omarchy-v*` tags, not its releases,
so no version reaches Omarchy until a person approves it. Never push such
a tag by hand.

The Omarchy workflow is switched off for now: publishing a release doesn't
start it, only a run by hand does. To switch it on, add this under `on:` in
`.github/workflows/omarchy.yml`:

```yaml
  release:
    types: [published]
```

## Setting up

In the repository's settings, under Environments, make one named `omarchy`
and turn on Required reviewers, with whoever approves submissions. Leave
"Prevent self-review" off if that person also publishes the releases. The
workflow stops if the environment has no reviewers.

## Each release

Once switched on, publishing an avb-endpointd release starts the Omarchy
workflow. It writes
the recipe for the release, as the `omarchy-recipe` artifact, checks it
with Omarchy's own tests, and compares it with the one Omarchy has:

- **same**, but for the version and checksum: the run waits for approval.
  Approved, it tags the version `omarchy-v*`, and Omarchy's updater takes
  it from there. Rejected, nothing is sent.
- **changed**: the PKGBUILD, its install script or `package.json` differ in
  more than that, such as in a new dependency. The updater never takes
  those, so the run fails. Open a pull request there with the new recipe,
  and run the workflow again once it is merged.
- **missing**: Omarchy doesn't have the package yet, and the run ends.

## The first submission

- Omarchy says it curates its packages, and asks not to be sent apps nobody
  requested without a clear use on Omarchy. Ask in an issue there first.
- gptpd, which avb-endpointd depends on, goes in before it, in a pull
  request of its own.
- Run the workflow by hand with the version, and approve it, so that the
  tag the watch looks for is there.
- Follow "Add a new package" in Omarchy's README, with the recipe from the
  `omarchy-recipe` artifact. `bin/release-owners avb-endpointd`, on Arch,
  adds the line `release/owners.json` needs.
- A maintainer starts the builds and merges the pull request. It reaches
  Omarchy's edge channel first, and stable when they next promote it.
