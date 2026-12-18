# Release signing

From v0.12.0, the release workflow publishes `SHA256SUMS`, which lists the four tarballs, on both release pages: [actual-cli](https://github.com/actual-software/actual-cli/releases) and the [actual-releases](https://github.com/actual-software/actual-releases/releases) mirror. Its last step signs that file and uploads `SHA256SUMS.minisig` to both pages, a few minutes after the pages appear. Releases from v0.12.0 to v0.18.0 were signed by hand afterwards, and releases through v0.11.0 don't carry either file.

The signing key is an Ed25519 key in Google Cloud KMS that nobody can view or export. The release workflow can ask KMS to sign with it, but only from `release.yml` running on a `v*` tag of this repository, in its `release-signing` environment (see [Who can sign](#who-can-sign)).

The public keys live in [`release-keys/`](../release-keys). Releases are signed with `primary.pub`'s key; `spare.pub` takes over if the primary is ever retired.

---

## Checking a download

You'll need [minisign](https://jedisct1.github.io/minisign/) (`brew install minisign`, or your package manager). Once the chosen release has been published and signed, fetch the tarball, `SHA256SUMS`, `SHA256SUMS.minisig` and the public key, then check the signature first and the checksum second. If the signature isn't available yet, wait for signing to finish. This example uses the first supported version:

```bash
TAG=v0.12.0
base=https://github.com/actual-software/actual-releases/releases/download/$TAG
for f in SHA256SUMS SHA256SUMS.minisig actual-darwin-arm64.tar.gz; do curl -fsSLO "$base/$f"; done
curl -fsSL -o actual-release.pub https://raw.githubusercontent.com/actual-software/actual-cli/main/release-keys/primary.pub

minisign -Vm SHA256SUMS -p actual-release.pub
shasum -a 256 --check --ignore-missing SHA256SUMS
```

If the signature's good, `minisign` prints `Signature and comment signature verified` and then the trusted comment. Make sure the comment names the tag you downloaded. An older release's signature still verifies. And if `minisign` reports a different key id, the spare key signed the release, so check against `spare.pub` instead.

[`actual self-update`](SELF_UPDATE.md) makes these same checks, against both keys, before it replaces a binary you downloaded by hand.

## The trusted comment

The trusted comment is signed too. On every release signature it has exactly three tab-separated fields, in this order, and changing any of them breaks the signature:

```
timestamp:<seconds since the Unix epoch>	file:SHA256SUMS	tag:<tag>
```

`tag:` holds the full tag, such as `tag:v0.12.0`. Code that reads the tag back should split the comment on tabs and compare the `tag:` field exactly. Searching it for a version string isn't enough.

## Signing a release

The release workflow's `Sign Release` job runs `release-sign` once both release pages are published. Google Cloud trusts the job through Workload Identity Federation, only for `release.yml` pushed as a `v*` tag of this repository and only in the `release-signing` environment, and the service account it becomes can sign with the primary key and nothing else. The job makes the same checks a person's run does (below), signs, and uploads `SHA256SUMS.minisig` to both pages.

If that job fails, the release stays on GitHub and in the Homebrew tap unsigned, and the job opens an issue saying so. npm doesn't get it: `Publish to npm` starts only once both release pages carry `SHA256SUMS.minisig`. Re-run the failed jobs, which runs `Sign Release` and then `Publish to npm`, or have one member of the signing group sign it by hand and then re-run `Publish to npm`.

### Signing by hand

One member of the signing group runs `release-sign` from a checkout of `main` (any member will do). Beyond a Rust toolchain, it only needs your own logins:

- `gcloud auth login` with your work account. Membership in the signing group is what lets that account sign with the primary key.
- `gh auth login` with write access to actual-cli and actual-releases, for the uploads.

```bash
cargo run -p release-sign -- release v0.12.0 --kms-key "projects/$PROJECT/locations/$LOCATION/keyRings/$KEY_RING/cryptoKeys/release-signing-primary/cryptoKeyVersions/1"
```

Maintainers will find the values of `$PROJECT`, `$LOCATION` and `$KEY_RING` in the team's internal docs. `--kms-key` can also come from `RELEASE_SIGN_KMS_KEY`. Before it asks KMS for anything, the tool checks three things:

1. that the tag resolves to a commit, and that exactly one push run of `release.yml` built that commit for that tag;
2. that the `SHA256SUMS` in that run's `release-assets` artifact matches every tarball the run built;
3. that the `SHA256SUMS` on each release page is byte for byte the run's copy, that every tarball on the page matches it, and that the page holds nothing else apart from an earlier `SHA256SUMS.minisig`.

Only then does it sign `SHA256SUMS`. It verifies the signature against the key in `release-keys/` it came from, writes `SHA256SUMS.minisig`, and uploads it to both release pages (replacing an earlier one, if there is one).

If a check fails, stop. It means something on a release page isn't what the release workflow built, and that needs explaining before anyone signs it. `--no-upload` runs every check and signs, but keeps the signature on your machine, and `--run <id>` picks the run when a tag's workflow ran more than once. Running the command again is safe; it's also how to finish when the upload to the second page failed.

Sign while the run's artifacts still exist. They're kept for the repository's artifact retention period, 90 days unless someone has changed it.

Maintainers will find the one-time setup of the signing keys, the audit of who signed what, and the steps for rotating to the spare key in the team's internal docs.

### A release that stopped partway

If `GitHub Releases` fails, for example because the mirror's token expired after the actual-cli page went up, fix the cause and use **Re-run failed jobs**. It reuses the files this run built: a page that's missing is created, a page that exists gets only the files it lacks (and is published if it was left as a draft), and nothing already on a page is replaced. Signing, Homebrew and npm then follow as usual. Close the "npm doesn't have <tag> yet" issue the failed run opened once npm has it.

Don't use **Re-run all jobs** once a release page exists. It builds the tarballs again, and if their bytes differ from what's on a page, the job stops instead of publishing. It also stops if a page holds a different file, a signature next to missing files, or a file GitHub has no checksum for, or if the tag has two releases. It checks both pages before it writes to either, so it changes nothing, and the error names the repository and what's wrong. Then:

- An upload that didn't finish: the error gives the command that deletes that one file. Run it and re-run the failed jobs.
- Two releases for one tag: the error lists their ids. Find the draft (`gh api repos/<repo>/releases/<id> --jq .draft`), delete it by id (`gh api -X DELETE repos/<repo>/releases/<id>`), and re-run the failed jobs. `gh release delete <tag>` can't choose between two releases with the same tag.
- Anything else, if nothing has been signed and Homebrew and npm don't have the release yet: on both actual-cli and actual-releases, delete the release page if its files differ from the run you'll re-run (`gh release delete <tag> --repo <repo>`, which keeps the tag), then re-run that run's failed jobs.
- Otherwise leave the pages as they are and fix forward with a new release, as below.

### A bad release

`actual update --auto` upgrades installs to npm's `latest` at their next session start, from 0.19.2 on (0.19.1 and earlier look once a day), and Homebrew and hand-downloaded copies read npm's `latest` too. To stop a bad release:

1. Point `latest` back at the previous release: `npm dist-tag add @actualai/actual@<previous> latest`. This stops automatic upgrades on every channel.
2. Revert the `actual <version>` commit in [actual-software/homebrew-actual](https://github.com/actual-software/homebrew-actual), so `brew install` and `brew upgrade` stop getting it.
3. Mark the previous release as latest on [actual-releases](https://github.com/actual-software/actual-releases/releases), which the install instructions download from: `gh release edit v<previous> --repo actual-software/actual-releases --latest`.
4. Fix forward with a new release. `actual` never downgrades, so copies already upgraded stay on the bad release until then.

### Who can sign

Until v0.18.0, nothing in GitHub could make a signature: only a person in the signing group could, after checking what the workflow published. Now the release workflow signs too, so the signature shows that `release.yml`, as committed at a `v*` tag, built and published the release. Whoever can get a changed `release.yml` to run on a `v*` tag can sign what they like.

Three things stand in the way:
- The "Release Tags" ruleset lets only the release GitHub App create `v*` tags.
- The App's key is a secret of the `release-tag` environment, which only runs on `main`, so a workflow on another branch can't read it.
- Every workflow on `main` and `release.yml` itself need a code owner's review ([`.github/CODEOWNERS`](../.github/CODEOWNERS)).

So signing a release of your own takes a code owner's approval, or admin rights on this repository, which can change the environment and the rulesets. The signature still catches a tarball or `SHA256SUMS` changed on a release page after the run, since nothing outside a release run can sign.

## Plugin releases

`release-sign` also signs releases of the [Actual.AI Plugin](https://github.com/actual-software/actual-plugin). Add `--product plugin` and name the plugin's own Cloud KMS key, whose key ring maintainers will find in the team's internal docs:

```bash
cargo run -p release-sign -- release v3.8.0 --product plugin --kms-key "projects/$PROJECT/locations/$LOCATION/keyRings/$PLUGIN_KEY_RING/cryptoKeys/release-signing-primary/cryptoKeyVersions/1"
```

It makes the same three checks against actual-plugin's release run and its one release page, verifies the signature against the keys in [`release-keys/plugin/`](../release-keys/plugin), and uploads it to that page, so `gh auth login` needs write access to actual-plugin. The two products never share a key, so a plugin signature doesn't verify as a CLI release, and the reverse. Without `--product`, the tool signs an actual-cli release.

## How the signature is made

A minisign signature in the prehashed format holds two Ed25519 signatures: one over the BLAKE2b-512 digest of `SHA256SUMS`, and one over that signature followed by the trusted comment. Cloud KMS signs the exact bytes it's given (PureEdDSA), so `release-sign` makes two `asymmetricSign` calls and assembles the file. The 8-byte key id isn't covered by either signature: the tool attaches the id of whichever committed key the signature verifies against, checking it with the [minisign-verify](https://crates.io/crates/minisign-verify) crate. The tool's tests make the same file with a local Ed25519 key and check it with stock `minisign -V` and with minisign-verify. No test calls Cloud KMS.
