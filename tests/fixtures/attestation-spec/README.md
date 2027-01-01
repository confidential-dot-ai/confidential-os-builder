# attestation-spec schema copies

`boot-manifest.schema.json` and `common.schema.json` are byte-identical copies of
`schemas/` in github.com/confidential-dot-ai/attestation-spec at
`3a2400c194ffdac9390f1bd4b6f34de5c3d707ee`. `tests/boot_measure.rs` pins their
sha256 digests and checks that the `tdx` and `snp` members match what
`confos boot-measure` writes. `rtlog.json` is a byte-identical copy of
`test-vectors/rtlog.json` at the same commit, pinned by `VECTORS_SHA256` in
`tests/boot_initrd.py`. `proof-schemas.json` is a byte-identical copy of
`test-vectors/proof-schemas.json` at the same commit; `tests/boot_manifest.rs`
pins its digest and checks `confos boot-manifest` against its boot-manifest
cases.

To bump: copy the files from the new commit with
`git show <commit>:<path>`, update the commit above, the digests in
`pinned_schemas_are_unmodified`, and `VECTORS_SHA256` in both
`tests/boot_manifest.rs` and `tests/boot_initrd.py` (`sha256sum`), then run
`cargo test --test boot_measure --test boot_manifest` and
`sudo tests/boot-initrd.sh`. A failure in
`pinned_contract_members_are_the_ones_boot_measure_writes` means the contract
changed, and `confos boot-measure` must change with it.
