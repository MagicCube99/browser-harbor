#!/usr/bin/env bash
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$ROOT"
CLI="$ROOT/target/release/app_update_feed.exe"
OPS="$ROOT/scripts/app-update/feed-ops.sh"
[[ -x "$CLI" ]] || { echo "build first: cargo build --release --bin app_update_feed" >&2; exit 1; }
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

openssl genpkey -algorithm ED25519 -out "$WORK/sign.pem" 2>/dev/null
openssl pkey -in "$WORK/sign.pem" -outform DER 2>/dev/null | tail -c 32 | od -An -tx1 | tr -d ' \n' > "$WORK/sign.priv"
openssl pkey -in "$WORK/sign.pem" -pubout -outform DER 2>/dev/null | tail -c 32 | od -An -tx1 | tr -d ' \n' > "$WORK/sign.pub"

EXP_PRIV="$(cat "$WORK/sign.priv")" EXP_PUB="$(cat "$WORK/sign.pub")" EXP_CLI="$CLI" EXP_OPS="$OPS" EXP_WORK="$WORK" bash <<'INNER'
set -euo pipefail
CLI="$EXP_CLI"; OPS="$EXP_OPS"; WORK="$EXP_WORK"; PUB="$EXP_PUB"
with_sign() { BROWSER_HARBOR_APP_UPDATE_SIGNING_KEY="$EXP_PRIV" "$CLI" "$@"; }
fail() { echo "FAIL: $*" >&2; exit 1; }
NOW=1800000000
DAY=86400
mkdir -p "$WORK/v13" "$WORK/v14"
ART13="$WORK/v13/BrowserHarbor-0.9.13-x64.exe"
ART14="$WORK/v14/BrowserHarbor-0.9.14-x64.exe"
printf 'MZ synthetic artifact 13\n' > "$ART13"
printf 'MZ synthetic artifact 14\n' > "$ART14"
SHA13="$(sha256sum "$ART13" | awk '{print $1}')"
SHA14="$(sha256sum "$ART14" | awk '{print $1}')"
SIZE13="$(wc -c < "$ART13" | tr -d ' ')"
SIZE14="$(wc -c < "$ART14" | tr -d ' ')"

with_sign authorize --artifact "$ART13" --version v0.9.13 --revision 1 --issued-at "$NOW" --max-not-after "$((NOW+365*DAY))" --sha256 "$SHA13" --minimum-revision 1 > "$WORK/feed1.json"
"$CLI" verify --feed "$WORK/feed1.json" --public-key "$PUB" --now "$NOW" > "$WORK/verify1.txt"
grep -q 'status=enabled' "$WORK/verify1.txt" || fail "enabled verify"
grep -q 'lease' "$WORK/verify1.txt" && fail "output still mentions lease"
python -I - "$WORK/feed1.json" <<'PY'
import json,sys
d=json.load(open(sys.argv[1],encoding='utf-8')); assert list(d.keys())==["authorization"], d.keys()
PY
[[ "$(bash "$OPS" inspect-feed --feed "$WORK/feed1.json")" == "revision=1" ]] || fail "inspect feed"
cat > "$WORK/release.json" <<JSON
{"isDraft":false,"isPrerelease":false,"assets":[{"name":"BrowserHarbor-0.9.13-x64.exe","size":$SIZE13}]}
JSON
RINFO="$(bash "$OPS" inspect-release --release "$WORK/release.json" --asset-name BrowserHarbor-0.9.13-x64.exe)"
[[ "$(awk -F= '$1=="is_draft"{print $2}' <<< "$RINFO")" == "false" ]] || fail "release draft"
[[ "$(awk -F= '$1=="asset_size"{print $2}' <<< "$RINFO")" == "$SIZE13" ]] || fail "asset size"
[[ "$(awk -F= '$1=="asset_count"{print $2}' <<< "$RINFO")" == "1" ]] || fail "asset count"

bash "$OPS" verify-artifact --tag v0.9.13 --artifact "$ART13" --expected-size "$SIZE13" --expected-sha256 "$SHA13" >/dev/null
cp "$ART13" "$WORK/v14/BrowserHarbor-bad-x64.exe"
if bash "$OPS" verify-artifact --tag v0.9.13 --artifact "$WORK/v14/BrowserHarbor-bad-x64.exe" >/dev/null 2>&1; then fail "wrong artifact name accepted"; fi
printf 'X' >> "$WORK/v14/BrowserHarbor-bad-x64.exe"
if bash "$OPS" verify-artifact --tag v0.9.14 --artifact "$WORK/v14/BrowserHarbor-bad-x64.exe" --expected-sha256 "$SHA13" >/dev/null 2>&1; then fail "changed artifact accepted against old digest"; fi

# Same revision cannot be re-signed with changed fields; downgrade is rejected.
if with_sign authorize --artifact "$ART13" --version v0.9.13 --revision 1 --issued-at "$NOW" --max-not-after "$((NOW+180*DAY))" --sha256 "$SHA13" --previous-feed "$WORK/feed1.json" >/dev/null 2>&1; then fail "same revision conflict accepted"; fi
if with_sign authorize --artifact "$ART13" --version v0.9.12 --revision 2 --issued-at "$NOW" --max-not-after "$((NOW+365*DAY))" --sha256 "$SHA13" >/dev/null 2>&1; then fail "downgrade accepted"; fi

git init -q --bare "$WORK/github.git"
TRAILERS="$(printf 'Authorization-Revision: 1\nAuthorization-Artifact: BrowserHarbor-0.9.13-x64.exe\nAuthorization-Sha256: %s' "$SHA13")"
OUT="$(bash "$OPS" publish-feed --remote "$WORK/github.git" --feed "$WORK/feed1.json" --cli "$CLI" --public-key "$PUB" --now "$NOW" --expected-parent none --expected-auth-revision 0 --subject "chore(app-update): authorize v0.9.13 (rev 1)" --trailers "$TRAILERS")"
H1="$(awk -F= '$1=="published_sha"{print $2}' <<< "$OUT")"
[[ -n "$H1" ]] || fail "initial publish"

with_sign authorize --artifact "$ART14" --version v0.9.14 --revision 2 --issued-at "$((NOW+DAY))" --max-not-after "$((NOW+365*DAY))" --sha256 "$SHA14" --previous-feed "$WORK/feed1.json" > "$WORK/feed2.json"
OUT="$(bash "$OPS" publish-feed --remote "$WORK/github.git" --feed "$WORK/feed2.json" --cli "$CLI" --public-key "$PUB" --now "$((NOW+DAY))" --expected-parent "$H1" --expected-auth-revision 1 --subject "chore(app-update): authorize v0.9.14 (rev 2)")"
H2="$(awk -F= '$1=="published_sha"{print $2}' <<< "$OUT")"
[[ -n "$H2" ]] || fail "rev2 publish"

with_sign disable --feed "$WORK/feed2.json" --revision 3 --issued-at "$((NOW+2*DAY))" > "$WORK/disabled.json"
OUT="$(bash "$OPS" publish-feed --remote "$WORK/github.git" --feed "$WORK/disabled.json" --cli "$CLI" --public-key "$PUB" --now "$((NOW+2*DAY))" --expected-parent "$H2" --expected-auth-revision 2 --subject "chore(app-update): disable self-update (rev 3)")"
H3="$(awk -F= '$1=="published_sha"{print $2}' <<< "$OUT")"
[[ -n "$H3" ]] || fail "disable publish"
"$CLI" verify --feed "$WORK/disabled.json" --public-key "$PUB" --now "$((NOW+400*DAY))" > "$WORK/disabled-verify.txt"
grep -q 'status=disabled maxVersion=v0.9.14' "$WORK/disabled-verify.txt" || fail "disabled verify"

# A concurrent publish from the old parent must fail and leave withdrawal intact.
if bash "$OPS" publish-feed --remote "$WORK/github.git" --feed "$WORK/feed2.json" --cli "$CLI" --public-key "$PUB" --now "$((NOW+2*DAY))" --expected-parent "$H1" --expected-auth-revision 1 --subject "stale publish" >/dev/null 2>&1; then fail "stale head overwrote withdrawal"; fi
[[ "$(git ls-remote "$WORK/github.git" refs/heads/app-update-live | awk '{print $1}')" == "$H3" ]] || fail "remote moved after rejected publish"
# Replaying an older revision on top of the current head is also rejected.
if bash "$OPS" publish-feed --remote "$WORK/github.git" --feed "$WORK/feed1.json" --cli "$CLI" --public-key "$PUB" --now "$NOW" --expected-parent "$H3" --subject "replay" >/dev/null 2>&1; then fail "revision replay accepted"; fi

# Expired authorization fails strict verification; the removed renew command is gone.
if "$CLI" verify --feed "$WORK/feed1.json" --public-key "$PUB" --now "$((NOW+365*DAY))" >/dev/null 2>&1; then fail "expired authorization accepted"; fi
if with_sign renew --feed "$WORK/feed1.json" --public-key "$PUB" --now "$NOW" >/dev/null 2>&1; then fail "renew command still exists"; fi

# Mirror to Gitee and verify exact bytes from both fixed endpoints.
git init -q --bare "$WORK/gitee.git"
MOUT="$(bash "$OPS" mirror-branch --source "$WORK/github.git" --dest "$WORK/gitee.git" --cli "$CLI" --public-key "$PUB" --now "$((NOW+3*DAY))")"
[[ "$(awk -F= '$1=="dest_sha"{print $2}' <<< "$MOUT")" == "$H3" ]] || fail "mirror dest sha"
git --git-dir="$WORK/github.git" show "$H3:assets/app-update.json" > "$WORK/expected.json"
cp "$WORK/expected.json" "$WORK/github-live.json"; cp "$WORK/expected.json" "$WORK/gitee-live.json"
bash "$OPS" verify-mirror-bytes --expected "$WORK/expected.json" --github "$WORK/github-live.json" --gitee "$WORK/gitee-live.json" --cli "$CLI" --public-key "$PUB" --now "$((NOW+3*DAY))" >/dev/null || fail "mirror verify failed"
python -I - <<'PY' "$WORK/gitee-live.json"
import sys
p=sys.argv[1]; b=bytearray(open(p,'rb').read()); i=b.find(b'"payload":"'); assert i>=0
i += len(b'"payload":"'); b[i]=ord('B') if b[i]!=ord('B') else ord('C'); open(p,'wb').write(b)
PY
if bash "$OPS" verify-mirror-bytes --expected "$WORK/expected.json" --github "$WORK/github-live.json" --gitee "$WORK/gitee-live.json" --cli "$CLI" --public-key "$PUB" --now "$((NOW+3*DAY))" >/dev/null 2>&1; then fail "same-size mismatch accepted"; fi

echo "ALL_FEED_OPS_TESTS_PASSED"
INNER
