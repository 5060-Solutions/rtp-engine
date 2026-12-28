# Publishing rtp-engine

A published, stable GitHub release in [5060-Solutions/rtp-engine](https://github.com/5060-Solutions/rtp-engine/releases) triggers [the publishing workflow](.github/workflows/publish.yml). A branch push, a tag alone, a draft, a prerelease or an application release does not publish this crate.

## Resolve the Opus dependency before tagging

The FEC branch uses a Git revision. Cargo removes Git sources when publishing.
Upstream 0.3.2 includes FEC but lacks encoder complexity, bandwidth limits and
packet duration inspection. Substituting that version
would break consumers. Keep the pin for application builds until a compatible
registry release exists.

Prefer a compatible upstream release. To evaluate a separately named fork,
run `python3 scripts/stage-opus.py "$(mktemp -d)/rtp-engine-opus"` with Python
3.11 or newer. This exports the pinned library, README and BSD license, runs
the doctests and verifies a local package. It never uploads anything. The
package name and version are candidates only.

If the fork is approved and published, replace the Git dependency with
`kodecs-opus = { package = "rtp-engine-opus", version = "=0.3.2", optional = true }`
using the actual released version. Update CI's package name checks and remove
the staging step. Regenerate the lockfile, rerun both Opus backends, and verify
`cargo package --locked` from a clean checkout before tagging.

## Prepare the version

1. Review the public API and pick the next version. Before 1.0, increase the minor version for breaking changes. Update the package version in Cargo.toml, the root entry in Cargo.lock, the README examples and the changelog.
2. Run the checks below with the proposed tag. Install the native dependencies listed in the build instructions first.
3. Merge the tested changes to main. Publish a GitHub release against that exact commit, using a tag of the form `vX.Y.Z` and notes describing API changes. The tag must match the manifest and lockfile.
4. Check the Actions run, [crates.io](https://crates.io/crates/rtp-engine) and [docs.rs](https://docs.rs/rtp-engine). Confirm a clean consumer can resolve the released version. Git dependencies in downstream applications still follow their own revisions.

```sh
python3 scripts/check-release.py v0.2.0
./scripts/fetch-g729-vectors.sh
cargo test --locked --all-features
cargo publish --dry-run --locked --registry crates-io
```

## Publisher identity

The crate owner configures [crates.io Trusted Publishing](https://crates.io/docs/trusted-publishing) for the exact tuple below. The GitHub deployment environment accepts version tags only. Never put a personal Cargo token in the repository.

| Field | Value |
|---|---|
| Crate | `rtp-engine` |
| GitHub repository | `5060-Solutions/rtp-engine` |
| Workflow filename | `publish.yml` |
| GitHub environment | `crates-io` |

The first job checks the tag and commit, runs the tests and verifies the packaged crate. The second job checks out the same commit and requests a temporary token immediately before uploading. Only this job can request an OIDC token. The authentication action revokes it at the end of the job.

If publication fails, first check the version on crates.io. If it has already appeared, confirm its source commit before doing anything else. If it is absent, fix any infrastructure or authentication issue and rerun the original workflow. A published version cannot be overwritten. Fix source defects in a new version.
