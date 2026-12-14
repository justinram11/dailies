#!/usr/bin/env bash
# Local CI (P1-T7) for macOS/Linux/Git Bash: the same checks as scripts/ci.ps1.
#   scripts/ci.sh [--skip-rust] [--skip-frontend]
# Optional env: DAILIES_FIXTURES (card copy), DAILIES_LLAMA_TEST_MODEL (small GGUF).
set -u
cd "$(dirname "$0")/.."

skip_rust=0
skip_frontend=0
for a in "$@"; do
  case "$a" in
    --skip-rust) skip_rust=1 ;;
    --skip-frontend) skip_frontend=1 ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done

# Common install locations, in case this shell predates the installs.
export PATH="$HOME/.cargo/bin:$PATH"

summary=()
failed=0
step() {
  local name="$1"; shift
  printf '\n==> %s\n' "$name"
  local t0=$SECONDS
  if "$@"; then
    summary+=("pass  $name ($((SECONDS - t0)) s)")
  else
    summary+=("FAIL  $name ($((SECONDS - t0)) s)")
    failed=1
  fi
}

if [ "$skip_frontend" = 0 ]; then
  step "pnpm install" pnpm -C app install --frozen-lockfile
  step "typecheck" pnpm -C app typecheck
  step "eslint" pnpm -C app lint
  step "prettier --check" pnpm -C app format:check
  step "app tests" pnpm -C app test
  # Both bundles; the phone one (app/dist-mobile) is embedded by dailies-service (P12-T4).
  step "vite build" pnpm -C app build
fi
if [ "$skip_rust" = 0 ]; then
  step "cargo fmt --check" cargo fmt --all -- --check
  step "cargo clippy -D warnings" cargo clippy --workspace --all-targets --locked -- -D warnings
  step "cargo test" cargo test --workspace --locked
fi

printf '\n'
printf '%s\n' "${summary[@]}"
if [ "$failed" = 1 ]; then exit 1; fi
echo "CI passed."
