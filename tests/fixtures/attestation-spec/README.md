# attestation-spec schema copies

`boot-manifest.schema.json` and `common.schema.json` are byte-identical copies of
`schemas/` in github.com/confidential-dot-ai/attestation-spec at
`1d476b6e4e7368f4cedc8a2f4cfa79b08b0fab75`. `tests/boot_measure.rs` pins their
sha256 digests and checks that the `tdx` and `snp` members match what
`confos boot-measure` writes.

To bump: copy both files from the new commit with
`git show <commit>:schemas/<file>`, update the commit above and the digests in
`pinned_schemas_are_unmodified` (`sha256sum`), then run
`cargo test --test boot_measure`. A failure in
`pinned_contract_members_are_the_ones_boot_measure_writes` means the contract
changed, and `confos boot-measure` must change with it.
