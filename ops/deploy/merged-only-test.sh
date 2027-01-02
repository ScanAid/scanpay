#!/usr/bin/env bash
# Tests merged-only.sh against a throwaway repository, with GitHub's answers
# (GET /repos/{repo}/commits/{sha}/pulls) served by a stand-in `gh`.
#
# Usage: bash ops/deploy/merged-only-test.sh
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/merged-only.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin" "$work/answers" "$work/repo"

cat > "$work/bin/gh" <<'STUB'
#!/usr/bin/env bash
# gh api repos/acme/pos/commits/<sha>/pulls
[[ "$1" = api && "$2" =~ ^repos/acme/pos/commits/([0-9a-f]{40})/pulls$ ]] || { echo "unexpected: $*" >&2; exit 2; }
[ ! -e "$ANSWERS/down" ] || { echo "gh: HTTP 502" >&2; exit 1; }
cat "$ANSWERS/${BASH_REMATCH[1]}" 2>/dev/null || echo '[]'
STUB
chmod +x "$work/bin/gh"
export PATH="$work/bin:$PATH" ANSWERS="$work/answers" GITHUB_REPOSITORY=acme/pos
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid

cd "$work/repo"
git init -q -b main

commit() { git commit -q --allow-empty -m "$1"; git rev-parse HEAD; }
# A branch of one commit, merged into main with a merge commit.
merge() {
  git checkout -q -b "$1"; commit "$1 work" > /dev/null
  git checkout -q main; git merge -q --no-ff -m "merge $1" "$1"; git rev-parse HEAD
}
# GitHub's answer for commit $1: a pull request with this head, base and merge time.
answer() {
  printf '[{"number":7,"merged_at":%s,"merge_commit_sha":"%s","base":{"ref":"%s"},"head":{"sha":"%s"}}]' \
    "$4" "$1" "$3" "$2" > "$ANSWERS/$1"
}
WHEN='"2027-01-03T08:00:00Z"'

failed=0
check() { # <allowed|refused> <what> <commit> <reviewed up to>
  local got=refused
  if bash "$script" "$3" "$4" > "$work/out" 2>&1; then got=allowed; fi
  if [ "$got" = "$1" ]; then echo "ok   $2"; else echo "FAIL $2: $got"; cat "$work/out"; failed=1; fi
}

old="$(commit first)"
old_merge="$(merge old)";  answer "$old_merge" "$(git rev-parse old)" main "$WHEN"
start="$(commit 'pushed directly, before the rule')"
one="$(merge one)";        answer "$one" "$(git rev-parse one)" main "$WHEN"
two="$(merge two)";        answer "$two" "$(git rev-parse two)" main "$WHEN"

check allowed "a commit merged through a pull request" "$one" "$start"
check allowed "two merges after the starting point" "$two" "$start"
check allowed "an older merge, deployed again by hand" "$old_merge" "$start"
check refused "the direct push at the starting point, by itself" "$start" "$start"
check refused "a commit inside a merged branch" "$(git rev-parse two)" "$start"
check refused "a starting point that isn't in the history" "$one" "$(printf '1%.0s' {1..40})"

squash="$(commit 'squashed')"; answer "$squash" "$(git rev-parse two)" main "$WHEN"
check allowed "a squashed pull request" "$squash" "$start"

direct="$(commit 'pushed directly')"
check refused "a direct push" "$direct" "$start"
answer "$direct" "$direct" main "$WHEN"
check refused "a direct push of an open pull request's branch, which GitHub marks merged" "$direct" "$start"
answer "$direct" "$old" main null
check refused "a pull request that isn't merged" "$direct" "$start"
answer "$direct" "$old" release "$WHEN"
check refused "a pull request merged into another branch" "$direct" "$start"

rm "$ANSWERS/$direct"
three="$(merge three)";    answer "$three" "$(git rev-parse three)" main "$WHEN"
check refused "a merged pull request that carries a direct push under it" "$three" "$start"
grep -q "$direct" "$work/out" || { echo "FAIL the refusal doesn't name the direct push"; failed=1; }
check allowed "the same, once the direct push is reviewed and the point moved" "$three" "$direct"

touch "$ANSWERS/down"
check refused "GitHub doesn't answer" "$one" "$start"

exit "$failed"
