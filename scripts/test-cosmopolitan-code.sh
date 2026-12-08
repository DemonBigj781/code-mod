#!/bin/sh
set -eu

script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH='' cd -- "$script_dir/.." && pwd)
support_dir="$script_dir/cosmopolitan-code"

suite=${1:-all}
case "$suite" in
    all|prepare|cleanup|tls|keyring|core-integration|core|compaction|session-history|tui|tui-compaction) ;;
    *) printf 'Unknown APE test suite: %s\n' "$suite" >&2; exit 2 ;;
esac

if [ "$suite" = cleanup ]; then
    stage=${CODE_APE_TEST_STAGE:-}
    [ -n "$stage" ] || exit 0
    case "$stage" in
        "$repo_root/o/cosmopolitan-code-build."*)
            suffix=${stage#"$repo_root/o/cosmopolitan-code-build."}
            case "$suffix" in
                ""|*[!A-Za-z0-9]*) echo "Invalid APE test stage path." >&2; exit 2 ;;
            esac
            rm -rf -- "$stage"
            ;;
        *) echo "Invalid APE test stage path." >&2; exit 2 ;;
    esac
    exit 0
fi

if [ "$suite" = all ] || [ "$suite" = prepare ]; then
    if [ "$suite" = prepare ]; then
        : "${GITHUB_ENV:?prepare requires the GitHub Actions environment file}"
    fi
    # shellcheck source-path=SCRIPTDIR
    # shellcheck source=cosmopolitan-code/prepare-code-workspace.sh
    . "$support_dir/prepare-code-workspace.sh"
    if [ "$suite" = prepare ]; then
        # Subsequent steps run in this same job and share the staged source and SDK.
        {
            printf '%s\n' \
                "CODE_APE_TEST_STAGE=$tmp_dir" \
                "CODE_APE_TEST_COMMIT=$source_commit" \
                "CODE_APE_TEST_RUN_SCRIPT=$run_script" \
                "CODE_APE_TEST_PATCH_CONFIG=$patch_config" \
                "CODE_APE_TEST_CORE_FEATURES=$core_features" \
                "CODE_APE_TEST_TUI_FEATURES=$tui_features" \
                "CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS" \
                "CMAKE_BUILD_PARALLEL_LEVEL=$CMAKE_BUILD_PARALLEL_LEVEL" \
                "MAKEFLAGS=$MAKEFLAGS" \
                "CARGO_PROFILE_RELEASE_LTO=$CARGO_PROFILE_RELEASE_LTO" \
                "CARGO_PROFILE_RELEASE_OPT_LEVEL=$CARGO_PROFILE_RELEASE_OPT_LEVEL" \
                "CARGO_PROFILE_RELEASE_CODEGEN_UNITS=$CARGO_PROFILE_RELEASE_CODEGEN_UNITS" \
                "COSMO_RUST_BUILD_ROOT=$COSMO_RUST_BUILD_ROOT" \
                "COSMO_RUST_ARCH=$COSMO_RUST_ARCH"
        } >> "$GITHUB_ENV"
        trap - EXIT HUP INT TERM
        exit 0
    fi
else
    : "${CODE_APE_TEST_STAGE:?run the APE workspace preparation step first}"
    : "${CODE_APE_TEST_COMMIT:?missing prepared source commit}"
    if [ "$(git -C "$repo_root" rev-parse HEAD)" != "$CODE_APE_TEST_COMMIT" ]; then
        echo "The APE test stage was prepared for a different commit." >&2
        exit 1
    fi
    workspace="$CODE_APE_TEST_STAGE/source"
    run_script=${CODE_APE_TEST_RUN_SCRIPT:?missing prepared runner}
    patch_config=${CODE_APE_TEST_PATCH_CONFIG:?missing prepared Cargo patch}
    core_features=${CODE_APE_TEST_CORE_FEATURES:?missing prepared core features}
    tui_features=${CODE_APE_TEST_TUI_FEATURES:?missing prepared TUI features}
    build_jobs=${CARGO_BUILD_JOBS:?missing prepared build concurrency}
fi

cd "$workspace/code-rs"

ape_cargo() {
    bash "$run_script" cargo --config "$patch_config" test \
        --manifest-path "$PWD/Cargo.toml" --locked -j"$build_jobs" "$@"
}

run_suite() {
    case "$1" in
        tls)
            sh "$support_dir/check-tls-backends.sh" "$PWD"
            ;;
        keyring)
            ape_cargo -p code-keyring-store --features code-keyring-store/cosmopolitan-ape \
                --release -- --test-threads=1
            ;;
        core-integration)
            ape_cargo -p code-core \
                --test conversation_identity --test session_history_native --test agent_tool_contract --test operator_tools \
                --test session_background_isolation --test agent_completion_wake --no-default-features \
                --features "$core_features" --release -- --test-threads=1
            ;;
        core|compaction)
            if [ "$1" = core ]; then
                set -- tab_isolation session_history_worker fallback_memory_watchdog ssh_registry operator_tool agent_ response_identity response_journal
            else
                set -- compact_offline compaction_order checked_in_codex_schema_matches_generated emergency_handoff build_emergency_compacted_history
            fi
            for test_filter do
                ape_cargo -p code-core --lib --no-default-features \
                    --features "$core_features" --release "$test_filter" -- --test-threads=1
            done
            ;;
        session-history)
            ape_cargo -p code-session-history --lib --features code-session-history/cosmopolitan-ape \
                --release -- --test-threads=1
            ;;
        tui|tui-compaction)
            run_resume_replay=no
            if [ "$1" = tui ]; then
                run_resume_replay=yes
                set -- tab_isolation ssh_ operator_tool agent_shortlist settings response_handoff
            else
                set -- compaction_order
            fi
            for test_filter do
                ape_cargo -p code-tui --lib --no-default-features \
                    --features "$tui_features" --release "$test_filter" -- --test-threads=1
            done
            if [ "$run_resume_replay" = yes ]; then
                ape_cargo -p code-tui --test resume_replay --no-default-features \
                    --features "$tui_features,test-helpers" --release -- --test-threads=1
            fi
            ;;
    esac
}

if [ "$suite" = all ]; then
    for group in tls keyring core-integration core compaction session-history tui tui-compaction; do
        run_suite "$group"
    done
else
    run_suite "$suite"
fi
