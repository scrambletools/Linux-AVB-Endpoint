#!/bin/bash
set -euo pipefail

credit_line='^[^[:alnum:]]*generated (with|by|using) \[|^[[:space:]]*[a-z]+-session:|\.ai/(code|chat|share)|<!--.*attribution|requested by .*project thread'
tool_address='(^|[< ])noreply@'
github_address='(^|[< ])noreply@github\.com'

fail=0
bad() {
  echo "::error::$*"
  fail=1
}

credits() {
  local text
  text=$(tr -d '\r')
  grep -iE "$credit_line" <<<"$text" || true
  grep -iE '^[[:space:]]*co-authored-by:' <<<"$text" | grep -iE "$tool_address" | grep -viE "$github_address" || true
}

for commit in $(git rev-list "$@"); do
  short=${commit:0:10}
  if git show -s --format='%ae%n%ce' "$commit" | grep -iE "$tool_address" | grep -qviE "$github_address"; then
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
