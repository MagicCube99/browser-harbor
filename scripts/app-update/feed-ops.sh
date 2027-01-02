#!/usr/bin/env bash
set -euo pipefail

# Offline feed operations for Browser Harbor's single-key app-update feed.
#
# Signing stays inside `app_update_feed`; this script handles strict inspection,
# artifact checks, non-force Git publishing, Gitee mirroring and dual-site byte
# verification. It never prints private keys and never force-pushes.

readonly FEED_BRANCH="app-update-live"
readonly FEED_REL_PATH="assets/app-update.json"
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
  local label="$1" value="$2"
  if [[ ! "$value" =~ ^[0-9]+$ ]]; then
    die "invalid integer for ${label}"
  fi
}

file_size_bytes() {
  wc -c < "$1" | tr -d '[:space:]'
}

file_sha256() {
  # GNU sha256sum prefixes the hash with a backslash when the path contains a
  # backslash (for example a Windows runner temp path); remove that escape and CR.
  sha256sum "$1" | awk '{print $1}' | tr -d '\\\r'
}

parse_verify_line() {
  local token key value
  for token in $1; do
    if [[ "$token" == *=* ]]; then
      key="${token%%=*}"
      value="${token#*=}"
      printf '%s=%s\n' "$key" "$value"
    fi
  done
}

verify_feed_kv() {
  local cli="$1" feed_file="$2" public_key="$3" now="$4" out
  if ! out="$("$cli" verify --feed "$feed_file" --public-key "$public_key" --now "$now")"; then
    return 1
  fi
  parse_verify_line "$out"
}

kv_get() {
  local kv="$1" want="$2" line
  while IFS= read -r line; do
    if [[ "${line%%=*}" == "$want" ]]; then
      printf '%s' "${line#*=}"
      return 0
    fi
  done <<< "$kv"
  return 1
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

verify_feed_signature_at_valid_time() {
  local cli="$1" feed_file="$2" public_key="$3" now="$4" kv_out check_time
  if kv_out="$(verify_feed_kv "$cli" "$feed_file" "$public_key" "$now" 2>/dev/null)"; then
    printf '%s\n' "$kv_out"
    return 0
  fi
  check_time="$(extract_auth_issued_at "$feed_file")"
  validate_uint "check_time" "$check_time"
  verify_feed_kv "$cli" "$feed_file" "$public_key" "$check_time"
}

cmd_inspect_feed() {
  local feed_file=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --feed) feed_file="$2"; shift 2 ;;
      *) die "unknown option for inspect-feed: $1" ;;
    esac
  done
  [[ -n "$feed_file" && -f "$feed_file" ]] || die "inspect-feed requires an existing --feed file"
  printf 'revision=%s\n' "$(extract_auth_revision "$feed_file")"
}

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
  local expected_name actual_name actual_size actual_sha256
  expected_name="$(canonical_asset_name "$tag")"
  actual_name="$(basename "$artifact")"
  [[ "$actual_name" == "$expected_name" ]] \
    || die "artifact name mismatch: expected ${expected_name}, got ${actual_name}"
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

cmd_publish_feed() {
  local remote="" branch="$FEED_BRANCH" feed_file="" cli="" public_key="" now=""
  local expected_parent="" expected_auth_revision="" commit_subject="" commit_trailers=""

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --remote) remote="$2"; shift 2 ;;
      --branch) branch="$2"; shift 2 ;;
      --feed) feed_file="$2"; shift 2 ;;
      --cli) cli="$2"; shift 2 ;;
      --public-key) public_key="$2"; shift 2 ;;
      --now) now="$2"; shift 2 ;;
      --expected-parent) expected_parent="$2"; shift 2 ;;
      --expected-auth-revision) expected_auth_revision="$2"; shift 2 ;;
      --subject) commit_subject="$2"; shift 2 ;;
      --trailers) commit_trailers="$2"; shift 2 ;;
      *) die "unknown option for publish-feed: $1" ;;
    esac
  done

  [[ -n "$remote" && -n "$feed_file" && -n "$cli" && -n "$public_key" && -n "$commit_subject" ]] \
    || die "missing required options for publish-feed"
  [[ -f "$feed_file" ]] || die "feed file not found: ${feed_file}"
  if [[ -z "$now" ]]; then
    now="$(date -u +%s)"
  fi
  validate_uint "now" "$now"

  local feed_size
  feed_size="$(file_size_bytes "$feed_file")"
  (( feed_size > 0 && feed_size <= MAX_FEED_BYTES )) || die "feed exceeds 32 KiB limit"

  local new_kv new_status new_rev
  new_kv="$(verify_feed_kv "$cli" "$feed_file" "$public_key" "$now")"
  new_status="$(kv_get "$new_kv" "status")"
  new_rev="$(kv_get "$new_kv" "revision")"

  local work_dir
  work_dir="$(mktemp -d)"
  CLEANUP_DIRS+=("$work_dir")
  git init -q "$work_dir"
  git -C "$work_dir" config user.name "Browser Harbor Release Bot"
  git -C "$work_dir" config user.email "app-update-bot@users.noreply.github.com"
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
        die "remote branch ${branch} already exists at ${fetched_head}; expected an empty branch"
      fi
      if [[ "$fetched_head" != "$expected_parent" ]]; then
        die "stale head: remote ${branch} moved from ${expected_parent} to ${fetched_head}; re-run approval"
      fi
    fi
    git -C "$work_dir" show "${fetched_head}:${FEED_REL_PATH}" > "${work_dir}/head.json" \
      || die "remote head ${fetched_head} missing ${FEED_REL_PATH}"
    local head_kv head_rev
    head_kv="$(verify_feed_signature_at_valid_time "$cli" "${work_dir}/head.json" "$public_key" "$now")"
    head_rev="$(kv_get "$head_kv" "revision")"
    if [[ -n "$expected_auth_revision" && "$head_rev" != "$expected_auth_revision" ]]; then
      die "authorization revision changed from ${expected_auth_revision} to ${head_rev}; re-approval required"
    fi
    if (( new_rev <= head_rev )); then
      die "revision must increase: remote is ${head_rev}, candidate is ${new_rev}"
    fi
    git -C "$work_dir" checkout -q -b "$branch" "$fetched_head"
  fi

  git -C "$work_dir" rm -rfq --ignore-unmatch .
  mkdir -p "${work_dir}/assets"
  cp "$feed_file" "${work_dir}/${FEED_REL_PATH}"
  git -C "$work_dir" add "${FEED_REL_PATH}"
  local msg="${commit_subject}"
  if [[ -n "$commit_trailers" ]]; then
    msg="${msg}"$'\n\n'"${commit_trailers}"
  fi
  git -C "$work_dir" commit -q -m "$msg"
  git -C "$work_dir" push -q origin "HEAD:refs/heads/${branch}"

  printf 'published_sha=%s\n' "$(git -C "$work_dir" rev-parse HEAD)"
  printf 'revision=%s\n' "$new_rev"
  printf 'status=%s\n' "$new_status"
}

cmd_mirror_branch() {
  local source_remote="" dest_remote="" branch="$FEED_BRANCH"
  local cli="" public_key="" now=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --source) source_remote="$2"; shift 2 ;;
      --dest) dest_remote="$2"; shift 2 ;;
      --branch) branch="$2"; shift 2 ;;
      --cli) cli="$2"; shift 2 ;;
      --public-key) public_key="$2"; shift 2 ;;
      --now) now="$2"; shift 2 ;;
      *) die "unknown option for mirror-branch: $1" ;;
    esac
  done
  [[ -n "$source_remote" && -n "$dest_remote" && -n "$cli" && -n "$public_key" ]] \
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
  git -C "$work_dir" fetch -q source "refs/heads/${branch}:refs/remotes/source/${branch}"
  source_sha="$(git -C "$work_dir" rev-parse "refs/remotes/source/${branch}")"

  local tree_paths
  tree_paths="$(git -C "$work_dir" ls-tree -r --name-only "$source_sha")"
  [[ "$tree_paths" == "$FEED_REL_PATH" ]] \
    || die "canonical ${branch} commit ${source_sha} contains unexpected files"
  git -C "$work_dir" show "${source_sha}:${FEED_REL_PATH}" > "${work_dir}/source-feed.json"
  verify_feed_kv "$cli" "${work_dir}/source-feed.json" "$public_key" "$now" >/dev/null

  local dest_sha
  dest_sha="$(git -C "$work_dir" ls-remote dest "refs/heads/${branch}" | awk 'NR==1 {print $1}')"
  if [[ "$dest_sha" == "$source_sha" ]]; then
    printf 'source_sha=%s\ndest_sha=%s\npushed=false\n' "$source_sha" "$dest_sha"
    return 0
  fi
  if [[ -n "$dest_sha" ]]; then
    git -C "$work_dir" fetch -q dest "refs/heads/${branch}:refs/remotes/dest/${branch}"
    git -C "$work_dir" merge-base --is-ancestor "refs/remotes/dest/${branch}" "refs/remotes/source/${branch}" \
      || die "refusing non-fast-forward mirror: destination ${dest_sha} is not an ancestor of canonical source ${source_sha}"
  fi
  git -C "$work_dir" push -q dest "${source_sha}:refs/heads/${branch}"
  local final_dest_sha
  final_dest_sha="$(git -C "$work_dir" ls-remote dest "refs/heads/${branch}" | awk 'NR==1 {print $1}')"
  [[ "$final_dest_sha" == "$source_sha" ]] \
    || die "mirror post-push ref check failed: expected ${source_sha}, got ${final_dest_sha}"
  printf 'source_sha=%s\ndest_sha=%s\npushed=true\n' "$source_sha" "$final_dest_sha"
}

cmd_verify_mirror_bytes() {
  local expected_file="" github_file="" gitee_file="" cli="" public_key="" now=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --expected) expected_file="$2"; shift 2 ;;
      --github) github_file="$2"; shift 2 ;;
      --gitee) gitee_file="$2"; shift 2 ;;
      --cli) cli="$2"; shift 2 ;;
      --public-key) public_key="$2"; shift 2 ;;
      --now) now="$2"; shift 2 ;;
      *) die "unknown option for verify-mirror-bytes: $1" ;;
    esac
  done
  [[ -n "$expected_file" && -n "$github_file" && -n "$gitee_file" && -n "$cli" && -n "$public_key" ]] \
    || die "missing required options for verify-mirror-bytes"
  [[ -f "$expected_file" && -f "$github_file" && -f "$gitee_file" ]] \
    || die "one or more feed files do not exist"
  if [[ -z "$now" ]]; then
    now="$(date -u +%s)"
  fi
  validate_uint "now" "$now"
  local exp_size gh_size gt_size exp_sha gh_sha gt_sha gh_kv gt_kv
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
  gh_kv="$(verify_feed_kv "$cli" "$github_file" "$public_key" "$now")"
  gt_kv="$(verify_feed_kv "$cli" "$gitee_file" "$public_key" "$now")"
  [[ "$gh_kv" == "$gt_kv" ]] || die "GitHub and Gitee verified summaries diverged"
  printf 'feed_size=%s\n' "$exp_size"
  printf 'feed_sha256=%s\n' "$exp_sha"
  printf 'github_verified=true\ngitee_verified=true\n'
  printf '%s\n' "$gh_kv"
}

main() {
  require_cmd git
  require_cmd sha256sum
  local subcmd="${1:-}"
  shift || true
  case "$subcmd" in
    inspect-feed) cmd_inspect_feed "$@" ;;
    inspect-release) cmd_inspect_release "$@" ;;
    verify-artifact) cmd_verify_artifact "$@" ;;
    publish-feed) cmd_publish_feed "$@" ;;
    mirror-branch) cmd_mirror_branch "$@" ;;
    verify-mirror-bytes) cmd_verify_mirror_bytes "$@" ;;
    *)
      die "usage: feed-ops.sh <inspect-feed|inspect-release|verify-artifact|publish-feed|mirror-branch|verify-mirror-bytes> [options]"
      ;;
  esac
}

main "$@"
