# Program Tests

LiteSVM integration tests that run the **compiled SBF programs** with the Solana
direct-mapping feature gates toggled:

| Mode  | `virtual_address_space_adjustments` (SIMD-0460) | `account_data_direct_mapping` |
|-------|----|----|
| `Off` | inactive (mainnet before activation) | inactive |
| `On`  | active | active |

Every test loops over both modes, so a regression under either shows up with a
`[Off]` / `[On]` prefix in the failure message. `new_svm` asserts the gate state from the
VM's own on-chain feature accounts, so a mis-built VM can't silently run the wrong mode.

```bash
# from the repo root: build the programs (per package; a workspace-wide build-sbf is fine too)
for p in rakurai_client_config reward_distribution rakurai_tip_manager rakurai_activation; do
  cargo build-sbf --manifest-path programs/$p/Cargo.toml --sbf-out-dir target/deploy
done
cd tests && cargo test
```

Set `SBF_OUT_DIR` to point at a different build (e.g. one made with `--arch v3`). Tests refuse
to run against a `.so` older than its program's `src/` (a stale build otherwise fails with a
confusing `DeclaredProgramIdMismatch`, or silently tests old code); set `ALLOW_STALE_SBF=1` to
bypass, e.g. for a downloaded release build.

## Coverage

| File | What |
|---|---|
| `client_config_realloc.rs` | `update_global` / `update_validator` / `update_proposal` / `approve_proposal` grow + shrink (exact rent, refunds, lamport conservation), grow with no transfer CPI (pre-funded PDA), several reallocs in one tx + atomic rollback, underfunded payer, unauthorized signers, `close_*` / `reject_proposal` refunds and re-init after close |
| `client_config_staging.rs` | chunked global / validator / proposal staging uploads + commits + aborts, guards (`expected_len` bounds, overflow, incomplete, garbage payload, stranger), commits around the 10 KiB per-ix growth cap, default-heap limit |
| `record_revenue_cpi.rs` | `record_revenue_v1` (direct, epoch rollover + eviction to deficit, back-dated / future epoch), legacy `record_revenue`, `settle_revenue` + `claim_revenue_v1` (CPI into PDA then lamport debit), underfunded claim -> deficit, `record_and_transfer`; tip manager `change_tip_receiver_v2` CPI to TCAV1 and legacy TCA, drain-then-claim on the Rakurai vault, CPI skipped for wallets / foreign record authority / zero tips, disabled RAA / wrong signer, `change_client` |

## Known limitations (pinned by tests, same in both modes)

- `rakurai_client_config` staging writes run out of memory once ~7.7 KB are staged: each
  write deserializes + grows + re-serializes the whole staged `Vec<u8>` on the default 32 KiB
  bump allocator, and `RequestHeapFrame` doesn't help because the program has no custom
  allocator. `MAX_STAGING_BYTES` (100 000) is therefore unreachable
  (`staging_write_default_heap_limit`).
- For the same reason a ~10 KB commit already OOMs, so the 10 KiB per-ix realloc cap
  (`InvalidRealloc`) is never the binding limit today (`global_staging_commit_realloc_cap`).

## Notes

- This is its own Cargo workspace (own lockfile, own toolchain) so LiteSVM never leaks
  into SBF builds. LiteSVM 0.18 needs a newer rustc than the programs' pinned 1.89.
- The feature set must be installed *before* builtins/program environments are built
  (see `tests/common/mod.rs::new_svm`); swapping it on an existing `LiteSVM::new()` leaves
  the VM environments built for the old gate state.
