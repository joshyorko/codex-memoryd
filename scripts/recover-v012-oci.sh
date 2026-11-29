#!/usr/bin/env bash
set -euo pipefail

repo=joshyorko/codex-memoryd
image=ghcr.io/$repo
tag=v0.1.2
commit=2a0d21a48224e2a36e9941564379c949da7935a0
run=46264621523
attempt=2
artifact=15313480507
bundle_sha=003b0855f50d7bcfad3038cbe911cab61f40e36568c89e999a5a7564532188bc
manifest_sha=322f4eeac21b24b000bd438559c9c79843709b835f7a3a9202bdb95843863d2e

require_dispatch() {
    test "${GITHUB_REPOSITORY:-}" = "$repo"
    test "${GITHUB_EVENT_NAME:-}" = workflow_dispatch
    test "${GITHUB_REF:-}" = refs/heads/master
    test "${RELEASE_TAG:-}" = "$tag"
    test "${APPROVED_COMMIT:-}" = "$commit"
}

require_protection() {
    test "${GITHUB_ACTOR:-}" = joshyorko
    test "${GITHUB_TRIGGERING_ACTOR:-}" = joshyorko
    local environment="repos/$repo/environments/memoryd-oci-recovery"
    gh api "$environment" |
        jq -e '
            .can_admins_bypass == false and
            .deployment_branch_policy.custom_branch_policies == true and
            .deployment_branch_policy.protected_branches == false and
            (.protection_rules | any(
                .type == "required_reviewers" and .prevent_self_review == false and
                (.reviewers | length == 1) and
                .reviewers[0].type == "User" and .reviewers[0].reviewer.login == "joshyorko"
            ))
        ' >/dev/null
    gh api --paginate --slurp "$environment/deployment-branch-policies?per_page=100" |
        jq -e '[.[].branch_policies[] | {name, type}] == [{"name":"master","type":"branch"}]' >/dev/null
}

verify_release() {
    local source=$1 work=$2 file
    test "$(git -C "$source" rev-parse HEAD)" = "$commit"
    mkdir "$work"
    gh api "repos/$repo/releases/tags/$tag" |
        jq -e --arg tag "$tag" '
            .id == 462376793 and .tag_name == $tag and .immutable == true and
            .draft == false and .prerelease == false
        ' >/dev/null
    python3 "$source/scripts/release_publish.py" verify-remote-tag --tag "$tag" --commit "$commit"
    gh release verify "$tag" --repo "$repo"
    gh api "repos/$repo/actions/artifacts/$artifact" |
        jq -e --arg digest "sha256:$bundle_sha" --arg commit "$commit" '
            .id == 15313480507 and .name == "verified-release-bundle-2" and
            .expired == false and .digest == $digest and
            .workflow_run.id == 46264621523 and .workflow_run.head_sha == $commit
        ' >/dev/null
    gh run download "$run" --repo "$repo" --name verified-release-bundle-2 --dir "$work/original"
    gh release download "$tag" --repo "$repo" --dir "$work/published"
    diff -qr "$work/original" "$work/published"
    python3 "$source/scripts/release_publish.py" verify-bundle --out "$work/published" \
        --commit "$commit" --version "${tag#v}" --lockfile "$source/Cargo.lock" \
        --run-id "$run" --run-attempt "$attempt" --ref "refs/tags/$tag"
    printf '%s  %s\n' "$manifest_sha" "$work/published/provenance.json" | sha256sum -c -
    for file in "$work/published/"*; do
        gh release verify-asset "$tag" "$file" --repo "$repo"
        gh attestation verify "$file" --repo "$repo" --source-digest "$commit" \
            --source-ref "refs/tags/$tag" --signer-workflow "$repo/.github/workflows/publish-release.yml" \
            --signer-digest "$commit" --deny-self-hosted-runners
    done
}

# Returns 10 only for an explicitly missing manifest. Other registry errors fail closed.
read_manifest() {
    local ref=$1 file=$2
    if skopeo inspect --no-creds --raw "docker://$image$ref" > "$file" 2> "$file.error"; then
        return 0
    fi
    if grep -Eq ': manifest unknown"?$' "$file.error"; then
        return 10
    fi
    cat "$file.error" >&2
    return 1
}

require_absent_index() {
    local status=0
    read_manifest ":$tag" "$1" || status=$?
    if [ "$status" -ne 10 ]; then
        echo "The version index must be absent. Refusing to replace it." >&2
        return 1
    fi
}

require_manifest_digest() {
    local expected=$1 file=$2
    printf '%s  %s\n' "${expected#sha256:}" "$file" | sha256sum -c -
}

verified_provenance() {
    local file=$1
    printf '%s  %s\n' "$manifest_sha" "$file" | sha256sum -c -
    jq -e '
        .oci_platform_digests == {
            "linux/amd64":"sha256:de15c17e9e185c139e35cdf3c60a27e492a250574624cb845033750d7dd5a39d",
            "linux/arm64":"sha256:cbb6f96479812d8d473219909a6368efaffd383e9d200fc78e88479dd10f86b2"
        }
    ' "$file" >/dev/null
}

prove_platform() (
    local source=$1 provenance=$2 arch=$3 out=$4 platform expected status=0
    local snapshot_proxy_pid port_file
    local -a snapshot_args=()
    case "$arch" in amd64|arm64) ;; *) return 1 ;; esac
    platform=linux/$arch
    test "$(git -C "$source" rev-parse HEAD)" = "$commit"
    verified_provenance "$provenance"
    expected="$(jq -er --arg p "$platform" '.oci_platform_digests[$p]' "$provenance")"
    mkdir "$out"
    read_manifest "@$expected" "$out/manifest.json" || status=$?
    if [ "$status" -eq 0 ]; then
        require_manifest_digest "$expected" "$out/manifest.json"
        return
    fi
    test "$status" -eq 10
    rm "$out/manifest.json" "$out/manifest.json.error"
    test "$(docker buildx version)" = "$(jq -er --arg p "$platform" '.oci_build_tools[$p].buildx' "$provenance")"
    test "$(docker buildx inspect --bootstrap | sed -n 's/^BuildKit version:[[:space:]]*//p')" = \
        "$(jq -er --arg p "$platform" '.oci_build_tools[$p].buildkit' "$provenance")"
    if [ "${RECOVERY_OPERATION:-}" = recover-v012-proof ]; then
        port_file="$out/snapshot-port"
        python3 scripts/debian-release-snapshot.py --port-file "$port_file" &
        snapshot_proxy_pid=$!
        trap 'kill "$snapshot_proxy_pid" 2>/dev/null || true; rm -f "$port_file"' EXIT
        for _ in {1..30}; do
            [ ! -s "$port_file" ] || break
            kill -0 "$snapshot_proxy_pid"
            sleep 1
        done
        [[ "$(cat "$port_file")" =~ ^[0-9]+$ ]]
        snapshot_args=(--network host --allow network.host
                       --build-arg "HTTP_PROXY=http://127.0.0.1:$(cat "$port_file")")
    fi
    docker buildx build --platform "$platform" "${snapshot_args[@]}" \
        --build-arg "SOURCE_DATE_EPOCH=$(git -C "$source" show -s --format=%ct HEAD)" \
        --label "org.opencontainers.image.source=https://github.com/$repo" \
        --label "org.opencontainers.image.version=$tag" \
        --label "org.opencontainers.image.revision=$commit" \
        --provenance=false --sbom=false --metadata-file "$out/build.json" \
        --output "type=oci,dest=$out/image.tar,rewrite-timestamp=true" "$source"
    test "$(jq -er '."containerimage.digest"' "$out/build.json")" = "$expected"
    python3 "$source/scripts/inspect_oci_layers.py" summarize --archive "$out/image.tar" \
        --manifest "$expected" >/dev/null
)

diagnose_platform() {
    local provenance=$1 arch=$2 proof=$3 original=$4 expected
    verified_provenance "$provenance" >&2
    expected="$(jq -er --arg p "linux/$arch" '.oci_platform_digests[$p]' "$provenance")"
    python3 scripts/inspect_oci_layers.py diagnose --archive "$proof/image.tar" \
        --actual-build "$proof/build.json" --expected "$original" \
        --platform "linux/$arch" --expected-manifest "$expected"
}

fetch_proofs() {
    local dest=$1 proof_run=46278841372 proof_head=bb4348ce2905b293047e426ecb252a226fab5efb
    local id name sha member output zip
    gh api "repos/$repo/actions/runs/$proof_run" |
        jq -e --arg head "$proof_head" '
          .id == 46278841372 and .run_attempt == 1 and .workflow_id == 401221131 and
          .event == "workflow_dispatch" and .path == ".github/workflows/publish-release.yml" and
          .head_branch == "master" and .head_sha == $head and .conclusion == "success" and
          .actor.login == "joshyorko" and .repository.full_name == "joshyorko/codex-memoryd"
        ' >/dev/null
    mkdir -p "$dest/amd64" "$dest/arm64"
    while read -r id name sha member output; do
        gh api "repos/$repo/actions/artifacts/$id" |
            jq -e --argjson id "$id" --arg name "$name" --arg sha "sha256:$sha" --arg head "$proof_head" '
              .id == $id and .name == $name and .digest == $sha and .expired == false and
              .workflow_run.id == 46278841372 and .workflow_run.head_sha == $head
            ' >/dev/null
        zip="$dest/$id.zip"
        gh api "repos/$repo/actions/artifacts/$id/zip" > "$zip"
        printf '%s  %s\n' "$sha" "$zip" | sha256sum -c -
        test "$(unzip -Z1 "$zip" | grep -Fxc "$member")" = 1
        unzip -p "$zip" "$member" > "$dest/$output"
        rm -- "$zip"
    done <<'PROOFS'
15317327242 recovery-oci-amd64-1 7a82d33fd1089a1c03dbc66af701d7b00b47792578ecf0739ce4141c28059d18 image.tar amd64/image.tar
15317266496 recovery-oci-arm64-1 ccbe0b0fc8e5f4be29fe8c6825eff25378a6170e197fba137ddc62e58ca87754 image.tar arm64/image.tar
15317034125 recovery-provenance-1 6ec8b2ba8ca4c1e9b14f49e367d082bbd92b455f2bcfe0f73d27ec7df2f0254d provenance.json provenance.json
PROOFS
    verified_provenance "$dest/provenance.json"
    local arch expected
    for arch in amd64 arm64; do
        expected="$(jq -er --arg p "linux/$arch" '.oci_platform_digests[$p]' "$dest/provenance.json")"
        python3 scripts/inspect_oci_layers.py summarize \
            --archive "$dest/$arch/image.tar" --manifest "$expected" >/dev/null
    done
}

publish_index() {
    local source=$1 provenance=$2 proof=$3 work=$4
    local arch expected amd arm index_digest
    require_protection
    test "$(git -C "$source" rev-parse HEAD)" = "$commit"
    verified_provenance "$provenance"
    python3 "$source/scripts/release_publish.py" verify-remote-tag --tag "$tag" --commit "$commit"
    mkdir "$work"
    require_absent_index "$work/before.json"
    # Check both proofs before the first registry write.
    for arch in amd64 arm64; do
        expected="$(jq -er --arg p "linux/$arch" '.oci_platform_digests[$p]' "$provenance")"
        if [ -f "$proof/$arch/image.tar" ]; then
            python3 "$source/scripts/inspect_oci_layers.py" summarize \
                --archive "$proof/$arch/image.tar" --manifest "$expected" >/dev/null
        else
            read_manifest "@$expected" "$work/$arch.json"
            require_manifest_digest "$expected" "$work/$arch.json"
        fi
    done
    for arch in amd64 arm64; do
        expected="$(jq -er --arg p "linux/$arch" '.oci_platform_digests[$p]' "$provenance")"
        if [ -f "$proof/$arch/image.tar" ]; then
            skopeo copy --preserve-digests --dest-authfile "${DOCKER_CONFIG:-$HOME/.docker}/config.json" "oci-archive:$proof/$arch/image.tar" "docker://$image@$expected"
        fi
        read_manifest "@$expected" "$work/$arch.json"
        require_manifest_digest "$expected" "$work/$arch.json"
    done
    amd="$(jq -er '.oci_platform_digests["linux/amd64"]' "$provenance")"
    arm="$(jq -er '.oci_platform_digests["linux/arm64"]' "$provenance")"
    require_absent_index "$work/before.json"
    docker buildx imagetools create --tag "$image:$tag" "$image@$amd" "$image@$arm"
    read_manifest ":$tag" "$work/index.json"
    jq -e --arg amd "$amd" --arg arm "$arm" '
        (.manifests | type == "array" and length == 2) and
        ([.manifests[] | select(.platform.os == "linux" and .platform.architecture == "amd64" and .digest == $amd)] | length == 1) and
        ([.manifests[] | select(.platform.os == "linux" and .platform.architecture == "arm64" and .digest == $arm)] | length == 1)
    ' "$work/index.json" >/dev/null
    index_digest="sha256:$(sha256sum "$work/index.json" | cut -d' ' -f1)"
    read_manifest "@$index_digest" "$work/digest.json"
    cmp "$work/index.json" "$work/digest.json"
    jq '{repository,commit,ref,package_version,workflow_run,workflow_attempt,oci_platform_digests}' \
        "$provenance" > "$work/predicate.json"
    printf 'digest=%s\n' "$index_digest" >> "$GITHUB_OUTPUT"
}

smoke() (
    digest=$1
    container_id=""
    docker logout ghcr.io >/dev/null 2>&1 || true
    docker pull --platform linux/amd64 "$image@$digest"
    fixture_dir="$(mktemp -d)"
    chmod 0777 "$fixture_dir"
    trap 'if [ -n "$container_id" ]; then docker rm -f "$container_id" >/dev/null || true; fi; rm -rf "$fixture_dir"' EXIT
    container_id="$(docker run --detach --publish 127.0.0.1::8787 \
        --volume "$fixture_dir:/data" --env CODEX_MEMORYD_DB=/data/memory.db \
        --env CODEX_MEMORYD_BIND=0.0.0.0:8787 "$image@$digest")"
    port="$(docker port "$container_id" 8787/tcp | awk -F: '{print $NF}')"
    [[ "$port" =~ ^[0-9]+$ ]]
    curl --fail --silent --retry 30 --retry-connrefused --retry-delay 1 \
        "http://127.0.0.1:$port/healthz" | jq -e '.ok == true'
    test -s "$fixture_dir/memory.db"
    printf 'Verified OCI index: %s@%s\n' "$image" "$digest" >> "$GITHUB_STEP_SUMMARY"
)

require_dispatch
case "$1" in
    verify) verify_release "$2" "$3" ;;
    protect) require_protection ;;
    fetch-proofs) require_protection; fetch_proofs "$2" ;;
    prove) prove_platform "$2" "$3" "$4" "$5" ;;
    diagnose) diagnose_platform "$2" "$3" "$4" "$5" ;;
    publish)
        test "${RECOVERY_OPERATION:-}" = recover-v012-publish
        publish_index "$2" "$3" "$4" "$5"
        ;;
    readback)
        read_manifest ":$tag" "$3"
        require_manifest_digest "$2" "$3"
        ;;
    smoke) smoke "$2" ;;
    *) exit 2 ;;
esac
