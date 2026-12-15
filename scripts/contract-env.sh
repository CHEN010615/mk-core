# Shared selection for the Rust and Kotlin contract executors.
export MK_CORE_VARIANT=${MK_CORE_VARIANT:-fake}
case "$MK_CORE_VARIANT" in
    fake) contract_features=fake ;;
    real) contract_features=real-contract ;;
    *) echo 'Expected MK_CORE_VARIANT=fake or real' >&2; exit 2 ;;
esac

run_contract() {
    if [[ "$MK_CORE_VARIANT" == real ]]; then
        python3 scripts/contract-server.py "$@"
    else
        "$@"
    fi
}
