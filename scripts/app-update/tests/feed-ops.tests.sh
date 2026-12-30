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
expect_fail() { if "$@" >/dev/null 2>"$WORK/err"; then fail "expected failure: $*"; fi; }
keygen() {
  local base="$WORK/$1"
  openssl genpkey -algorithm ED25519 -out "$base.pem" 2>/dev/null
  openssl pkey -in "$base.pem" -outform DER 2>/dev/null | tail -c 32 | od -An -tx1 | tr -d ' \n' > "$base.priv"
  openssl pkey -in "$base.pem" -pubout -outform DER 2>/dev/null | tail -c 32 | od -An -tx1 | tr -d ' \n' > "$base.pub"
}
keygen auth; keygen lease
AUTH_PRIV="$(cat "$WORK/auth.priv")"; AUTH_PUB="$(cat "$WORK/auth.pub")"
LEASE_PRIV="$(cat "$WORK/lease.priv")"; LEASE_PUB="$(cat "$WORK/lease.pub")"
EXP_AUTH_KEY="$AUTH_PRIV" EXP_LEASE_KEY="$LEASE_PRIV" EXP_AUTH_PUB="$AUTH_PUB" EXP_LEASE_PUB="$LEASE_PUB" EXP_CLI="$CLI" EXP_OPS="$OPS" EXP_WORK="$WORK" bash <<'INNER'
set -euo pipefail
cd "$(dirname "$EXP_OPS")/../.."
CLI="$EXP_CLI"; OPS="$EXP_OPS"; WORK="$EXP_WORK"
AUTH_PRIV="$EXP_AUTH_KEY"; LEASE_PRIV="$EXP_LEASE_KEY"; AUTH_PUB="$EXP_AUTH_PUB"; LEASE_PUB="$EXP_LEASE_PUB"
fail(){ echo "FAIL: $*" >&2; exit 1; }
NOW=1800000000
mkdir -p "$WORK/rel"
ART="$WORK/rel/BrowserHarbor-0.9.13-x64.exe"
printf 'MZ synthetic artifact\n' > "$ART"
SHA="$(sha256sum "$ART" | awk '{print $1}')"
SIZE="$(wc -c < "$ART" | tr -d ' ')"
with_auth() { BROWSER_HARBOR_APP_UPDATE_AUTHORIZATION_SIGNING_KEY="$AUTH_PRIV" "$CLI" "$@"; }
with_lease() { BROWSER_HARBOR_APP_UPDATE_LEASE_SIGNING_KEY="$LEASE_PRIV" "$CLI" "$@"; }

with_auth authorize --artifact "$ART" --version v0.9.13 --revision 1 --issued-at "$NOW" --max-not-after "$((NOW+365*86400))" --sha256 "$SHA" --minimum-revision 1 > "$WORK/auth-only.json"
"$CLI" verify --feed "$WORK/auth-only.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$NOW" > "$WORK/auth-verify.txt"
grep -q 'lease=none' "$WORK/auth-verify.txt" || fail "authorization-only should have no lease"
with_lease renew --feed "$WORK/auth-only.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$NOW" > "$WORK/feed1.json"
"$CLI" verify --feed "$WORK/feed1.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$NOW" > "$WORK/feed1-verify.txt"
grep -q 'leaseSequence=1' "$WORK/feed1-verify.txt" || fail "initial lease seq"

# inspect-feed and inspect-release
INFO="$(bash "$OPS" inspect-feed --feed "$WORK/feed1.json")"
REV="$(awk -F= '$1=="revision"{print $2}' <<< "$INFO")"; DIG="$(awk -F= '$1=="auth_digest"{print $2}' <<< "$INFO")"
[[ "$REV" == "1" ]] || fail "inspect revision"
[[ "$DIG" =~ ^[0-9a-f]{64}$ ]] || fail "inspect digest"
cat > "$WORK/release.json" <<JSON
{"isDraft":false,"isPrerelease":false,"assets":[{"name":"BrowserHarbor-0.9.13-x64.exe","size":$SIZE}]}
JSON
RINFO="$(bash "$OPS" inspect-release --release "$WORK/release.json" --asset-name BrowserHarbor-0.9.13-x64.exe)"
[[ "$(awk -F= '$1=="is_draft"{print $2}' <<< "$RINFO")" == "false" ]] || fail "release draft"
[[ "$(awk -F= '$1=="asset_count"{print $2}' <<< "$RINFO")" == "1" ]] || fail "asset count"
[[ "$(awk -F= '$1=="asset_size"{print $2}' <<< "$RINFO")" == "$SIZE" ]] || fail "asset size"

# verify-artifact checks name/size/hash
bash "$OPS" verify-artifact --tag v0.9.13 --artifact "$ART" --expected-size "$SIZE" --expected-sha256 "$SHA" >/dev/null
cp "$ART" "$WORK/rel/BrowserHarbor-0.9.14-x64.exe"
printf 'X' >> "$WORK/rel/BrowserHarbor-0.9.14-x64.exe"
if bash "$OPS" verify-artifact --tag v0.9.14 --artifact "$WORK/rel/BrowserHarbor-0.9.14-x64.exe" --expected-sha256 "$SHA" >/dev/null 2>&1; then
  fail "changed artifact bytes accepted against old approved digest"
fi
cp "$ART" "$WORK/rel/BrowserHarbor-wrong-x64.exe"
if bash "$OPS" verify-artifact --tag v0.9.13 --artifact "$WORK/rel/BrowserHarbor-wrong-x64.exe" >/dev/null 2>&1; then
  fail "non-canonical artifact name accepted"
fi

# publish initial feed to bare GitHub remote
git init -q --bare "$WORK/github.git"
TRAILERS="$(printf 'Authorization-Revision: 1\nAuthorization-Artifact: BrowserHarbor-0.9.13-x64.exe\nAuthorization-Sha256: %s' "$SHA")"
OUT="$(bash "$OPS" publish-feed --remote "$WORK/github.git" --feed "$WORK/feed1.json" --cli "$CLI" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$NOW" --expected-parent none --expected-auth-revision 0 --expected-auth-digest "" --allow-lease-only-advance false --require-lease true --subject "chore(app-update): authorize v0.9.13 (rev 1)" --trailers "$TRAILERS")"
H1="$(awk -F= '$1=="published_sha"{print $2}' <<< "$OUT")"
[[ -n "$H1" ]] || fail "initial publish sha"

# renewal cadence window
WIN="$(bash "$OPS" check-renewal-window --cli "$CLI" --feed "$WORK/feed1.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+86400))" --force false)"
[[ "$(awk -F= '$1=="should_renew"{print $2}' <<< "$WIN")" == "false" ]] || fail "fresh lease should not renew"
WIN="$(bash "$OPS" check-renewal-window --cli "$CLI" --feed "$WORK/feed1.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+7*86400))" --force false)"
[[ "$(awk -F= '$1=="should_renew"{print $2}' <<< "$WIN")" == "true" ]] || fail "7d renewal due"
[[ "$(awk -F= '$1=="reason"{print $2}' <<< "$WIN")" == "cadence_7d_elapsed" ]] || fail "7d reason: $WIN"
WIN="$(bash "$OPS" check-renewal-window --cli "$CLI" --feed "$WORK/feed1.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+14*86400))" --force false)"
[[ "$(awk -F= '$1=="should_renew"{print $2}' <<< "$WIN")" == "true" ]] || fail "expired lease on live auth must renew"
[[ "$(awk -F= '$1=="reason"{print $2}' <<< "$WIN")" == "lease_expired_authorization_still_valid" ]] || fail "expired lease reason: $WIN"

WIN="$(bash "$OPS" check-renewal-window --cli "$CLI" --feed "$WORK/feed1.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+365*86400))" --force false)"
[[ "$(awk -F= '$1=="reason"{print $2}' <<< "$WIN")" == "authorization_expired" ]] || fail "hard expiration reason: $WIN"
[[ "$(awk -F= '$1=="should_renew"{print $2}' <<< "$WIN")" == "false" ]] || fail "hard-expired authorization must not renew"
# Expired authorization cannot be renewed even by the lease job.
if with_lease renew --feed "$WORK/feed1.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+365*86400))" >/dev/null 2>&1; then fail "expired authorization renewed"; fi

# 7d renewal preserves exact authorization envelope; publish on top
with_lease renew --feed "$WORK/feed1.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+7*86400))" > "$WORK/feed2.json"
E1="$(bash "$OPS" inspect-feed --feed "$WORK/feed1.json" | awk -F= '$1=="auth_digest"{print $2}')"
E2="$(bash "$OPS" inspect-feed --feed "$WORK/feed2.json" | awk -F= '$1=="auth_digest"{print $2}')"
[[ "$E1" == "$E2" ]] || fail "renewal changed authorization envelope"
# Same revision cannot be re-signed with changed authorization fields (no silent hash/policy change).
if with_auth authorize --artifact "$ART" --version v0.9.13 --revision 1 --issued-at "$NOW" --max-not-after "$((NOW+180*86400))" --sha256 "$SHA" --previous-feed "$WORK/feed2.json" >/dev/null 2>&1; then
  fail "same revision with changed authorization accepted"
fi
# A higher revision cannot downgrade the version.
if with_auth authorize --artifact "$ART" --version v0.9.12 --revision 2 --issued-at "$NOW" --max-not-after "$((NOW+365*86400))" --sha256 "$SHA" --previous-feed "$WORK/feed2.json" >/dev/null 2>&1; then
  fail "downgrade authorization accepted"
fi
OUT="$(bash "$OPS" publish-feed --remote "$WORK/github.git" --feed "$WORK/feed2.json" --cli "$CLI" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+7*86400))" --expected-parent "$H1" --allow-lease-only-advance false --require-lease true --subject "chore(app-update): renew lease rev 1 seq 2" --trailers "Authorization-Revision: 1")"
H2="$(awk -F= '$1=="published_sha"{print $2}' <<< "$OUT")"

# provenance check passes for real shape
git clone -q -b app-update-live "$WORK/github.git" "$WORK/clone"
PROV="$(bash "$OPS" check-provenance --repo "$WORK/clone" --ref refs/heads/app-update-live --cli "$CLI" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+7*86400))")"
[[ "$(awk -F= '$1=="origin_commit"{print $2}' <<< "$PROV")" == "$H1" ]] || fail "provenance origin"
# A manually shaped non-renewal commit on top is rejected by provenance.
git clone -q -b app-update-live "$WORK/github.git" "$WORK/rogue"
git -C "$WORK/rogue" config user.name "Rogue" && git -C "$WORK/rogue" config user.email "rogue@example.invalid"
printf '\n' >> "$WORK/rogue/assets/app-update.json"
git -C "$WORK/rogue" add assets/app-update.json && git -C "$WORK/rogue" commit -q -m "manual upload outside workflow"
git -C "$WORK/rogue" push -q origin HEAD:refs/heads/rogue
if prov_err="$(bash "$OPS" check-provenance --repo "$WORK/rogue" --ref refs/heads/app-update-live --cli "$CLI" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+7*86400))" 2>&1 >/dev/null)"; then
  fail "provenance accepted manual non-renewal commit"
fi
[[ "$prov_err" == *"unexpected non-renewal commit"* ]] || fail "provenance failed for wrong reason: $prov_err"

# withdrawal rev2 published on H2
with_auth disable --feed "$WORK/feed2.json" --revision 2 --issued-at "$((NOW+8*86400))" > "$WORK/disabled.json"
OUT="$(bash "$OPS" publish-feed --remote "$WORK/github.git" --feed "$WORK/disabled.json" --cli "$CLI" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+8*86400))" --expected-parent "$H2" --expected-auth-revision 1 --expected-auth-digest "$E1" --allow-lease-only-advance true --require-lease false --subject "chore(app-update): disable self-update (rev 2)" --trailers $'Authorization-Revision: 2\nAuthorization-Status: disabled')"
H3="$(awk -F= '$1=="published_sha"{print $2}' <<< "$OUT")"
# renewal raced from old parent must not overwrite withdrawal
with_lease renew --feed "$WORK/feed2.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+9*86400))" > "$WORK/feed3.json"
if bash "$OPS" publish-feed --remote "$WORK/github.git" --feed "$WORK/feed3.json" --cli "$CLI" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+9*86400))" --expected-parent "$H2" --allow-lease-only-advance true --require-lease true --subject "chore(app-update): renew lease rev 1 seq 3" --trailers "Authorization-Revision: 1" >/dev/null 2>&1; then
  fail "renewal overwrote withdrawal"
fi
[[ "$(git ls-remote "$WORK/github.git" refs/heads/app-update-live | awk '{print $1}')" == "$H3" ]] || fail "remote moved after rejected renewal"

# disabled/hard-expired cannot be renewed
if with_lease renew --feed "$WORK/disabled.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+9*86400))" >/dev/null 2>&1; then fail "disabled renewed"; fi
if with_lease renew --feed "$WORK/feed2.json" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+365*86400))" >/dev/null 2>&1; then fail "hard-expired renewed"; fi
# lease key alone cannot authorize
if with_lease authorize --artifact "$ART" --version v0.9.14 --revision 3 --issued-at "$((NOW+9*86400))" --max-not-after "$((NOW+9*86400+86400))" --sha256 "$SHA" >/dev/null 2>&1; then fail "lease key authorized"; fi

# mirror to bare Gitee and verify bytes
git init -q --bare "$WORK/gitee.git"
MOUT="$(bash "$OPS" mirror-branch --source "$WORK/github.git" --dest "$WORK/gitee.git" --cli "$CLI" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+9*86400))")"
[[ "$(awk -F= '$1=="dest_sha"{print $2}' <<< "$MOUT")" == "$H3" ]] || fail "mirror dest sha"
git --git-dir="$WORK/github.git" show "$H3:assets/app-update.json" > "$WORK/expected.json"
cp "$WORK/expected.json" "$WORK/github-live.json"; cp "$WORK/expected.json" "$WORK/gitee-live.json"
bash "$OPS" verify-mirror-bytes --expected "$WORK/expected.json" --github "$WORK/github-live.json" --gitee "$WORK/gitee-live.json" --cli "$CLI" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+9*86400))" >/dev/null || fail "mirror verify failed"
# same-size different bytes must fail
python -I - <<'PY' "$WORK/gitee-live.json"
import sys
p=sys.argv[1]; b=bytearray(open(p,'rb').read()); i=b.find(b'"payload":"'); assert i>=0
i += len(b'"payload":"'); b[i]=ord('B') if b[i]!=ord('B') else ord('C'); open(p,'wb').write(b)
PY
if bash "$OPS" verify-mirror-bytes --expected "$WORK/expected.json" --github "$WORK/github-live.json" --gitee "$WORK/gitee-live.json" --cli "$CLI" --authorization-public-key "$AUTH_PUB" --lease-public-key "$LEASE_PUB" --now "$((NOW+9*86400))" >/dev/null 2>&1; then fail "same-size mismatch accepted"; fi

echo "ALL_FEED_OPS_TESTS_PASSED"
INNER
