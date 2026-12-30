# avb-endpointd in the AUR

People on Omarchy add apps after installation from its menu, under
Install > AUR, which lists the
[Arch User Repository](https://aur.archlinux.org). Other Arch systems
reach it with an AUR helper such as yay.

## Each release

Publishing an avb-endpointd release starts the AUR workflow. It takes the
release's PKGBUILD, checks its source, writes `.SRCINFO` and shows what
would change in the AUR. Then it waits for approval in the `aur`
environment. Approved, it pushes to the AUR, where the version is public
at once. Rejected, nothing is sent.

The run ends without asking, with a warning, while the environment has no
required reviewers, the AUR has no gptpd, or the AUR has the same recipe
already. Run the workflow by hand with a version to try again.

## Setting up

1. Get an AUR account. Arch closed registration in 2026 and had set no date
   for opening it again by December.
2. Make an SSH key for this alone, with no passphrase, and add its public
   half to the AUR account.
3. In this repository's settings, under Environments, make `aur`. Turn on
   Required reviewers, with whoever approves submissions, and add the
   private key as the environment secret `AUR_SSH_KEY`. Leave "Prevent
   self-review" off if that person also publishes the releases.
4. Put gptpd in the AUR first, from the PKGBUILD in its own releases:
   avb-endpointd depends on it, and Arch doesn't carry it.

`known_hosts` holds the AUR's host key, whose fingerprint is on the AUR's
front page.
