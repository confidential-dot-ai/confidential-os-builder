#!/bin/bash
# Run with root on Linux. Runs the boot initrd's init in a disposable chroot with mount, umount, blkid, dm-verity,
# dm-crypt, mkfs, rm, cp, head, uname and switch_root shims.
set -euo pipefail
test_script=$(realpath "${BASH_SOURCE[0]}")
cd "$(dirname "$test_script")/.."

if [ "$EUID" -ne 0 ] || [ "$(uname -s)" != Linux ]; then
    echo "tests/boot-initrd.sh requires root on Linux" >&2
    exit 1
fi
if [ "${1:-}" != --private-mount-namespace ]; then
    exec unshare --mount --propagation private /bin/bash "$test_script" --private-mount-namespace
fi

fixture_root=$(mktemp -d)
cleanup() {
    local status=$?
    trap - EXIT
    # Never recursively delete a fixture containing bind mounts of host paths.
    if mountpoint -q "$fixture_root"; then
        if ! umount -R "$fixture_root"; then
            echo "Failed to unmount test root: $fixture_root" >&2
            exit 1
        fi
    fi
    rmdir "$fixture_root"
    exit "$status"
}
trap cleanup EXIT
mount -t tmpfs tmpfs "$fixture_root"
mkdir -p "$fixture_root"/{usr,dev,proc,sys,tmp}
mount --bind /usr "$fixture_root/usr"
mount -o remount,bind,ro "$fixture_root/usr"
mount -t tmpfs tmpfs "$fixture_root/usr/sbin"
for directory in bin sbin lib; do
    ln -s "usr/$directory" "$fixture_root/$directory"
done
if [ -d /usr/lib64 ]; then
    ln -s usr/lib64 "$fixture_root/lib64"
fi
touch "$fixture_root/confos-test-root" "$fixture_root/dev/null" "$fixture_root/dev/zero" "$fixture_root/dev/full" \
    "$fixture_root/dev/urandom"
mount --bind /dev/null "$fixture_root/dev/null"
mount --bind /dev/urandom "$fixture_root/dev/urandom"
mount --bind /dev/zero "$fixture_root/dev/zero"
mount --bind /dev/full "$fixture_root/dev/full"
cp mkosi/boot-initrd/mkosi.extra/init "$fixture_root/init-under-test"
cp tests/fixtures/attestation-spec/rtlog.json "$fixture_root/rtlog-vectors.json"
cp tests/boot_initrd.py "$fixture_root/tests.py"

cat > "$fixture_root/usr/sbin/veritysetup" <<'SHIM'
#!/bin/bash -p
printf '%s\n' "$*" >> /veritysetup-calls
if [ -e /vdb-serial-after-veritysetup ]; then cp /vdb-serial-after-veritysetup /sys/block/vdb/serial; fi
if [ -e /veritysetup-fails ]; then exit 1; fi
SHIM
cat > "$fixture_root/usr/sbin/mount" <<'SHIM'
#!/bin/bash -p
set -euo pipefail
fail_printing_the_gpu_overlay_paths() {
    find /confai-gpu >&2
    exit 1
}
printf '%s\n' "$*" >> /mount-calls
case "$*" in
    "-t proc proc /proc"|"-t sysfs sysfs /sys"|"-t devtmpfs devtmpfs /dev")
        exit 0 ;;
    "-t tmpfs tmpfs /run "*)
        if [ -e /run-mount-fails ]; then exit 1; fi
        exec /usr/bin/mount "$@" ;;
    "-t iso9660 -o ro,nodev,nosuid,noexec,norock "*" /opkeydata")
        if [ -e /opkeydata-mount-fails ]; then exit 1; fi
        /usr/bin/mount --bind /opkeydata-iso /opkeydata
        exec /usr/bin/mount -o remount,bind,ro /opkeydata ;;
    "--bind /run/confai /run/confai")
        if [ -e /launch-files-bind-fails ]; then exit 1; fi
        exec /usr/bin/mount "$@" ;;
    "-o remount,bind,ro,nosuid,nodev /run/confai")
        if [ -e /launch-files-read-only-fails ]; then exit 1; fi
        exec /usr/bin/mount "$@" ;;
    "-t erofs -o ro /dev/mapper/root /sysroot")
        if [ -e /erofs-mount-fails ]; then exit 1; fi
        /usr/bin/mount --bind /image /sysroot
        exec /usr/bin/mount -o remount,bind,ro /sysroot ;;
    "--move /run /sysroot/run")
        if [ -e /run-move-fails ]; then exit 1; fi
        exec /usr/bin/mount "$@" ;;
    "-t ext4 /dev/mapper/scratch /state")
        if [ -e /state-mount-fails ]; then exit 1; fi
        exec /usr/bin/mount -t tmpfs scratch-stand-in /state ;;
    "-t tmpfs tmpfs /state "*)
        if [ -e /state-mount-fails ]; then exit 1; fi
        exec /usr/bin/mount "$@" ;;
    "-t overlay overlay "*)
        if [ -e /overlay-mount-fails ]; then exit 1; fi
        exec /usr/bin/mount "$@" ;;
    "-t tmpfs -o mode=0755,nosuid,nodev tmpfs /sysroot/usr/lib/modules/"*"/extra")
        if [ -e /gpu-modules-tmpfs-fails ]; then fail_printing_the_gpu_overlay_paths; fi
        exec /usr/bin/mount "$@" ;;
    "-t tmpfs -o mode=0755,nosuid,nodev tmpfs /sysroot/usr/lib/firmware/nvidia")
        if [ -e /gpu-firmware-tmpfs-fails ]; then fail_printing_the_gpu_overlay_paths; fi
        exec /usr/bin/mount "$@" ;;
    "--bind /sysroot/usr/lib/modules/"*"/extra /sysroot/usr/lib/modules/"*"/extra")
        if [ -e /gpu-modules-bind-fails ]; then fail_printing_the_gpu_overlay_paths; fi
        exec /usr/bin/mount "$@" ;;
    "--bind /sysroot/usr/lib/firmware/nvidia /sysroot/usr/lib/firmware/nvidia")
        if [ -e /gpu-firmware-bind-fails ]; then fail_printing_the_gpu_overlay_paths; fi
        exec /usr/bin/mount "$@" ;;
    "-o remount,bind,ro,nosuid,nodev /sysroot/usr/lib/modules/"*"/extra")
        if [ -e /gpu-modules-read-only-fails ]; then fail_printing_the_gpu_overlay_paths; fi
        exec /usr/bin/mount "$@" ;;
    "-o remount,bind,ro,nosuid,nodev /sysroot/usr/lib/firmware/nvidia")
        if [ -e /gpu-firmware-read-only-fails ]; then fail_printing_the_gpu_overlay_paths; fi
        exec /usr/bin/mount "$@" ;;
    *)
        exec /usr/bin/mount "$@" ;;
esac
SHIM
cat > "$fixture_root/usr/sbin/umount" <<'SHIM'
#!/bin/bash -p
if [ -e /opkeydata-unmount-fails ]; then exit 1; fi
exec /usr/bin/umount "$@"
SHIM
cat > "$fixture_root/usr/sbin/blkid" <<'SHIM'
#!/bin/bash -p
[ "$*" = "--cache-file /dev/null --output device --match-token LABEL=opkeydata" ] || exit 99
[ -e /opkeydata-disks ] || exit 2
exec cat /opkeydata-disks
SHIM
cat > "$fixture_root/usr/sbin/head" <<'SHIM'
#!/bin/bash -p
if [ -e /launch-file-copy-fails ] && [[ "${!#}" == /opkeydata/* ]]; then exit 1; fi
exec /usr/bin/head "$@"
SHIM
cat > "$fixture_root/usr/sbin/cryptsetup" <<'SHIM'
#!/bin/bash -p
printf 'cryptsetup %s\n' "$*" >> /scratch-calls
echo "$(wc -c < /scratch.key) $(sha256sum < /scratch.key | cut -d' ' -f1)" > /scratch-key-size-and-sha256
if [ -e /cryptsetup-fails ]; then exit 1; fi
SHIM
cat > "$fixture_root/usr/sbin/mkfs.ext4" <<'SHIM'
#!/bin/bash -p
printf 'mkfs.ext4 %s\n' "$*" >> /scratch-calls
if [ -e /mkfs-fails ]; then exit 1; fi
SHIM
cat > "$fixture_root/usr/sbin/rm" <<'SHIM'
#!/bin/bash -p
if [ -e /scratch-key-removal-fails ] && [ "$*" = /scratch.key ]; then exit 1; fi
exec /usr/bin/rm "$@"
SHIM
cat > "$fixture_root/usr/sbin/cp" <<'SHIM'
#!/bin/bash -p
fail_printing_the_gpu_overlay_paths() {
    find /confai-gpu >&2
    exit 1
}
case "$*" in
    "-a /confai-gpu/modules/"*"/extra/. /sysroot/usr/lib/modules/"*"/extra/")
        if [ -e /gpu-modules-copy-fails ]; then fail_printing_the_gpu_overlay_paths; fi ;;
    "-a /confai-gpu/firmware/nvidia/. /sysroot/usr/lib/firmware/nvidia/")
        if [ -e /gpu-firmware-copy-fails ]; then fail_printing_the_gpu_overlay_paths; fi ;;
esac
exec /usr/bin/cp "$@"
SHIM
cat > "$fixture_root/usr/sbin/uname" <<'SHIM'
#!/bin/bash -p
if [ "$*" = -r ]; then exec cat /uname-r-output; fi
exec /usr/bin/uname "$@"
SHIM
cat > "$fixture_root/usr/sbin/switch_root" <<'SHIM'
#!/bin/bash -p
printf '%s\n' "$@" > /switch-root-args
SHIM
chmod +x "$fixture_root"/usr/sbin/*
chroot "$fixture_root" /usr/bin/python3 /tests.py
