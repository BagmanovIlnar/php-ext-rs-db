#!/usr/bin/env bash
# Publish wiki/*.md as the GitHub wiki of this repository (the wiki is a separate
# git repo <repo>.wiki.git; pages = files, _Sidebar.md / _Footer.md are special).
#   scripts/push-wiki.sh [--dry-run]
set -euo pipefail
cd "$(dirname "$0")/.."

REMOTE="$(git remote get-url origin)"
case "$REMOTE" in
  git@github.com:*) WIKU="${REMOTE%.git}.wiki.git" ;;
  https://github.com/*) WIKU="${REMOTE%.git}.wiki.git" ;;
  *) echo "not a GitHub remote: $REMOTE" >&2; exit 1 ;;
esac
WIKU="${WIKI_URL:-$WIKU}"   # override for HTTPS + token: WIKI_URL=https://x-access-token:$TOKEN@github.com/<owner>/<repo>.wiki.git
MSG="wiki: sync from wiki/ ($(git rev-parse --short HEAD))"
if [[ -n "$(git status --porcelain wiki)" ]]; then MSG="$MSG, uncommitted changes"; fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
git clone --quiet "$WIKU" "$TMP/wiki"
# replace the whole content: deleted pages disappear from the wiki too
find "$TMP/wiki" -mindepth 1 -maxdepth 1 ! -name .git -exec rm -rf {} +
cp wiki/*.md "$TMP/wiki/"
git -C "$TMP/wiki" add -A
if git -C "$TMP/wiki" diff --cached --quiet; then echo "wiki is up to date"; exit 0; fi
git -C "$TMP/wiki" -c user.name="${GIT_AUTHOR_NAME:-$(git config user.name)}" \
                   -c user.email="${GIT_AUTHOR_EMAIL:-$(git config user.email)}" \
    commit --quiet -m "$MSG"
if [[ "${1:-}" == "--dry-run" ]]; then
  git -C "$TMP/wiki" show --stat --oneline HEAD; echo "dry run: nothing pushed"; exit 0
fi
git -C "$TMP/wiki" push --quiet origin HEAD:main
# never print the URL: with a token in it the log would leak it
WIKI_REPO="${WIKU#*github.com/}"
echo "wiki pushed: ${WIKI_REPO%.wiki.git}"
