# User-data key release

A general-purpose guest can fetch the key of its encrypted
[user-data disk](GENERAL-PURPOSE.md#persistent-user-data) at boot, without
anyone logging in. It asks a key-release service that **you** run, next to
your HashiCorp Vault, cloud KMS or other key store. The service checks the
guest's quote and releases the key only to a guest launched from an image and
a `pubkey` file you approved. The cloud operator and the host never see the
key.

This page is the normative reference for the protocol,
`confos-user-data-key/v1`. Anyone can implement a key-release service from
it. Golden vectors are in
[`tests/fixtures/user-data-key/vectors.json`](../tests/fixtures/user-data-key/vectors.json).

## Threat model

- The adversary is the host and the cloud control plane. They control the
  network, DNS, every disk the guest sees and the launch disk's content.
  They can launch any number of genuine guests from the same public image,
  with any `pubkey` file.
- They cannot read guest memory or forge quotes.
- No secret is on a host-visible disk or in the `pubkey` file. The `pubkey`
  file is measured (TDX RTMR[3], SNP HOST_DATA), so everything that
  configures key release is one line of it.
- The disk key crosses the network only wrapped to an RSA key that the guest
  makes for each attempt, keeps in memory and binds into the quote. TLS does
  not protect the key: a TLS-terminating load balancer in front of the service
  sees only the wrapped key.
- The guest acts only on an answer signed by a release key that the measured
  line names. Otherwise a network attacker could hand the guest a key of its
  choosing and have a blank disk formatted with it.

Availability is not promised. With the service down or refusing, the guest
still boots, with no failed units, and SSH, the attest port and a manual
`confos-user-data unlock` work as before.

## The launch line

Add one line to the `pubkey` file, after any SSH key lines and any
`# confos-oci-workload/v1` line:

```text
# confos-user-data-key/v1 {"url":"https://keys.example.com/v1/release","key":"prod-db","releaseKeys":["<base64>"],"init":true}
```

The document is compact JSON, with exactly these fields in this order. The
guest refuses any other encoding of the same values, so a line has one form
and you can compute the launch binding before the launch.

- `url`: an `https` URL with a host and no user info, query or fragment, at
  most 512 bytes. It starts with `https://` in lower case; a port, when
  present, is 1 to 65535. The guest also refuses `&` and any character JSON
  would escape, so the line reads the same from any JSON encoder.
- `key`: the key's name at the service, 1 to 128 characters of
  `[A-Za-z0-9._-]`, never `.` or `..`.
- `releaseKeys`: 1 to 4 distinct Ed25519 public keys, each the standard
  base64, with padding, of the 32 raw bytes. More than one allows rotation.
- `init`: optional. When present it is `true`, and it lets the guest format
  an `uninitialised` disk with the released key. Without it the guest only
  unlocks.

sshd reads the line as a comment. Lines end with LF only: a CR stays part of
the line, so a line ending in CRLF is invalid. The guest refuses the file,
logs why and fetches nothing if it has more than one such line or an invalid
one.

## The exchange

`LP(x)` is the length of `x` as a 32-bit big-endian integer followed by `x`.

### Request

For each attempt the guest makes a fresh RSA-3072 key pair in memory and asks
`attestation-api` on loopback for a quote whose report data is

    SHA-384( LP("confos/user-data-key/v1") || LP(key) || LP(publicKey DER) )

zero-extended to the platform's report-data size, as for the
[SSH host keys](VERIFYING.md#ssh-host-keys-of-a-general-purpose-guest).
`key` is the line's key name and `publicKey DER` the DER
SubjectPublicKeyInfo of the RSA key. It then sends `POST <url>` with
`Content-Type: application/json`:

```json
{"version":"confos-user-data-key-request/v1","key":"prod-db","publicKey":"<base64 DER SubjectPublicKeyInfo>","attestation":{}}
```

`attestation` is attestation-api's answer as it gave it, the same object the
attest port relays. There is no server nonce: a replayed request only yields
a key wrapped to a private key that exists in one guest's memory.

### Answer

- `200` with
  `{"version":"confos-user-data-key-release/v1","wrappedKey":"<base64>","signature":"<base64>"}`:
  - `wrappedKey` is the disk key, 32 to 256 bytes, encrypted with RSA-OAEP
    (SHA-256 for the hash and for MGF1, empty label) to `publicKey`.
  - `signature` is Ed25519 over
    `"confos-user-data-key-release/v1" || 0x00 || LP(key) || LP(publicKey DER) || LP(wrappedKey bytes)`.
    The guest accepts it under any of the line's `releaseKeys` and otherwise
    discards the answer.
- `403` with `{"error":"<reason>"}`: a refusal. The guest logs the reason,
  cut to 256 bytes, and retries later.
- Anything else, a body larger than 64 KiB or a malformed body: the service
  is unavailable, and the guest retries.

The guest pipes the unwrapped key bytes unchanged into
`confos-user-data unlock`, or `init` for an `uninitialised` disk when the
line has `"init":true`.

### Launch binding

A service recomputes the launch binding from **its own copy** of the
`pubkey` file:

- TDX: `RTMR[3] = SHA-384(48 zero bytes || SHA-384(file))`.
- SNP: `HOST_DATA = SHA-256(file)`.

## What a key-release service must check

Release the key only when all of these hold:

1. The quote verifies: signature chain and collateral, debug off, and a TCB
   status your policy accepts.
2. The measurements match a reference manifest of an image you allow.
3. The launch binding equals the one computed from your copy of the
   `pubkey` file, never from anything the cloud API returns. The same image
   with one extra SSH key, or with another key-release line, must be refused.
4. Your copy of the `pubkey` file has a `confos-user-data-key/v1` line that
   names this key and lists the public half of your release key.
5. The report data equals the digest above for the request's `key` and
   `publicKey`, and `publicKey` is an RSA key of at least 3072 bits.

Then wrap the key to `publicKey`, sign, and answer. Keep the release private
key as safe as the disk keys: whoever holds it can hand a guest any key.

Anyone who can launch a genuine guest with the same image and `pubkey` file
gets the key released into that guest's memory. Put only your own SSH keys in
that file: anyone whose key is there can log in as root and read the unlocked
disk.

## In the guest

`general-purpose-user-data-key.service` runs
`/usr/lib/confai/general-purpose-user-data-key` at boot when the staged
`pubkey` file exists. Without a key-release line it exits at once. With one:

- It acts only on a `locked` disk, or an `uninitialised` one when the line
  has `"init":true`. It never formats a `foreign` disk and never passes
  `--wipe`.
- It retries with backoff, from 5 s up to 5 min, while the service is
  unavailable or refuses, and stops once the disk is `unlocked`. A tenant
  can still unlock by hand over SSH; `confos-user-data` holds a lock, so the
  two never run at once. It waits a few rounds for a disk that is `absent` or
  a status that fails, then gives up until the next boot.
- A stop waits for a running `confos-user-data` to finish, so a shutdown
  never interrupts `init` mid-format.
- HTTPS uses the system CA store, a 30 s timeout for the whole exchange, no
  redirects and no proxy.
- The RSA private key and the files `openssl` reads live in a 0700 directory
  on `/run`, which is RAM, removed after each attempt and at the next start
  if the fetcher was killed. The disk key goes to
  `confos-user-data` on stdin, never in arguments, the environment or the
  journal.
- Once unlocked, `confos-user-data` starts containerd and Docker as after a
  manual unlock. With an [OCI workload](GENERAL-PURPOSE.md#oci-workloads),
  Docker stays on scratch and the disk is mounted at `/var/lib/user-data`.

The quote carries CPU evidence only; the fetcher does not ask for GPU
evidence.
