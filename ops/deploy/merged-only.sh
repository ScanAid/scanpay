#!/usr/bin/env bash
# Refuses to deploy a commit that didn't reach main through a merged pull
# request, and a merged one that carries a direct push under it
# (docs/runbooks/staging-deploy.md). Tested by merged-only-test.sh.
#
# Usage: merged-only.sh <commit> <reviewed up to>
#   <commit>          the full SHA to deploy, already checked to be on main
#   <reviewed up to>  the last commit of main from before this rule, or one
#                     whose direct pushes were reviewed since. History up to
#                     it isn't checked again; the commit itself always is.
#
# Needs GITHUB_REPOSITORY, and `gh` with read access to pull requests. Any
# answer it can't get or read is a refusal.
set -euo pipefail

commit="$1"
reviewed="$2"

# GitHub also marks a pull request merged when its branch is pushed straight
# to main. The commit is then the branch's own head; a merge or a squash
# always makes a new commit.
is_merge_of_a_pull_request() {
  local answer
  answer="$(gh api "repos/$GITHUB_REPOSITORY/commits/$1/pulls")" || return 2
  python3 -I -c '
import json, sys
sha = sys.argv[1]
sys.exit(0 if any(
    pull["merged_at"]
    and pull["base"]["ref"] == "main"
    and pull["merge_commit_sha"] == sha
    and pull["head"]["sha"] != sha
    for pull in json.loads(sys.argv[2])
) else 1)' "$1" "$answer"
}

git merge-base --is-ancestor "$reviewed" "$commit" \
  || git merge-base --is-ancestor "$commit" "$reviewed" \
  || { echo "::error::$reviewed, the last reviewed commit, isn't in the history of $commit"; exit 1; }

# main's own commits, not those inside a merged branch.
since="$(git rev-list --first-parent "$reviewed..$commit")"
refused=0
for sha in $(printf '%s\n' "$commit" $since | sort -u); do
  if ! is_merge_of_a_pull_request "$sha"; then
    echo "::error::$sha didn't reach main through a merged pull request, or GitHub didn't say: $(git log -1 --format=%s "$sha")"
    refused=1
  fi
done
[ "$refused" = 0 ] || exit 1
echo "$commit, and everything on main since $reviewed, came through merged pull requests"
