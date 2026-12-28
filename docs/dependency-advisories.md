# Dependency advisories

`.github/workflows/advisories.yml` checks the committed lockfiles against published security advisories on every pull request and push to `main`. It complements Dependabot (`.github/dependabot.yml`): Dependabot proposes version updates, this check reports advisories for the versions the lockfiles resolve today. The workflow does not modify a lockfile or upgrade a dependency.

| Job | Lockfile | Tool | Advisory source |
|---|---|---|---|
| `pnpm-lock.yaml advisories` | `pnpm-lock.yaml` | `pnpm audit --json` | npm registry bulk advisory endpoint (GitHub Advisory Database, `GHSA-…`) |
| `src-tauri/Cargo.lock advisories` | `src-tauri/Cargo.lock` | `cargo audit --json` | RustSec advisory database (`RUSTSEC-…`) |

Both jobs run with `contents: read` and a checkout without persisted credentials. `scripts/check-advisories.mjs` evaluates each JSON report against the policy below.

## Severity threshold

- pnpm: the check covers `dependencies`, `devDependencies` and `optionalDependencies`. An advisory with severity `high` or `critical` fails the job. `moderate`, `low` and `info` advisories are printed as notices and do not fail.
- Cargo: every RustSec vulnerability fails the job, whatever its CVSS. RustSec advisories do not always carry a CVSS score, so a score threshold would silently pass an unscored advisory. Informational warnings (`unmaintained`, `unsound`, `notice`, `yanked`) are printed as notices and do not fail. A warning does not name an exploitable flaw. A warning can also come from a crate that Tauri pulls in transitively (for example, its Linux GTK3 bindings), where this repository has no direct fix.

## Outcomes

| Exit code | Result | Meaning |
|---|---|---|
| 0 | `clean` | The report parsed, it covered at least 1 dependency, and no advisory at or above the threshold remains after exceptions. |
| 1 | `violation` | At least 1 advisory at or above the threshold has no active exception. Each one is printed as `::error::<ecosystem> advisory <ID> <package>@<version> [<severity>] <title>`. |
| 2 | `unavailable` | The lookup failed or the report cannot be trusted: a registry or database error, an empty or malformed report, a report that scanned 0 dependencies, an unexpected tool exit, or an incomplete vulnerability list. An invalid exception file also exits 2. |

The checker compares the pnpm summary with the number of advisories at each severity before applying exceptions. An advisory counts once even when it lists several affected versions or dependency paths.

An unavailable lookup is never reported as clean. Rerun the job when the cause was a transient registry or network error.

## Exceptions

An exception lets a known advisory pass while a fix is pending. Add it to `.github/advisory-exceptions.json`:

```json
{
  "exceptions": [
    {
      "ecosystem": "pnpm",
      "id": "GHSA-xxxx-xxxx-xxxx",
      "package": "vite",
      "reason": "Dev server only; the advisory does not affect the shipped app.",
      "issue": "https://github.com/azyu/transnovel/issues/123",
      "expires": "2027-01-31"
    }
  ]
}
```

- Every field is required. `ecosystem` is `pnpm` or `cargo`, and `id` is the advisory identifier the job printed (`GHSA-…` for pnpm, `RUSTSEC-…` for Cargo).
- An exception matches 1 advisory in 1 package. It does not cover other advisories or other packages.
- `issue` links the GitHub Issue that tracks the fix or the decision to accept the risk.
- `expires` is at most 90 days after the day the job runs. The exception applies through that date, and the advisory fails again the day after. Renew an exception only with a new reason in the tracking issue.
- The job warns about an exception that matched nothing. Remove it in the next change.
- Prefer an upgrade or a lockfile update over an exception. Do not use tool-level ignore flags (`pnpm audit --ignore`, `cargo audit --ignore`, `audit.toml`), because they hide the advisory from the report.

## Local checks

```bash
node --test scripts/check-advisories.test.mjs
report_dir=$(mktemp -d)
pnpm audit --json > "$report_dir/pnpm.json"
node scripts/check-advisories.mjs pnpm "$report_dir/pnpm.json" "$?"
cargo audit --file src-tauri/Cargo.lock --json > "$report_dir/cargo.json"
node scripts/check-advisories.mjs cargo "$report_dir/cargo.json" "$?"
```

The pnpm audit queries the npm registry. `cargo audit` needs `cargo install cargo-audit --locked` and fetches the RustSec database from GitHub.
