#!/bin/bash
# Checks that commits, branch names and pull request text carry no tool
# credits: who made a change is its author, and nothing else.
#
#   commit-text.sh <git revision range>...
#
# BRANCH, PR_TITLE and PR_BODY are checked too, when set.
set -euo pipefail

# Lines that credit a tool, or link to the session it ran in.
credit='^[^[:alnum:]]*generated (with|by|using) \[|^[[:space:]]*[a-z]+-session:|\.ai/(code|chat|share)|<!--.*attribution|requested by .*project thread'
# Tools sign with a noreply@ address; people here use GitHub's.
tool='(^|[< ])noreply@'
github='(^|[< ])noreply@github\.com'

fail=0
bad() {
  echo "::error::$*"
  fail=1
}

# Prints the offending lines of stdin.
credits() {
  local text
  text=$(tr -d '\r')
  grep -iE "$credit" <<<"$text" || true
  grep -iE '^[[:space:]]*co-authored-by:' <<<"$text" | grep -iE "$tool" | grep -viE "$github" || true
}

for commit in $(git rev-list "$@"); do
  short=${commit:0:10}
  if git show -s --format='%ae%n%ce' "$commit" | grep -iE "$tool" | grep -qviE "$github"; then
    bad "commit $short: the author or committer is a tool"
  fi
  if [ -n "$(git show -s --format=%B "$commit" | credits)" ]; then
    bad "commit $short: the message credits a tool"
  fi
done

case ${BRANCH:-} in
*/*) bad "the branch name has a prefix; use a plain name, such as fix-stream-start" ;;
esac
if [ -n "$(printf '%s\n%s\n' "${PR_TITLE:-}" "${PR_BODY:-}" | credits)" ]; then
  bad "the pull request's title or description credits a tool"
fi

[ "$fail" = 0 ] && echo "No tool credits found."
exit "$fail"
