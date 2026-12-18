// semantic-release configuration: the shared Camunda SDK base config (branch model and
// commit analysis) from @camunda8/sdk-infra, plus the Rust-specific steps.
//
//   - main       -> <next>.0.0-alpha.N prereleases (channel alpha)
//   - stable/N   -> N.x.y releases
// `fix`/`perf`/`revert` -> patch, `feat` -> minor, `!` in the header (`feat!:`) -> major
// (see the base config; a `BREAKING CHANGE:` footer does not count).
//
// Tag-only releases (camunda/sdk-infra#157): semantic-release commits nothing. It tags
// the commit version.yml tested and pushes only the tag, its note and the GitHub Release.
// The `vX.Y.Z` tag push triggers .github/workflows/release.yml, which stamps the version
// into the crates (scripts/set-release-version.sh), runs the test and API compatibility
// gates and publishes both crates to crates.io. Release notes live in GitHub Releases,
// so CHANGELOG.md is no longer updated.
const base = require('@camunda8/sdk-infra/configs/release.config.base.cjs');

module.exports = base._helpers.tagOnly({
  ...base,
  plugins: [
    ...base._helpers.plugins({ changelog: false }),
    [
      '@semantic-release/exec',
      {
        verifyReleaseCmd: 'bash scripts/verify-release-major.sh "${nextRelease.version}"',
      },
    ],
    [
      '@semantic-release/github',
      {
        successComment: false,
      },
    ],
  ],
});
