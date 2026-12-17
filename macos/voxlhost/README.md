# VoxlHost: stable host app for voxl's macOS permissions

macOS attributes a child process's screen capture and accessibility use to the
*responsible* process. When voxl is started through a launcher, that is the launcher.
The old launcher `voxl-launch` was ad-hoc signed, so its code identity was its cdhash,
and as a bare executable it was keyed by path.

`VoxlHost.app` (bundle id `com.davidhope.voxlhost`) is signed with the Apple
Development certificate and the hardened runtime, so its designated requirement is

    identifier "com.davidhope.voxlhost" and anchor apple generic
      and certificate leaf[subject.CN] = "Apple Development: Created via API (GG832HH469)"
      and certificate 1[field.1.2.840.113635.100.6.2.1] /* exists */

which does not change when voxl is rebuilt, or when the host is re-signed with the same
certificate. The host only spawns its argument, forwards SIGTERM/SIGINT/SIGHUP and exits
with the child's status. Rebuilding voxl does not touch it.

Start voxl through it, e.g. in `~/Applications/voxl/run.sh`:

    exec "$HOME/Applications/VoxlHost.app/Contents/MacOS/VoxlHost" "$HOME/Applications/voxl/voxl" --addr=127.0.0.1 --port="$PORT" ...

After switching to it, macOS asks once for screen-recording approval ("bypass the
system private window picker") for VoxlHost. Allow it once at the Mac.
