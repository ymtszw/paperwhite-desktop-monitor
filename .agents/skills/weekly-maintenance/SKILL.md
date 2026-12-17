---
name: weekly-maintenance
description: >-
  Run the weekly dependency update, quality gate verification, release build,
  resident daemon restart, and Cargo.lock commit/push workflow for
  paperwhite-desktop-monitor.
---

# Weekly Maintenance

Execute the weekly Cargo dependency update, full quality gate verification, release build, and resident daemon restart for `paperwhite-desktop-monitor`.

## Execution Invariants

- Run **one command per `run_command` call**. Never chain commands with `&&` or `;`, so each call matches pre-approved `access_grants`.
- Run `cargo clippy`, `cargo test`, and `cargo build` **sequentially** (wait for each to finish before starting the next) to prevent Cargo lock contention.
- Never commit or push if any quality gate check or build fails.

## Procedure

### 1. Check Repository State
1. `git --no-pager status -s`
2. `git pull --ff-only`

### 2. Update Dependencies
1. `cargo update`

### 3. Quality Gate Verification
Run each command individually in order and verify zero errors, warnings, or vulnerabilities:
1. `cargo fmt --check`
2. `cargo clippy --all-targets --all-features`
3. `cargo machete`
4. `cargo audit`
5. `cargo deny check`
6. `cargo test`

### 4. Release Build & Daemon Restart
Run only when dependencies were updated and all quality gate checks passed:
1. Stop the running daemon:
   `Stop-Process -Name paperwhite-desktop-monitor -Force -ErrorAction SilentlyContinue`
2. Build the release binary:
   `cargo build --release`
3. Start the detached resident daemon via WMI (preserving `CurrentDirectory` for `config.json` and `logs/`):
   `Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ CommandLine = "$PWD\target\release\paperwhite-desktop-monitor.exe"; CurrentDirectory = "$PWD" }`
4. Verify the running process:
   `Get-Process -Name paperwhite-desktop-monitor -ErrorAction SilentlyContinue | Select-Object Id, Path, StartTime`

### 5. Commit & Push (or Report Failure)
- Check `git --no-pager diff --stat`:
  - **If `Cargo.lock` changed and all checks passed**:
    1. `git add Cargo.lock`
    2. `git commit -m 'chore(deps): weekly cargo update'`
    3. `git push origin master`
  - **If no changes**: Report that no dependency updates were available.
- **On any failure** (Quality Gate, build, or daemon start, or breaking-change concern):
  1. Do **not** commit or push.
  2. If the daemon was stopped before a failed build, restart the existing release binary using the Step 4 `Invoke-CimMethod` command and verify with `Get-Process`.
  3. Report the exact failure cause in detail.
