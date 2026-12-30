#!/usr/bin/env bash
set -euo pipefail

# Feed operations for Browser Harbor app-update-live.
#
# All signing stays inside `app_update_feed` using role-specific env vars.
# This script handles strict inspection, provenance checks, non-force Git
# branch commits/pushes, renewal cadence/expiry checks, and dual-site mirror
# byte verification without ever printing secret values or force-pushing.

readonly FEED_BRANCH="app-update-live"
readonly FEED_REL_PATH="assets/app-update.json"
readonly RENEW_CADENCE_SECONDS=$((7 * 86400))
readonly WARN_WINDOW_SECONDS=$((72 * 3600))
readonly MAX_FEED_BYTES=32768
readonly MAX_ARTIFACT_BYTES=$((10 * 1024 * 1024))
CLEANUP_DIRS=()

cleanup_workdirs() {
  local path
  if (( ${#CLEANUP_DIRS[@]} == 0 )); then
    return 0
  fi
  for path in "${CLEANUP_DIRS[@]}"; do
    [[ -n "$path" ]] && rm -rf -- "$path"
  done
}
trap cleanup_workdirs EXIT

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

require_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "required command not found: $1"
}

validate_stable_tag() {
  local tag="$1"
  if [[ ! "$tag" =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
    die "invalid stable version tag: expected vX.Y.Z without leading zeros or suffix"
  fi
}

canonical_asset_name() {
  local tag="$1"
  validate_stable_tag "$tag"
  printf 'BrowserHarbor-%s-x64.exe' "${tag#v}"
}

validate_sha256_hex() {
  local value="$1"
  if [[ ! "$value" =~ ^[0-9a-f]{64}$ ]]; then
    die "invalid sha256 digest: expected 64 lowercase hex characters"
  fi
}

validate_uint() {
  local label="$1"
  local value="$2"
  if [[ ! "$value" =~ ^[0-9]+$ ]]; then
    die "invalid integer for ${label}"
  fi
}

file_size_bytes() {
  local path="$1"
  wc -c < "$path" | tr -d '[:space:]'
}

file_sha256() {
  local path="$1"
  sha256sum "$path" | awk '{print $1}'
}

parse_verify_line() {
  # Parse key=value tokens from `app_update_feed verify` output into KEY=VALUE lines.
  local line="$1"
  local token key value
  for token in $line; do
    if [[ "$token" == *=* ]]; then
      key="${token%%=*}"
      value="${token#*=}"
      printf '%s=%s\n' "$key" "$value"
    fi
  done
}

verify_feed_kv() {
  local cli="$1"
  local feed_file="$2"
  local auth_pub="$3"
  local lease_pub="$4"
  local now="$5"
  local out
  if ! out="$("$cli" verify \
    --feed "$feed_file" \
    --authorization-public-key "$auth_pub" \
    --lease-public-key "$lease_pub" \
    --now "$now")"; then
    return 1
  fi
  parse_verify_line "$out"
}

kv_get() {
  local kv="$1"
  local want="$2"
  local line
  while IFS= read -r line; do
    if [[ "${line%%=*}" == "$want" ]]; then
      printf '%s' "${line#*=}"
      return 0
    fi
  done <<< "$kv"
  return 1
}

# Verify that the current authorization revision on `app-update-live` originated
# from an approved authorization commit (not an untrusted branch upload or mirror).
#
# Commit provenance rules checked on the protected `app-update-live` history:
# - Walk first-parent history from tip until the authorization payload hash changes
#   (or root commit is reached); the earliest commit introducing the current
#   authorization envelope must be a signed authorization commit produced by the
#   manual authorization workflow (identified by commit subject prefix
#   `chore(app-update): authorize ` and matching `Authorization-Revision: <rev>`
#   and `Authorization-Artifact: <name>` and `Authorization-Sha256: <sha256>` trailers).
# - Every subsequent commit on top of that authorization commit up to HEAD must
#   only renew the lease (`chore(app-update): renew lease `) and must preserve the
#   exact authorization envelope bytes unchanged.
cmd_check_provenance() {
  local repo_dir="" branch="refs/heads/${FEED_BRANCH}" cli="" auth_pub="" lease_pub="" now=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --repo) repo_dir="$2"; shift 2 ;;
      --ref) branch="$2"; shift 2 ;;
      --cli) cli="$2"; shift 2 ;;
      --authorization-public-key) auth_pub="$2"; shift 2 ;;
      --lease-public-key) lease_pub="$2"; shift 2 ;;
      --now) now="$2"; shift 2 ;;
      *) die "unknown option for check-provenance: $1" ;;
    esac
  done
  [[ -n "$repo_dir" && -n "$cli" && -n "$auth_pub" && -n "$lease_pub" ]] || die "missing required arguments for check-provenance"
  if [[ -z "$now" ]]; then
    now="$(date -u +%s)"
  fi
  validate_uint "now" "$now"

  local tmp_dir
  tmp_dir="$(mktemp -d)"
  CLEANUP_DIRS+=("$tmp_dir")

  local tip_sha
  tip_sha="$(git -C "$repo_dir" rev-parse --verify "${branch}^{commit}")" \
    || die "cannot resolve feed ref ${branch}"

  git -C "$repo_dir" show "${tip_sha}:${FEED_REL_PATH}" > "${tmp_dir}/tip.json" \
    || die "feed file ${FEED_REL_PATH} missing at ${tip_sha}"

  local tip_kv
  tip_kv="$(verify_feed_signature_at_valid_time "$cli" "${tmp_dir}/tip.json" "$auth_pub" "$lease_pub" "$now")"
  local tip_rev tip_status tip_artifact tip_sha256
  tip_rev="$(kv_get "$tip_kv" "revision")"
  tip_status="$(kv_get "$tip_kv" "status")"
  [[ "$tip_status" == "enabled" ]] || die "provenance check requires an enabled authorization (found ${tip_status})"
  tip_artifact="$(kv_get "$tip_kv" "artifact")"
  tip_sha256="$(kv_get "$tip_kv" "sha256")"

  local tip_auth_obj
  tip_auth_obj="$(extract_auth_envelope "${tmp_dir}/tip.json")"

  local origin_commit=""
  local commit_sha
  local seen_commits=0
  while IFS= read -r commit_sha; do
    [[ -n "$commit_sha" ]] || continue
    seen_commits=$((seen_commits + 1))

    # Ensure the tree only contains assets/app-update.json.
    local tree_paths
    tree_paths="$(git -C "$repo_dir" ls-tree -r --name-only "$commit_sha")"
    if [[ "$tree_paths" != "$FEED_REL_PATH" ]]; then
      die "unexpected files in ${FEED_BRANCH} commit ${commit_sha}: only ${FEED_REL_PATH} is allowed"
    fi

    git -C "$repo_dir" show "${commit_sha}:${FEED_REL_PATH}" > "${tmp_dir}/commit.json" \
      || die "missing feed file at commit ${commit_sha}"
    local commit_auth_obj
    commit_auth_obj="$(extract_auth_envelope "${tmp_dir}/commit.json")"

    if [[ "$commit_auth_obj" != "$tip_auth_obj" ]]; then
      break
    fi

    local subject
    subject="$(git -C "$repo_dir" log -1 --format='%s' "$commit_sha")"
    origin_commit="$commit_sha"
    if [[ "$subject" == "chore(app-update): authorize "* ]]; then
      break
    fi
    if [[ "$subject" != "chore(app-update): renew lease "* ]]; then
      die "unexpected non-renewal commit ${commit_sha} on top of authorization revision ${tip_rev}: ${subject}"
    fi
  done < <(git -C "$repo_dir" rev-list --first-parent "$tip_sha")

  [[ "$seen_commits" -gt 0 && -n "$origin_commit" ]] || die "empty provenance history"

  local origin_msg origin_subject
  origin_subject="$(git -C "$repo_dir" log -1 --format='%s' "$origin_commit")"
  origin_msg="$(git -C "$repo_dir" log -1 --format='%B' "$origin_commit")"

  if [[ "$origin_subject" != "chore(app-update): authorize "* ]]; then
    die "origin commit ${origin_commit} for revision ${tip_rev} is not an authorized approval commit"
  fi
  grep -Fxq "Authorization-Revision: ${tip_rev}" <<< "$origin_msg" \
    || die "origin commit ${origin_commit} missing matching Authorization-Revision trailer"
  grep -Fxq "Authorization-Artifact: ${tip_artifact}" <<< "$origin_msg" \
    || die "origin commit ${origin_commit} missing matching Authorization-Artifact trailer"
  grep -Fxq "Authorization-Sha256: ${tip_sha256}" <<< "$origin_msg" \
    || die "origin commit ${origin_commit} missing matching Authorization-Sha256 trailer"

  printf 'origin_commit=%s\n' "$origin_commit"
  printf 'revision=%s\n' "$tip_rev"
  printf 'artifact=%s\n' "$tip_artifact"
  printf 'sha256=%s\n' "$tip_sha256"
}

extract_auth_envelope() {
  # Extract exact `authorization` payload+signature tuple deterministically via
  # byte-level JSON parsing (jq or python) so whitespace cannot spoof equality.
  local file="$1"
  if command -v jq >/dev/null 2>&1; then
    jq -c '{payload: .authorization.payload, signature: .authorization.signature}' "$file" | tr -d '\r'
  elif command -v python3 >/dev/null 2>&1; then
    python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1],"rb")); a=d["authorization"]; print(json.dumps({"payload":a["payload"],"signature":a["signature"]},separators=(",",":")))' "$file" | tr -d '\r'
  elif command -v python >/dev/null 2>&1; then
    python -I -c 'import json,sys; d=json.load(open(sys.argv[1],"rb")); a=d["authorization"]; print(json.dumps({"payload":a["payload"],"signature":a["signature"]},separators=(",",":")))' "$file" | tr -d '\r'
  else
    die "jq or python is required to inspect authorization envelope"
  fi
}

extract_auth_revision() {
  local file="$1"
  if command -v jq >/dev/null 2>&1; then
    jq -r '.authorization.payload | @base64d | fromjson | .revision' "$file" | tr -d '\r'
  elif command -v python3 >/dev/null 2>&1; then
    python3 -I -c 'import base64,json,sys; d=json.load(open(sys.argv[1],"rb")); p=json.loads(base64.b64decode(d["authorization"]["payload"])); print(p["revision"])' "$file" | tr -d '\r'
  elif command -v python >/dev/null 2>&1; then
    python -I -c 'import base64,json,sys; d=json.load(open(sys.argv[1],"rb")); p=json.loads(base64.b64decode(d["authorization"]["payload"])); print(p["revision"])' "$file" | tr -d '\r'
  else
    die "jq or python is required to inspect authorization revision"
  fi
}

extract_auth_issued_at() {
  local file="$1"
  if command -v jq >/dev/null 2>&1; then
    jq -r '.authorization.payload | @base64d | fromjson | .issuedAt' "$file" | tr -d '\r'
  elif command -v python3 >/dev/null 2>&1; then
    python3 -I -c 'import base64,json,sys; d=json.load(open(sys.argv[1],"rb")); p=json.loads(base64.b64decode(d["authorization"]["payload"])); print(p["issuedAt"])' "$file" | tr -d '\r'
  elif command -v python >/dev/null 2>&1; then
    python -I -c 'import base64,json,sys; d=json.load(open(sys.argv[1],"rb")); p=json.loads(base64.b64decode(d["authorization"]["payload"])); print(p["issuedAt"])' "$file" | tr -d '\r'
  else
    die "jq or python is required to inspect authorization issuedAt"
  fi
}

extract_lease_issued_at() {
  local file="$1"
  if command -v jq >/dev/null 2>&1; then
    jq -r 'if .lease == null then "" else (.lease.payload | @base64d | fromjson | .issuedAt) end' "$file" | tr -d '\r'
  elif command -v python3 >/dev/null 2>&1; then
    python3 -I -c 'import base64,json,sys; d=json.load(open(sys.argv[1],"rb")); l=d.get("lease"); print("" if l is None else json.loads(base64.b64decode(l["payload"]))["issuedAt"])' "$file" | tr -d '\r'
  elif command -v python >/dev/null 2>&1; then
    python -I -c 'import base64,json,sys; d=json.load(open(sys.argv[1],"rb")); l=d.get("lease"); print("" if l is None else json.loads(base64.b64decode(l["payload"]))["issuedAt"])' "$file" | tr -d '\r'
  else
    die "jq or python is required to inspect lease issuedAt"
  fi
}

verify_feed_signature_at_valid_time() {
  local cli="$1"
  local feed_file="$2"
  local auth_pub="$3"
  local lease_pub="$4"
  local now="$5"
  local kv_out
  if kv_out="$(verify_feed_kv "$cli" "$feed_file" "$auth_pub" "$lease_pub" "$now" 2>/dev/null)"; then
    printf '%s\n' "$kv_out"
    return 0
  fi
  local check_time
  check_time="$(extract_lease_issued_at "$feed_file")"
  if [[ -z "$check_time" ]]; then
    check_time="$(extract_auth_issued_at "$feed_file")"
  fi
  validate_uint "check_time" "$check_time"
  verify_feed_kv "$cli" "$feed_file" "$auth_pub" "$lease_pub" "$check_time"
}

# Decide whether renewal is due and report 72-hour expiry warning state.
cmd_check_renewal_window() {
  local cli="" feed_file="" auth_pub="" lease_pub="" now="" force="false"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --cli) cli="$2"; shift 2 ;;
      --feed) feed_file="$2"; shift 2 ;;
      --authorization-public-key) auth_pub="$2"; shift 2 ;;
      --lease-public-key) lease_pub="$2"; shift 2 ;;
      --now) now="$2"; shift 2 ;;
      --force) force="$2"; shift 2 ;;
      *) die "unknown option for check-renewal-window: $1" ;;
    esac
  done
  [[ -n "$cli" && -n "$feed_file" && -n "$auth_pub" && -n "$lease_pub" ]] || die "missing arguments for check-renewal-window"
  if [[ -z "$now" ]]; then
    now="$(date -u +%s)"
  fi
  validate_uint "now" "$now"

  local kv
  kv="$(verify_feed_signature_at_valid_time "$cli" "$feed_file" "$auth_pub" "$lease_pub" "$now")"
  local status revision issued_at max_not_after artifact size sha256 lease_seq lease_issued lease_expires
  status="$(kv_get "$kv" "status")"
  revision="$(kv_get "$kv" "revision")"
  issued_at="$(kv_get "$kv" "issuedAt")"

  printf 'status=%s\n' "$status"
  printf 'revision=%s\n' "$revision"

  if [[ "$status" != "enabled" ]]; then
    printf 'should_renew=false\n'
    printf 'reason=disabled\n'
    printf 'warn_72h=false\n'
    return 0
  fi

  max_not_after="$(kv_get "$kv" "maxNotAfter")"
  artifact="$(kv_get "$kv" "artifact")"
  size="$(kv_get "$kv" "size")"
  sha256="$(kv_get "$kv" "sha256")"
  printf 'max_not_after=%s\n' "$max_not_after"
  printf 'artifact=%s\n' "$artifact"
  printf 'size=%s\n' "$size"
  printf 'sha256=%s\n' "$sha256"

  if (( now < issued_at )); then
    die "authorization is not yet valid (issuedAt=${issued_at}, now=${now})"
  fi
  local hard_limit=$((issued_at + 365 * 86400))
  local effective_cap="$max_not_after"
  if (( hard_limit < effective_cap )); then
    effective_cap="$hard_limit"
  fi

  local auth_remaining=$((effective_cap - now))
  if (( auth_remaining <= 0 )); then
    printf 'should_renew=false\n'
    printf 'reason=authorization_expired\n'
    printf 'warn_72h=true\n'
    return 0
  fi

  local warn_72h="false"
  if (( auth_remaining <= WARN_WINDOW_SECONDS )); then
    warn_72h="true"
  fi

  if lease_seq="$(kv_get "$kv" "leaseSequence")"; then
    lease_issued="$(kv_get "$kv" "leaseIssuedAt")"
    lease_expires="$(kv_get "$kv" "leaseExpiresAt")"
    printf 'lease_sequence=%s\n' "$lease_seq"
    printf 'lease_issued_at=%s\n' "$lease_issued"
    printf 'lease_expires_at=%s\n' "$lease_expires"

    local lease_remaining=$((lease_expires - now))
    if (( lease_remaining <= WARN_WINDOW_SECONDS )); then
      warn_72h="true"
    fi
    printf 'warn_72h=%s\n' "$warn_72h"

    if (( lease_expires >= effective_cap )); then
      # Already leased right up to the hard cap; do not mint a redundant lease.
      printf 'should_renew=false\n'
      printf 'reason=at_hard_cap\n'
      return 0
    fi

    local elapsed=$((now - lease_issued))
    if [[ "$force" == "true" ]] || (( lease_remaining <= 0 )) || (( elapsed >= RENEW_CADENCE_SECONDS )) || (( lease_remaining <= WARN_WINDOW_SECONDS )); then
      printf 'should_renew=true\n'
      if [[ "$force" == "true" ]]; then
        printf 'reason=manual_force\n'
      elif (( lease_remaining <= 0 )); then
        printf 'reason=lease_expired_authorization_still_valid\n'
      elif (( lease_remaining <= WARN_WINDOW_SECONDS )); then
        printf 'reason=expiring_within_72h\n'
      else
        printf 'reason=cadence_7d_elapsed\n'
      fi
    else
      printf 'should_renew=false\n'
      printf 'reason=lease_fresh\n'
    fi
  else
    # Enabled authorization with no lease yet: needs initial lease.
    printf 'lease_sequence=none\n'
    printf 'warn_72h=true\n'
    printf 'should_renew=true\n'
    printf 'reason=missing_lease\n'
  fi
}

# Verify a local artifact file matches expected canonical name, size, and SHA-256.
cmd_verify_artifact() {
  local tag="" artifact="" expected_size="" expected_sha256=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --tag) tag="$2"; shift 2 ;;
      --artifact) artifact="$2"; shift 2 ;;
      --expected-size) expected_size="$2"; shift 2 ;;
      --expected-sha256) expected_sha256="$2"; shift 2 ;;
      *) die "unknown option for verify-artifact: $1" ;;
    esac
  done
  [[ -n "$tag" && -n "$artifact" ]] || die "missing --tag or --artifact"
  [[ -f "$artifact" && ! -L "$artifact" ]] || die "artifact must be a regular non-symlink file"

  local expected_name actual_name
  expected_name="$(canonical_asset_name "$tag")"
  actual_name="$(basename "$artifact")"
  [[ "$actual_name" == "$expected_name" ]] || die "artifact name mismatch: expected ${expected_name}, got ${actual_name}"

  local actual_size actual_sha256
  actual_size="$(file_size_bytes "$artifact")"
  if (( actual_size <= 0 || actual_size > MAX_ARTIFACT_BYTES )); then
    die "artifact size out of allowed range (1..=${MAX_ARTIFACT_BYTES}): ${actual_size}"
  fi
  actual_sha256="$(file_sha256 "$artifact")"
  validate_sha256_hex "$actual_sha256"

  if [[ -n "$expected_size" ]]; then
    validate_uint "expected-size" "$expected_size"
    [[ "$actual_size" == "$expected_size" ]] \
      || die "artifact size mismatch: expected ${expected_size}, got ${actual_size}"
  fi
  if [[ -n "$expected_sha256" ]]; then
    validate_sha256_hex "$expected_sha256"
    [[ "$actual_sha256" == "$expected_sha256" ]] \
      || die "artifact sha256 mismatch: expected ${expected_sha256}, got ${actual_sha256}"
  fi

  printf 'name=%s\n' "$actual_name"
  printf 'size=%s\n' "$actual_size"
  printf 'sha256=%s\n' "$actual_sha256"
}

# Atomically (non-force, parent-checked) publish a verified feed to a Git remote's
# `app-update-live` branch.
#
# Guardrails:
# - Never uses `--force` or `--force-with-lease`. Only fast-forward pushes on
#   top of the verified current parent commit (or orphan creation when branch
#   does not exist yet).
# - Re-reads remote head right before commit and verifies `--expected-parent`
#   (when given) and `--expected-auth-revision` / `--expected-auth-sha256`
#   before creating the commit. If a renewal raced with an authorization,
#   `--allow-lease-only-advance true` permits re-reading the newer head only
#   when the authorization envelope itself did not change; if the authorization
#   changed or was disabled, fails hard so manual re-approval is required.
cmd_publish_feed() {
  local remote="" branch="$FEED_BRANCH" feed_file="" cli="" auth_pub="" lease_pub="" now=""
  local expected_parent="" expected_auth_revision="" expected_auth_digest=""
  local allow_lease_only_advance="false" require_lease="true"
  local commit_subject="" commit_trailers="" author_name="Browser Harbor Release Bot" author_email="app-update-bot@users.noreply.github.com"

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --remote) remote="$2"; shift 2 ;;
      --branch) branch="$2"; shift 2 ;;
      --feed) feed_file="$2"; shift 2 ;;
      --cli) cli="$2"; shift 2 ;;
      --authorization-public-key) auth_pub="$2"; shift 2 ;;
      --lease-public-key) lease_pub="$2"; shift 2 ;;
      --now) now="$2"; shift 2 ;;
      --expected-parent) expected_parent="$2"; shift 2 ;;
      --expected-auth-revision) expected_auth_revision="$2"; shift 2 ;;
      --expected-auth-digest) expected_auth_digest="$2"; shift 2 ;;
      --allow-lease-only-advance) allow_lease_only_advance="$2"; shift 2 ;;
      --require-lease) require_lease="$2"; shift 2 ;;
      --subject) commit_subject="$2"; shift 2 ;;
      --trailers) commit_trailers="$2"; shift 2 ;;
      --author-name) author_name="$2"; shift 2 ;;
      --author-email) author_email="$2"; shift 2 ;;
      *) die "unknown option for publish-feed: $1" ;;
    esac
  done

  [[ -n "$remote" && -n "$feed_file" && -n "$cli" && -n "$auth_pub" && -n "$lease_pub" && -n "$commit_subject" ]] \
    || die "missing required options for publish-feed"
  [[ -f "$feed_file" ]] || die "feed file not found: ${feed_file}"
  if [[ -z "$now" ]]; then
    now="$(date -u +%s)"
  fi
  validate_uint "now" "$now"

  local feed_size
  feed_size="$(file_size_bytes "$feed_file")"
  (( feed_size > 0 && feed_size <= MAX_FEED_BYTES )) || die "feed exceeds 32 KiB limit"

  # Strictly verify the candidate feed before touching any Git ref.
  local new_kv
  new_kv="$(verify_feed_kv "$cli" "$feed_file" "$auth_pub" "$lease_pub" "$now")"
  local new_status new_rev new_lease
  new_status="$(kv_get "$new_kv" "status")"
  new_rev="$(kv_get "$new_kv" "revision")"
  if [[ "$new_status" == "enabled" && "$require_lease" == "true" ]]; then
    new_lease="$(kv_get "$new_kv" "leaseSequence" || true)"
    [[ -n "$new_lease" && "$new_lease" != "none" ]] \
      || die "refusing to publish enabled feed without a verified lease"
  fi
  if [[ "$new_status" == "disabled" ]]; then
    new_lease="$(kv_get "$new_kv" "lease" || true)"
    [[ "$new_lease" == "none" ]] || die "disabled feed must not carry a lease"
  fi

  # Check if the current head is expired or valid. For an authorization/disable
  # publish, the previous head may already have expired (e.g. re-authorizing
  # after the 365-day cap or disabling an expired feed), so verify signatures
  # against the previous head's own issuedAt when needed while still enforcing
  # strict Ed25519 verification via `app_update_feed verify`.
  verify_existing_head_kv() {
    local head_file="$1"
    verify_feed_signature_at_valid_time "$cli" "$head_file" "$auth_pub" "$lease_pub" "$now"
  }

  local work_dir
  work_dir="$(mktemp -d)"
  CLEANUP_DIRS+=("$work_dir")

  git init -q "$work_dir"
  git -C "$work_dir" config user.name "$author_name"
  git -C "$work_dir" config user.email "$author_email"
  git -C "$work_dir" config core.autocrlf false
  git -C "$work_dir" config core.safecrlf false
  git -C "$work_dir" remote add origin "$remote"

  local remote_head=""
  remote_head="$(git -C "$work_dir" ls-remote origin "refs/heads/${branch}" | awk 'NR==1 {print $1}')"

  if [[ -z "$remote_head" ]]; then
    if [[ -n "$expected_parent" && "$expected_parent" != "none" ]]; then
      die "remote branch ${branch} disappeared (expected parent ${expected_parent})"
    fi
    git -C "$work_dir" checkout --orphan "$branch" -q
  else
    git -C "$work_dir" fetch -q --depth=1 origin "refs/heads/${branch}:refs/remotes/origin/${branch}"
    local fetched_head
    fetched_head="$(git -C "$work_dir" rev-parse "refs/remotes/origin/${branch}")"

    if [[ -n "$expected_parent" ]]; then
      if [[ "$expected_parent" == "none" ]]; then
        die "remote branch ${branch} already exists at ${fetched_head}; expected empty branch"
      fi
      if [[ "$fetched_head" != "$expected_parent" ]]; then
        if [[ "$allow_lease_only_advance" != "true" ]]; then
          die "stale head: remote ${branch} moved from ${expected_parent} to ${fetched_head}"
        fi
        # Re-read the current remote feed and verify only the lease advanced while
        # the authorization envelope stayed identical to the approved baseline.
        git -C "$work_dir" show "${fetched_head}:${FEED_REL_PATH}" > "${work_dir}/current.json" \
          || die "remote head ${fetched_head} missing ${FEED_REL_PATH}"
        local cur_kv cur_rev cur_env_hash
        cur_kv="$(verify_existing_head_kv "${work_dir}/current.json")"
        cur_rev="$(kv_get "$cur_kv" "revision")"
        cur_env_hash="$(extract_auth_envelope "${work_dir}/current.json" | sha256sum | awk '{print $1}')"
        if [[ -n "$expected_auth_revision" && "$cur_rev" != "$expected_auth_revision" ]]; then
          die "authorization revision changed from ${expected_auth_revision} to ${cur_rev} during approval; re-approval required"
        fi
        if [[ -n "$expected_auth_digest" && "$cur_env_hash" != "$expected_auth_digest" ]]; then
          die "authorization envelope changed while awaiting approval; re-approval required"
        fi
      fi
    fi

    # Guard against regressing revision or overwriting a withdrawal even if no
    # expected_parent was supplied.
    git -C "$work_dir" show "${fetched_head}:${FEED_REL_PATH}" > "${work_dir}/head.json" \
      || die "remote head ${fetched_head} missing ${FEED_REL_PATH}"
    local head_kv head_rev head_status head_lease
    head_kv="$(verify_existing_head_kv "${work_dir}/head.json")"
    head_rev="$(kv_get "$head_kv" "revision")"
    head_status="$(kv_get "$head_kv" "status")"

    if (( new_rev < head_rev )); then
      die "refusing to regress authorization revision from ${head_rev} to ${new_rev}"
    fi
    if (( new_rev == head_rev )); then
      # Same revision is only valid for a lease renewal on an enabled authorization
      # with identical authorization envelope and strictly higher lease sequence.
      if [[ "$head_status" != "enabled" || "$new_status" != "enabled" ]]; then
        die "cannot publish revision ${new_rev} over status ${head_status}"
      fi
      local head_env new_env
      head_env="$(extract_auth_envelope "${work_dir}/head.json")"
      new_env="$(extract_auth_envelope "$feed_file")"
      [[ "$head_env" == "$new_env" ]] \
        || die "authorization envelope conflict at revision ${new_rev}"
      head_lease="$(kv_get "$head_kv" "leaseSequence" || echo "0")"
      new_lease="$(kv_get "$new_kv" "leaseSequence" || echo "0")"
      if (( new_lease <= head_lease )); then
        die "refusing to publish non-increasing lease sequence ${new_lease} over ${head_lease}"
      fi
    fi

    git -C "$work_dir" checkout -q -b "$branch" "$fetched_head"
  fi

  # Ensure the branch tree contains ONLY assets/app-update.json.
  git -C "$work_dir" rm -rfq --ignore-unmatch .
  mkdir -p "${work_dir}/assets"
  cp "$feed_file" "${work_dir}/${FEED_REL_PATH}"
  git -C "$work_dir" add "${FEED_REL_PATH}"

  local msg="${commit_subject}"
  if [[ -n "$commit_trailers" ]]; then
    msg="${msg}"$'\n\n'"${commit_trailers}"
  fi
  git -C "$work_dir" commit -q -m "$msg"

  # Strictly non-force push: if another writer pushed in the meantime, Git
  # rejects this push with non-fast-forward and nothing is overwritten.
  git -C "$work_dir" push -q origin "HEAD:refs/heads/${branch}"

  local published_sha
  published_sha="$(git -C "$work_dir" rev-parse HEAD)"
  printf 'published_sha=%s\n' "$published_sha"
  printf 'revision=%s\n' "$new_rev"
  printf 'status=%s\n' "$new_status"
}

# Mirror ONLY `app-update-live` from a source Git remote to a destination Git
# remote without force-pushing, ensuring destination is never moved backwards
# or overwritten if it diverged / is ahead.
cmd_mirror_branch() {
  local source_remote="" dest_remote="" branch="$FEED_BRANCH"
  local cli="" auth_pub="" lease_pub="" now=""

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --source) source_remote="$2"; shift 2 ;;
      --dest) dest_remote="$2"; shift 2 ;;
      --branch) branch="$2"; shift 2 ;;
      --cli) cli="$2"; shift 2 ;;
      --authorization-public-key) auth_pub="$2"; shift 2 ;;
      --lease-public-key) lease_pub="$2"; shift 2 ;;
      --now) now="$2"; shift 2 ;;
      *) die "unknown option for mirror-branch: $1" ;;
    esac
  done

  [[ -n "$source_remote" && -n "$dest_remote" && -n "$cli" && -n "$auth_pub" && -n "$lease_pub" ]] \
    || die "missing required options for mirror-branch"
  if [[ -z "$now" ]]; then
    now="$(date -u +%s)"
  fi
  validate_uint "now" "$now"

  local work_dir
  work_dir="$(mktemp -d)"
  CLEANUP_DIRS+=("$work_dir")

  git init -q "$work_dir"
  git -C "$work_dir" remote add source "$source_remote"
  git -C "$work_dir" remote add dest "$dest_remote"

  local source_sha
  source_sha="$(git -C "$work_dir" ls-remote source "refs/heads/${branch}" | awk 'NR==1 {print $1}')"
  [[ -n "$source_sha" ]] || die "canonical source branch ${branch} does not exist"

  # Fetch full first-parent history needed to prove ancestry and verify tree.
  git -C "$work_dir" fetch -q source "refs/heads/${branch}:refs/remotes/source/${branch}"
  source_sha="$(git -C "$work_dir" rev-parse "refs/remotes/source/${branch}")"

  # Verify the canonical source commit contains only assets/app-update.json and
  # passes strict dual-signature verification.
  local tree_paths
  tree_paths="$(git -C "$work_dir" ls-tree -r --name-only "$source_sha")"
  [[ "$tree_paths" == "$FEED_REL_PATH" ]] \
    || die "canonical ${branch} commit ${source_sha} contains unexpected files"

  git -C "$work_dir" show "${source_sha}:${FEED_REL_PATH}" > "${work_dir}/source-feed.json"
  verify_feed_kv "$cli" "${work_dir}/source-feed.json" "$auth_pub" "$lease_pub" "$now" >/dev/null

  local dest_sha
  dest_sha="$(git -C "$work_dir" ls-remote dest "refs/heads/${branch}" | awk 'NR==1 {print $1}')"

  if [[ "$dest_sha" == "$source_sha" ]]; then
    printf 'source_sha=%s\n' "$source_sha"
    printf 'dest_sha=%s\n' "$dest_sha"
    printf 'pushed=false\n'
    return 0
  fi

  if [[ -n "$dest_sha" ]]; then
    # Fetch destination head and ensure source is a strict descendant (fast-forward).
    git -C "$work_dir" fetch -q dest "refs/heads/${branch}:refs/remotes/dest/${branch}"
    if ! git -C "$work_dir" merge-base --is-ancestor "refs/remotes/dest/${branch}" "refs/remotes/source/${branch}"; then
      die "refusing non-fast-forward mirror: destination ${dest_sha} is not an ancestor of canonical source ${source_sha}"
    fi
  fi

  # Strictly non-force push. If destination moved concurrently, push fails safely.
  git -C "$work_dir" push -q dest "${source_sha}:refs/heads/${branch}"

  local final_dest_sha
  final_dest_sha="$(git -C "$work_dir" ls-remote dest "refs/heads/${branch}" | awk 'NR==1 {print $1}')"
  [[ "$final_dest_sha" == "$source_sha" ]] \
    || die "mirror post-push ref check failed: expected ${source_sha}, got ${final_dest_sha}"

  printf 'source_sha=%s\n' "$source_sha"
  printf 'dest_sha=%s\n' "$final_dest_sha"
  printf 'pushed=true\n'
}

# Verify two downloaded feed files (GitHub + Gitee) match the expected canonical
# bytes byte-for-byte (same SHA-256 and exact length) and pass strict signature
# verification. Same-size different bytes MUST fail.
cmd_verify_mirror_bytes() {
  local expected_file="" github_file="" gitee_file="" cli="" auth_pub="" lease_pub="" now=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --expected) expected_file="$2"; shift 2 ;;
      --github) github_file="$2"; shift 2 ;;
      --gitee) gitee_file="$2"; shift 2 ;;
      --cli) cli="$2"; shift 2 ;;
      --authorization-public-key) auth_pub="$2"; shift 2 ;;
      --lease-public-key) lease_pub="$2"; shift 2 ;;
      --now) now="$2"; shift 2 ;;
      *) die "unknown option for verify-mirror-bytes: $1" ;;
    esac
  done

  [[ -n "$expected_file" && -n "$github_file" && -n "$gitee_file" && -n "$cli" && -n "$auth_pub" && -n "$lease_pub" ]] \
    || die "missing required options for verify-mirror-bytes"
  [[ -f "$expected_file" && -f "$github_file" && -f "$gitee_file" ]] \
    || die "one or more feed files do not exist"
  if [[ -z "$now" ]]; then
    now="$(date -u +%s)"
  fi
  validate_uint "now" "$now"

  local exp_size gh_size gt_size exp_sha gh_sha gt_sha
  exp_size="$(file_size_bytes "$expected_file")"
  gh_size="$(file_size_bytes "$github_file")"
  gt_size="$(file_size_bytes "$gitee_file")"

  (( exp_size > 0 && exp_size <= MAX_FEED_BYTES )) || die "expected feed exceeds 32 KiB"
  [[ "$gh_size" == "$exp_size" ]] || die "GitHub feed size mismatch: expected ${exp_size}, got ${gh_size}"
  [[ "$gt_size" == "$exp_size" ]] || die "Gitee feed size mismatch: expected ${exp_size}, got ${gt_size}"

  exp_sha="$(file_sha256 "$expected_file")"
  gh_sha="$(file_sha256 "$github_file")"
  gt_sha="$(file_sha256 "$gitee_file")"

  [[ "$gh_sha" == "$exp_sha" ]] || die "GitHub feed SHA-256 mismatch: expected ${exp_sha}, got ${gh_sha}"
  [[ "$gt_sha" == "$exp_sha" ]] || die "Gitee feed SHA-256 mismatch: expected ${exp_sha}, got ${gt_sha}"

  # Independently verify signatures on both downloaded payloads.
  local gh_kv gt_kv
  gh_kv="$(verify_feed_kv "$cli" "$github_file" "$auth_pub" "$lease_pub" "$now")"
  gt_kv="$(verify_feed_kv "$cli" "$gitee_file" "$auth_pub" "$lease_pub" "$now")"

  [[ "$gh_kv" == "$gt_kv" ]] || die "GitHub and Gitee verified summaries diverged"

  printf 'feed_size=%s\n' "$exp_size"
  printf 'feed_sha256=%s\n' "$exp_sha"
  printf 'github_verified=true\n'
  printf 'gitee_verified=true\n'
  printf '%s\n' "$gh_kv"
}


# Print the decoded authorization revision and canonical envelope digest even
# when the current wall clock is outside the lease/authorization validity window.
cmd_inspect_feed() {
  local feed_file=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --feed) feed_file="$2"; shift 2 ;;
      *) die "unknown option for inspect-feed: $1" ;;
    esac
  done
  [[ -n "$feed_file" && -f "$feed_file" ]] || die "inspect-feed requires an existing --feed file"
  local revision digest
  revision="$(extract_auth_revision "$feed_file")"
  digest="$(extract_auth_envelope "$feed_file" | sha256sum | awk '{print $1}')"
  printf 'revision=%s\nauth_digest=%s\n' "$revision" "$digest"
}

# Inspect the JSON returned by `gh release view --json isDraft,isPrerelease,assets`.
# Fails closed unless the named canonical asset appears exactly once with a numeric size.
cmd_inspect_release() {
  local release_file="" asset_name=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --release) release_file="$2"; shift 2 ;;
      --asset-name) asset_name="$2"; shift 2 ;;
      *) die "unknown option for inspect-release: $1" ;;
    esac
  done
  [[ -n "$release_file" && -f "$release_file" && -n "$asset_name" ]] \
    || die "inspect-release requires --release and --asset-name"
  local py
  if command -v python3 >/dev/null 2>&1; then
    py="python3"
  elif command -v python >/dev/null 2>&1; then
    py="python"
  else
    die "python is required to inspect GitHub release metadata"
  fi
  "$py" -I - "$release_file" "$asset_name" <<'PYEOF'
import json
import sys

def out(text):
    sys.stdout.buffer.write((text + "\n").encode("ascii"))

path, wanted = sys.argv[1], sys.argv[2]
with open(path, "rb") as handle:
    data = json.load(handle)

def boolean(name):
    value = data.get(name)
    if not isinstance(value, bool):
        raise SystemExit("release metadata missing boolean " + name)
    return "true" if value else "false"

assets = data.get("assets")
if not isinstance(assets, list):
    raise SystemExit("release metadata missing assets list")
matches = [a for a in assets if isinstance(a, dict) and a.get("name") == wanted]
out("is_draft=" + boolean("isDraft"))
out("is_prerelease=" + boolean("isPrerelease"))
out("asset_count=" + str(len(matches)))
if len(matches) == 1:
    size = matches[0].get("size")
    if not isinstance(size, int) or isinstance(size, bool) or size <= 0:
        raise SystemExit("canonical asset size is missing or invalid")
    out("asset_size=" + str(size))
PYEOF
}

main() {
  require_cmd git
  require_cmd sha256sum
  local subcmd="${1:-}"
  shift || true
  case "$subcmd" in
    check-provenance) cmd_check_provenance "$@" ;;
    check-renewal-window) cmd_check_renewal_window "$@" ;;
    verify-artifact) cmd_verify_artifact "$@" ;;
    publish-feed) cmd_publish_feed "$@" ;;
    mirror-branch) cmd_mirror_branch "$@" ;;
    verify-mirror-bytes) cmd_verify_mirror_bytes "$@" ;;
    inspect-feed) cmd_inspect_feed "$@" ;;
    inspect-release) cmd_inspect_release "$@" ;;
    *)
      die "usage: feed-ops.sh <check-provenance|check-renewal-window|verify-artifact|publish-feed|mirror-branch|verify-mirror-bytes|inspect-feed|inspect-release> [options]"
      ;;
  esac
}

main "$@"
