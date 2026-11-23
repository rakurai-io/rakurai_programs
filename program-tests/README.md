# program-tests

LiteSVM integration tests that run the **compiled SBF programs** with the Solana
direct-mapping feature gates toggled:

| Mode  | `virtual_address_space_adjustments` (SIMD-0460) | `account_data_direct_mapping` |
|-------|----|----|
| `Off` | inactive (mainnet before activation) | inactive |
| `On`  | active | active |

Every test loops over both modes, so a regression under either shows up with a
`[Off]` / `[On]` prefix in the failure message.

Covered: `rakurai_client_config` realloc paths (`update_global`, `update_proposal`,
`approve_proposal`, grow and shrink), `reward_distribution::record_revenue_v1`, and the
`rakurai_tip_manager::change_tip_receiver_v2` -> `record_revenue_v1` CPI.

```bash
# from the repo root: build the programs (per package; a workspace-wide build-sbf is fine too)
for p in rakurai_client_config reward_distribution rakurai_tip_manager rakurai_activation; do
  cargo build-sbf --manifest-path programs/$p/Cargo.toml --sbf-out-dir target/deploy
done
cd program-tests && cargo test
```

Set `SBF_OUT_DIR` to point at a different build (e.g. one made with `--arch v3`).

Notes
- This is its own Cargo workspace (own lockfile, own toolchain) so LiteSVM never leaks
  into SBF builds. LiteSVM 0.18 needs a newer rustc than the programs' pinned 1.89.
- The feature set must be installed *before* builtins/program environments are built
  (see `tests/common/mod.rs::new_svm`); swapping it on an existing `LiteSVM::new()` leaves
  the VM environments built for the old gate state.
