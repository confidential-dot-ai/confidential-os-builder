#!/usr/bin/env bash

set -euo pipefail

TEST_SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
readonly TEST_SCRIPT_DIR
readonly GATE="$TEST_SCRIPT_DIR/../diagnostic-source-gate"

fail() {
  echo "test-diagnostic-source-gate: $*" >&2
  exit 1
}

test_dir=$(mktemp -d "${TMPDIR:-/tmp}/test-diagnostic-source-gate.XXXXXXXX")
trap 'rm -rf "$test_dir"' EXIT

repo="$test_dir/repo"
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
git_in() {
  git -C "$repo" -c user.name=test -c user.email=test@example.invalid -c commit.gpgsign=false "$@"
}
git init -q -b main "$repo"
git_in commit -q --allow-empty -m base
base=$(git_in rev-parse HEAD)
git_in checkout -q -b topic
git_in commit -q --allow-empty -m topic
topic=$(git_in rev-parse HEAD)
git_in checkout -q main
mkdir -p "$repo/.github/scripts"
grep -v 'dispatch from a branch' "$GATE" >"$repo/.github/scripts/diagnostic-source-gate"
git_in add .github
git_in commit -q -m tag-permissive
permissive=$(git_in rev-parse HEAD)
cp "$GATE" "$repo/.github/scripts/diagnostic-source-gate"
git_in commit -q -am gated
gated=$(git_in rev-parse HEAD)
git_in commit -q --allow-empty -m head
head=$(git_in rev-parse HEAD)
readonly unknown=0123456789abcdef0123456789abcdef01234567

# A stand-in for `gh api` that serves the origin run from a fixture.
mkdir "$test_dir/bin"
cat >"$test_dir/bin/gh" <<'GH'
#!/usr/bin/env bash
[ "$1 $2" = "api repos/$GITHUB_REPOSITORY/actions/runs/$ARTIFACT_RUN_ID" ] || { echo "unexpected gh call: $*" >&2; exit 2; }
cat "$ORIGIN_RUN_FIXTURE"
GH
chmod +x "$test_dir/bin/gh"

origin_run() {
  local branch=$1 event=$2 repository=$3 revision=${4-$gated}
  printf '{"head_branch":"%s","head_sha":"%s","event":"%s","head_repository":{"full_name":"%s"}}\n' \
    "$branch" "$revision" "$event" "$repository" >"$test_dir/origin.json"
}

case_number=0
run_gate() {
  local ref=$1 source=$2 artifact=$3
  case_number=$((case_number + 1))
  (
    cd "$repo"
    PATH="$test_dir/bin:$PATH" \
      DEFAULT_BRANCH=${DEFAULT-main} \
      GITHUB_REF=$ref \
      GITHUB_REPOSITORY=owner/repo \
      SOURCE_REVISION=$source \
      WORKFLOW_REVISION=$head \
      ARTIFACT_RUN_ID=$artifact \
      ORIGIN_RUN_FIXTURE="$test_dir/origin.json" \
      bash "$GATE"
  ) >"$test_dir/case-$case_number.out" 2>&1
}

expect_pass() {
  run_gate "$@" || {
    cat "$test_dir/case-$case_number.out" >&2
    fail "case $case_number ($*) should pass"
  }
}

expect_refusal() {
  local message=$1
  shift
  if run_gate "$@"; then
    fail "case $case_number ($*) should be refused"
  fi
  grep -q -- "$message" "$test_dir/case-$case_number.out" || {
    cat "$test_dir/case-$case_number.out" >&2
    fail "case $case_number ($*) did not report: $message"
  }
}

expect_pass refs/heads/main "$base" ''
expect_pass refs/heads/main "$head" ''
expect_refusal 'not in the history of' refs/heads/main "$topic" ''
expect_refusal 'not in the history of' refs/heads/main "$unknown" ''
expect_pass refs/heads/topic "$topic" ''
expect_pass refs/heads/topic "$unknown" ''
expect_refusal 'full 40-character commit' refs/heads/topic "${topic:0:12}" ''
expect_refusal 'artifact_run_id must be' refs/heads/topic "$topic" 12x
DEFAULT='' expect_refusal 'default branch is unknown' refs/heads/topic "$topic" ''
expect_refusal 'dispatch from a branch' refs/tags/main "$topic" ''
expect_refusal 'dispatch from a branch' refs/tags/topic "$topic" ''

origin_run main workflow_dispatch owner/repo
expect_pass refs/heads/main "$base" 42
expect_refusal 'not in the history of' refs/heads/main "$topic" 42
origin_run topic workflow_dispatch owner/repo
expect_refusal 'not a main workflow_dispatch run of owner/repo' refs/heads/main "$base" 42
expect_pass refs/heads/topic "$topic" 42
origin_run main pull_request owner/repo
expect_refusal 'not a main workflow_dispatch run of owner/repo' refs/heads/main "$base" 42
origin_run main workflow_dispatch fork/repo
expect_refusal 'not a main workflow_dispatch run of owner/repo' refs/heads/main "$base" 42
# A tag named main reports head_branch main; its revision must still be gated main history.
origin_run main workflow_dispatch owner/repo "$head"
expect_pass refs/heads/main "$base" 42
origin_run main workflow_dispatch owner/repo "$topic"
expect_refusal 'not a gated revision' refs/heads/main "$base" 42
origin_run main workflow_dispatch owner/repo "$unknown"
expect_refusal 'not a gated revision' refs/heads/main "$base" 42
origin_run main workflow_dispatch owner/repo "$base"
expect_refusal 'not a gated revision' refs/heads/main "$base" 42
origin_run main workflow_dispatch owner/repo "$permissive"
expect_refusal 'not a gated revision' refs/heads/main "$base" 42
origin_run main workflow_dispatch owner/repo ''
expect_refusal 'not a gated revision' refs/heads/main "$base" 42

echo "diagnostic source gate tests passed"
