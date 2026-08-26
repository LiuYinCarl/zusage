#!/usr/bin/env bash
# Semantic version bump for zusage.
#
# Run manually after each commit to release a new version (there is no
# release robot; releasing is always a human decision). Decides the bump type
# from the commit messages since the last tag, following semantic versioning
# (safe for 0.x):
#
#   - any commit with "BREAKING CHANGE" or "!: "  -> major (0.x: minor)
#   - any commit starting with "feat"            -> minor
#   - everything else                            -> patch
#
# When there are no new commits since the last tag, it does nothing (this also
# breaks the trigger loop caused by the release commit itself).
set -euo pipefail

cd "$(dirname "$0")/.."

# --- make sure we are releasing from a synced history ------------------------
# Computing the bump from a diverged local history produces wrong versions and
# tag collisions; a normal flow (push, then release) always passes this.
git fetch origin 2>/dev/null || true
if [[ "$(git rev-parse HEAD)" != "$(git rev-parse origin/main)" ]]; then
    echo "local main differs from origin/main — run 'git pull --rebase' first" >&2
    exit 1
fi

# --- find the commit range since the last tag --------------------------------
LAST_TAG="$(git describe --tags --abbrev=0 2>/dev/null || echo '')"
if [[ -n "$LAST_TAG" ]]; then
    RANGE="$LAST_TAG..HEAD"
else
    RANGE="HEAD" # first release: count the whole history
fi

NEW_COMMITS="$(git log --oneline "$RANGE" 2>/dev/null || true)"
if [[ -z "$NEW_COMMITS" ]]; then
    echo "no new commits since '${LAST_TAG:-<none>}'; nothing to release"
    exit 0
fi

# --- decide the bump type from commit subjects --------------------------------
BUMP="patch"
while IFS= read -r subj; do
    case "$subj" in
        *"BREAKING CHANGE"* | *"!:"*)
            BUMP="major"
            ;;
        feat*)
            [[ "$BUMP" != "major" ]] && BUMP="minor"
            ;;
    esac
done < <(git log --format=%s "$RANGE")

# --- current version -----------------------------------------------------------
CUR="$(grep -m1 '^version = ' Cargo.toml | sed -E 's/version = "([0-9]+\.[0-9]+\.[0-9]+)"/\1/')"
MAJOR="${CUR%%.*}"; REST="${CUR#*.}"; MINOR="${REST%%.*}"; PATCH="${REST#*.}"

case "$BUMP" in
    major)
        if [[ "$MAJOR" == "0" ]]; then
            MINOR=$((MINOR + 1))
        else
            MAJOR=$((MAJOR + 1)); MINOR=0
        fi
        PATCH=0
        ;;
    minor)
        MINOR=$((MINOR + 1)); PATCH=0
        ;;
    patch)
        PATCH=$((PATCH + 1))
        ;;
esac
NEW="$MAJOR.$MINOR.$PATCH"

# --- write the new version into Cargo.toml + Cargo.lock ------------------------
python3 - "$NEW" <<'EOF'
import re, sys
new = sys.argv[1]
t = open('Cargo.toml').read()
t = re.sub(r'^(version = ")[^"]+(")$', rf'\g<1>{new}\g<2>', t, count=1, flags=re.M)
open('Cargo.toml', 'w').write(t)
l = open('Cargo.lock').read()
l = re.sub(r'(name = "zusage"\nversion = ")[^"]+(")', rf'\g<1>{new}\g<2>', l, count=1)
open('Cargo.lock', 'w').write(l)
EOF

git add Cargo.toml Cargo.lock
git commit -q -m "[release] v$NEW"
git tag "v$NEW"
git push origin HEAD --tags
echo "released v$NEW (bump: $BUMP, commits: $(echo "$NEW_COMMITS" | wc -l | tr -d ' '))"
