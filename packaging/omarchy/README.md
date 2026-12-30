# avb-endpointd in Omarchy

Omarchy ships packages from its own repository,
[omacom/omarchy-pkgs](https://github.com/omacom/omarchy-pkgs), where each
has a recipe under `pkgbuilds/`. Its menu lists them, beside Arch's own,
under Install > Package. avb-endpointd isn't there yet.

## The first request

It is sent only once this repository's owner approves it.

1. Omarchy says it curates its packages, and asks not to be sent apps
   nobody requested without a clear use on Omarchy. Ask in an issue there
   first.
2. gptpd, which avb-endpointd depends on, goes in before it, in a pull
   request of its own.
3. Run the Omarchy workflow by hand with the version. It writes the recipe
   as the `omarchy-recipe` artifact and checks it with Omarchy's own tests.
   It sends nothing.
4. Follow "Add a new package" in Omarchy's README with that recipe.
   `bin/release-owners avb-endpointd`, on Arch, adds the line
   `release/owners.json` needs.
5. A maintainer starts the builds and merges the pull request. It reaches
   Omarchy's edge channel first, and stable when they next promote it.

## Updates

Once Omarchy has the package, publishing a release here is all an update
takes, and nobody is asked again. Omarchy's updater reads this repository's
published releases, where the `watch` in [package.json](package.json) says,
and opens and merges the update once it builds. It ignores drafts and
prereleases.

It changes only the version and the checksum. When the PKGBUILD or its
install script changed in any other way, such as in a new dependency, run
the workflow with the new tag while its release is still a draft. If it
fails with "needs a pull request", open one there with the new recipe.
