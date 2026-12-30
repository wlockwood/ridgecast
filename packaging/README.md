# Release packaging

For a standard release, use [`Release-RidgeCast.ps1`](Release-RidgeCast.ps1).
The `windows/` directory contains supporting scripts, specialized tools, and tests.

The Windows release artifact is self-contained. Point-cloud parsing (LAZ/EPT) is handled natively in Rust using `las` and `laz` crates, so no external PDAL or Conda dependencies are needed.

## The `package-windows` job

Runs for version tags and manual workflow dispatches. It:

1. explicitly builds matching `ridgecast.exe`, `ridgecast-mcp.exe` and `ridgecast-cli.exe` packages in release mode with locked dependencies;
2. stages the application, supporting files, and approved documentation pages and assets;
3. creates a portable ZIP and a SHA-256 checksum;
4. compiles a per-user Inno Setup installer and its checksum.

`Build-RidgeCastInstaller.ps1` requires Inno Setup 6 and the complete staged
desktop/MCP/CLI/documentation payload. It uses a stable application identity,
`PrivilegesRequired=lowest`, a writable user workspace, Start Menu shortcuts and
uninstall registration. Upgrade/uninstall preserve projects, preferences and
caches; portable ZIP staging remains independent. Supply `-IncludeInstaller`
to the local pipeline or publisher, with `-InstallerCompilerPath` when needed.
Publisher Authenticode signing also signs/verifies the installer before hashing.
The compiler fixture regression is `tests/Test-BuildRidgeCastInstaller.ps1`;
installation/upgrade smoke tests should also run in a disposable nonadmin account.

## Signed update manifests

Automatic updating is disabled when the application has no approved trust key.
An operator builds with `RIDGECAST_RELEASE_PUBLIC_KEY_HEX` set to the trusted
32-byte Ed25519 public key in hexadecimal. Private signing material stays outside
source. Pass `-ReleaseSigningKeyPath` (DER PKCS#8) and `-ReleasePublicKeyHex` to
the pipeline/publisher to pin that public key into the build and produce
`RidgeCast-update-manifest.json` with `ridgecast-release-manifest.exe`.

The signed schema binds semantic version, Windows x64 platform, exact repository
asset URL/name, SHA-256, byte count and notes. The signing utility verifies its
signature and rejects a private/public key mismatch. Payload checksums remain
useful for manual downloads; automatic installation also requires authentication.
Keep the private key in the release signing environment, never the checkout.
Rotate trust through a manually verified application release containing the new
public key; a release feed cannot replace the application's key. Do not enable
production updating with a test key.

## Building a release locally

`Invoke-RidgeCastPipeline.ps1` runs the whole pipeline on a workstation without
touching GitHub. **Without `-NoIncrement`, it edits tracked version files before
the quality gates run.** For a rehearsal at the current version, use:

```powershell
./packaging/windows/Invoke-RidgeCastPipeline.ps1 -NoIncrement
```

It checks the documentation links, formatting, clippy, and the test suite, then
builds `ridgecast.exe`, `ridgecast-mcp.exe` and `ridgecast-cli.exe` with the locked dependency set,
stages them alongside the approved documentation, and writes a ZIP plus a
SHA-256 checksum to `target/package`.
By default, each run increments the minor revision (third portion, `0.0.x`) in
`Cargo.toml`. Pass `-IncrementMinor` to increment the minor version (second
portion, `0.x.0`) and reset the revision to zero, `-Version` to specify an
exact version, or `-NoIncrement` to package the current version without bumping.

A version change updates the desktop, engine, MCP and CLI manifests and their entries in `Cargo.lock`. The script
does not require a clean Git tree and does not revert the bump if verification
or packaging later fails. Start from a known working tree, inspect `git diff`
after the run, and retain or revert only the intended version edits. Review and
commit a release's version change before publishing its corresponding tag;
rerun with `-NoIncrement` when packaging that committed version. `-NoIncrement`
does not make the output-directory replacement behavior of `-Force` harmless.
`-Force` replaces an existing output directory. Close RidgeCast before running
it: a running instance holds the executable open, and the script stops early
rather than failing the build after the gates have run.

Like CI, the default test run skips tests marked ignored, including tests that
need network access or staged data. `-IncludeNetworkTests` includes all ignored
tests, so check their individual prerequisites before using it. `-SkipVerification`
builds and packages without the quality gates, which is for rehearsing the
packaging steps rather than for an artifact you intend to distribute.

The pipeline writes `RidgeCast-<version>-windows-x64.zip` and a matching
`.zip.sha256` file in `target/package`. The publisher attaches both to the
GitHub Release. To check a downloaded or locally built ZIP in PowerShell,
replace `<version>` with the archive's version:

```powershell
$zip = 'target/package/RidgeCast-<version>-windows-x64.zip'
$expected = ((Get-Content -LiteralPath "$zip.sha256" -Raw) -split '\s+')[0]
$actual = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
if ($actual -ine $expected) { throw 'RidgeCast ZIP checksum mismatch' }
```

The checksum confirms the ZIP matches its accompanying checksum file. It does
not establish which source commit produced it or who published it.

## Publishing source and releases

Publish RidgeCast's reviewed source checkout to
[`wlockwood/ridgecast`](https://github.com/wlockwood/ridgecast) under
`GPL-3.0-only`; see [LICENSE](../LICENSE). Third-party components retain their
own terms in [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md).
`publish = false` in the Cargo manifests disables crates.io publication only.

### Standard stable release

Use Release v2 for an unsigned stable Windows release. Prepare matching desktop, engine, MCP and CLI package versions, `docs/releases/X.Y.Z.md`, and [the website snapshot](../website/README.md#release-pipeline-v2)
in the source for the tag. Commit the reviewed source changes in your working
checkout. Run the publishing command from PowerShell 7.2 or newer.

```powershell
./packaging/Release-RidgeCast.ps1 -Tag vX.Y.Z -Title 'Terrain and Network Planning'
```

Supply a nonempty release title. Add `-CheckOnly` to run local
candidate verification without pushing or dispatching. On Windows x64, the
secret check downloads a pinned, SHA-256-verified Gitleaks release if Gitleaks
is absent from PATH. Gitleaks 8.30 or newer on PATH allows offline scanning.

The command creates a fresh public checkout from committed files and retains it
in the system temporary directory for inspection or recovery. It prints the
source commit and snapshot diff; uncommitted and ignored files are excluded.
The private checkout's history is not merged or pushed. Before the push, the
release command checks the live public ancestry and scans
the committed source and newly public history. Candidate checks use an isolated
checkout of the exact commit. After those checks pass, the command atomically
pushes the commit and its new tag, then dispatches Release v2. A read-only job
builds the release and a separate job publishes the installer, portable ZIP,
desktop, MCP and CLI executables, checksums, and documentation ZIP. The Website
workflow runs after publication. Verify both runs and the Install page.

### Original transition from the documentation-only repository

The transition has already occurred. The standard release command now uses the
snapshot helper for subsequent releases as well.

Use a separate checkout whose first source commit is a child of the verified
public `main` tip. Review the public documentation, existing release tags and
assets, and Pages configuration first. Recover any public-only pages you want
in the new source tree before committing the reviewed source in the private
checkout.

```powershell
./packaging/windows/New-RidgeCastPublicSourceSnapshot.ps1 -Destination ../ridgecast-public-source
Set-Location ../ridgecast-public-source
git log --oneline origin/main..HEAD
git diff --stat origin/main HEAD
```

The helper reads the committed Git tree, omits internal plans, review logs, local
trailer production files and the private Waev prototype, and creates and scans
one local commit. It leaves the private checkout and
remote refs untouched. Review the exact diff, source archive, and staged
downloads from this checkout before publication. From its `website/`
directory, run `npm ci`, `npm run test:content`, `npm run check`,
`npm run build`, and `npm run check:links`. Then use the stable or signed
publisher from the new checkout to push only `main` and the new release tag.
Keep the original release tags and their assets. A public branch, tag, or pull
request can expose its entire new ancestry.

### Review public changes before making a snapshot

Compare the current public `main` with the proposed source. Review edits to
files present on both sides by hand, including workflow steps. The helper
stops before committing any unreviewed removal. Carry a missing contribution
forward or commit a decision in [public-path-dispositions.tsv](windows/public-path-dispositions.tsv).
Each line contains three tab-separated fields with no header. Use the public
blob ID from `git rev-parse origin/main:path` after refreshing the public ref,
the exact public path, and the new path in the snapshot. Use `DELETE` as the
third field only for an intentional removal. A changed public blob or missing
destination needs another review. Retire old rows after the public transition.

The inventory for public tip `6f16a73d` records the engine migration. Every
removed path has a replacement. For that comparison we retained the following
public contributions.

- The installer and release workflow corrections from `d6850b01` remain in
  the Windows jobs together with CLI packaging.
- The macOS build, memory reporting, Unix symlink test, platform tolerances
  and CI test fixes through `f0fa094e` follow their modules into the engine
  and desktop tests. The temporary digest diagnostics stay removed.
- The Linux and Apple silicon packaging from `6f16a73d` includes the CLI,
  tutorial network and offline guides. See [Linux and macOS CI artifacts](#linux-and-macos-ci-artifacts).

Run `pwsh -NoProfile -File packaging/windows/tests/Test-SourcePublication.ps1`
with Gitleaks 8.30 or newer available. The fixture uses local Git repositories.
The default Waev tests use a synthetic directional sample. The ignored offline
benchmark takes an authorized dataset via `WAEV_DATASET` and matching terrain
via `WAEV_TERRAIN_CACHE`.

Use a GitHub tag ruleset that restricts updates and deletions of release tags
matching `v*`. The publishers recheck the tag just before they publish the
draft. The ruleset protects the tag during and after publication.

The first source push can trigger [the Website workflow](../.github/workflows/website.yml).
Configure GitHub **Settings → Pages → Source** as **GitHub Actions** and verify
the legacy documentation URLs and existing download links after deployment.

### Signed or manual release

Use the local publisher for Authenticode signing, [signed update manifests](#signed-update-manifests),
or a manual release such as a prerelease. Commit the release source, versioned
notes, and website snapshot first. Authenticate with GitHub CLI and use a new
tag matching the committed package versions.

```powershell
gh auth login
gh auth setup-git
./packaging/windows/Publish-RidgeCastRelease.ps1 -Tag v0.5.0
```

The publisher runs the source and history checks before the push. It builds
the desktop, MCP and CLI executables from the exact checked commit with locked dependencies,
retains the application, ZIP, checksum, and documentation ZIP in
`target/package/<tag>`, then rechecks that the source branch and commit have
not changed. A normal atomic push publishes the captured source commit and tag
together; divergence or a conflicting tag stops publication. It then creates a
GitHub release using that verified tag. GitHub's source archives correspond to
the tagged source commit. A local annotated or signed tag is preserved if it
points to the built commit. Existing remote tags are rejected, never replaced.

Release assets include `ridgecast.exe`, `ridgecast-mcp.exe`, `ridgecast-cli.exe`, the Windows ZIP,
its SHA-256 checksum, and the documentation ZIP. The archives include the GPL
license, third-party notices, the approved website documentation pages and images,
LiDAR catalog reference files,
four standalone WorldPop helpers, and the first-network tutorial's four Radio
Mobile sample files. `-IncludeInstaller` adds the installer and checksum.
Check the local links in both staged layouts with
`pwsh -NoProfile -File packaging/windows/tests/Test-DocumentationLinks.ps1`.

Use `-NotesFile` for reviewed custom highlights, `-Prerelease` for preview
versions, or `-Repository` to choose another destination whose origin matches.
The publisher retains the release notes as `release-notes.md` in the local
package.
For a stable release, dispatch the Website workflow on `main` after verifying
the published assets. The site reads the latest stable release when it builds.

### Rehearse or recover

For local packaging without GitHub access, use `-SkipPublish`. This builds and
packages the current files, requires neither Git nor GitHub CLI, and does not
enforce a clean source checkout. A rehearsal is not a published release.

```powershell
./packaging/windows/Publish-RidgeCastRelease.ps1 -Tag v0.5.0 -SkipPublish
./packaging/windows/Publish-RidgeCastRelease.ps1 `
  -Tag v0.5.0 -OutputDirectory target/package/v0.5.0-publish
```

Existing output directories are preserved and never overwritten, so select a
fresh `-OutputDirectory` for another attempt. If publication fails after the
atomic push, the branch and tag remain published; if release creation or upload
fails, inspect GitHub for an incomplete draft. Complete the release manually
using the retained local assets and verify the tag still targets the build
commit. For Release v2, a fresh dispatch can use the original tag and commit
while `main` still points to that commit. If `main` has advanced, rerun the
original workflow run if one exists, or recover from the verified tag and
retained or rebuilt assets. The publishers reject an existing remote tag on a
new release attempt.

## Linux and macOS CI artifacts

The manual and tag jobs in `.github/workflows/ci.yml` run
`unix/New-RidgeCastUnixPackage.ps1` with an explicit platform, desktop, MCP
and CLI executable paths, and an output directory. The archive includes
the tutorial network, notices and the website manifest's offline pages.
Each job verifies the SHA-256 file, extracts into a separate directory and
runs all three programs with `--version`. These artifacts stay in CI.
Release v2 publishes Windows assets only.

Run `pwsh -NoProfile -File packaging/unix/tests/Test-NewRidgeCastUnixPackage.ps1`
to check archive layout, checksum and staging with stand-in binaries.
