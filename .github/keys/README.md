# Kernel.org checksum trust anchor

`kernel-org-checksum-autosigner.asc` is the kernel.org checksum autosigner key
for `autosigner@kernel.org`, retrieved through kernel.org's official WKD. Its
pinned primary fingerprint is:

```text
B886 8C80 BA62 A1FF FAF5  FDA9 632D 3A06 589D A6B1
```

This key authenticates checksum metadata published through kernel.org mirrors.
It does not authenticate a tarball as a kernel developer release and is not a
substitute for verifying developer tarball signatures.

The pin-watch workflow verifies that exact fingerprint before creating an
isolated keyring and accepting a signed checksum manifest. This makes a key
rotation fail closed. To rotate the key, verify the replacement fingerprint
through official kernel.org channels, then update the key and the fingerprint
in `.github/scripts/kernel-checksum` together in a reviewed change. See
[kernel.org's signature documentation](https://www.kernel.org/signature.html).

# OpenSSH source trust anchors

`.github/scripts/openssh-source` pins the Debian OpenSSH source package that
the `ssh` profile builds. It accepts a package only when both keys verify:

| File | Signs | Primary fingerprint |
|---|---|---|
| `debian-tag2upload.asc` | Debian source uploads made through tag2upload (`.dsc`) | `374D 8CE4 DB96 E9CB D4C0  972A 606D 084E 4683 C079` |
| `openssh-release.asc` | OpenSSH portable release tarballs (Damien Miller) | `7168 B983 815A 5EEF 59A4  ADFD 2A3F 414E 7360 60BA` |

The tag2upload key comes from Debian's `debian-tag2upload-keyring` package
and expires on 2027-11-24. The release key comes from
[RELEASE_KEY.asc](https://cdn.openbsd.org/pub/OpenBSD/OpenSSH/RELEASE_KEY.asc).
Together they prove that Debian uploaded the `.dsc` and that its orig tarball
holds the upstream release unchanged. They prove nothing about `debian/`, and
a bump PR only changes the pin in `openssh.version`, so its diff shows none
of Debian's changes. Before merging, read the Debian changelog and the
`debian/` diff between the two versions, for example with `debdiff` or on
[salsa.debian.org](https://salsa.debian.org/ssh-team/openssh).
An upload signed with a maintainer's own key fails the script. Verify that
`.dsc` with `gpgv` against the `debian-keyring` package, run the script's other
checks by hand, and write the pin with a note in the PR naming the signer.
To rotate either key, verify the
replacement through the project's own channels, then update the key file and
the fingerprint in the script together.
