# bf2-storage

NVMe storage emulation for NVIDIA **BlueField-2** DPUs, without SNAP, SPDK,
DOCA or a licence.

The DPU presents an NVMe controller to the host it is plugged into. Every
namespace on it is backed by a *volume* on the DPU: RAM, an image file, a
block device -- or anything else someone writes a backend for. One static
binary, `bf2-storage`, is both the daemon and the tool that configures it.

> [!CAUTION]
> Work in progress, developed with the assistance of AI (Anthropic's Claude).
> NVMe emulation works and is tested against a Linux host; there is no systemd
> unit or packaging yet, and only Linux hosts have been tried.

## Status

| Part | State |
|---|---|
| Backends `ram`, `file`, `block` | done, tested |
| Backend `http-iso` (an ISO on an HTTP server, read-only, cached) | done, tested on the DPU against a public mirror |
| Config file (YAML), `config check`, `backends` | done |
| NVMe Identify (model, serial, firmware, NQN, namespace IDs) | done, tested |
| Firmware layer (DEVX), controller state machine, queues, I/O | done, tested on the DPU (see below) |
| `bf2-storage daemon` | done; [bf2-os-debian13](https://github.com/OpenBlueField/bf2-os-debian13) `RDMA=1` images run it as `bf2-storage.service` |
| Control socket: `status`, `volume`, `attach`, `detach`, `config save/reload`, `stats`, `trace` | done, tested on the DPU |

Tested with a Linux 6.12 host (`nvme` driver bound to the emulated function):
8 I/O queues, Identify as configured, read/write integrity up to 4 MiB per
request, ~1.3 GB/s at queue depth 1, discard, ext4 with fsck and fstrim, host
controller reset, unbind/rebind, and a daemon restart while the host is doing
I/O (the host resets the controller on its next I/O timeout, ~30 s).

### Firmware setup (once)

The emulated NVMe function is a firmware setting, made from the host with
`mlxconfig` (NVIDIA MFT) or `mstconfig` (Debian's `mstflint`), on the DPU's
first PCI function:

```sh
mstconfig -d 03:00.0 set NVME_EMULATION_ENABLE=1 NVME_EMULATION_NUM_PF=1
# then power-cycle the host (a reboot is not enough)
```

The host then has a `15b3:6001` NVMe function (here `03:00.3`) whenever the
DPU is up, whether or not bf2-storage runs. With nothing serving it, the host's
`nvme` driver waits 120 s on it at boot before giving up -- which is why the
image starts bf2-storage as a boot service.

### Running it

```sh
modprobe mlx5_ib
bf2-storage daemon --config /etc/bf2-storage/config.yaml [--trace]
```

On the host: `echo nvme > /sys/bus/pci/devices/0000:03:00.3/driver_override`
once, then bind the `nvme` driver to it (or reboot the host).

### Changing things while it runs

The other commands talk to the daemon over `/run/bf2-storage.sock` (root only):

```console
# bf2-storage volume create scratch ram size=8G
created volume `scratch`: ram, 8 GiB, 512-byte blocks
# bf2-storage attach scratch                # next free nsid on nvme0
attached `scratch` as nvme0 nsid 2
# bf2-storage status
bf2-storage 0.1.0, pid 1174, up 3h12m, config /etc/bf2-storage/config.yaml

nvme0  host 03:00.3  ready, 8 I/O queues
  model "BF2 Storage"  serial BF2S0123456789ABCDEF  firmware 0.1.0
  nsid 1    vm1          file      16 GiB  4096  rw  path=/data/bf2-storage/vm1.img
  nsid 2    scratch      ram        8 GiB   512  rw
# bf2-storage detach scratch                # or: detach nvme0 --nsid 2
# bf2-storage volume rm scratch
```

Attach and detach reach the host at once: it gets a Namespace Attribute
Changed event and rescans, so disks come and go without a reset. Detaching a
namespace the host is using is like pulling the disk.

On the host, `nvme0nX` counts namespaces in the order Linux found them, not by
nsid. For stable names use `/dev/disk/by-id/nvme-uuid.*` (fixed per serial and
volume name) or `cat /sys/block/nvme0nX/nsid`.

Changes last until the daemon stops. To keep them:

```sh
rw; bf2-storage config save; ro      # writes the running state to the config
```

The other way round, edit the file and run `bf2-storage config reload` (or
send the daemon SIGHUP). Only what changed is touched: volumes whose settings
stayed the same stay open and attached. Identity settings (model, serial, ...)
and new functions need a daemon restart (below).

### Restarting the daemon

The host's connection to the controller does not survive a daemon restart.
With the host driver still bound, the host only notices at its next command
timeout -- up to 60 s in which `nvme list` or I/O on the disk hangs -- then
resets the controller and carries on. To avoid that, take the host off first:

```sh
host$ echo 0000:03:00.3 > /sys/bus/pci/drivers/nvme/unbind   # clean shutdown
dpu$  systemctl restart bf2-storage
host$ echo 0000:03:00.3 > /sys/bus/pci/drivers/nvme/bind
```

This is also how a new identity reaches the host. Linux reads model, serial
and firmware revision when its driver attaches, not on a controller reset:

```sh
dpu$ rw; editor /etc/bf2-storage/config.yaml     # functions: nvme0: model: ...
dpu$ bf2-storage config check; ro
     ...then unbind, restart, bind as above
```

`/dev/disk/by-id/nvme-<model>_<serial>` changes with the model; the
`nvme-uuid.*` links do not, so use those in `/etc/fstab`.

Runtime changes (`volume create`, `attach`, ...) that were not saved with
`config save` are gone after a restart.

### Watching it

```sh
bf2-storage stats                    # counters per namespace
bf2-storage stats --interval 1       # rates, every second
bf2-storage trace                    # every command the host sends, live
bf2-storage trace --admin            # admin commands only
bf2-storage functions                # what the firmware emulates (no daemon needed)
```
| virtio-blk | on the back burner |

## Configuration

`/etc/bf2-storage/config.yaml` -- see [examples/config.yaml](examples/config.yaml):

```yaml
functions:
  nvme0:
    model: BF2 Storage        # what `nvme list` shows on the host
volumes:
  vm1:
    type: file
    path: /data/bf2-storage/vm1.img
    size: 16G
attach:
  - volume: vm1
    function: nvme0
    nsid: 1
```

```sh
bf2-storage config check /etc/bf2-storage/config.yaml
bf2-storage backends          # volume types and their settings
```

Volumes that must persist go on `/data`, the DPU's writable partition (the
root filesystem is read-only; `rw` / `ro` toggle it when the config in `/etc`
needs changing).

### ISO images over HTTP

`http-iso` serves an ISO from an HTTP server as a read-only disk: the host sees
the ISO's bytes, as on a USB stick it was `dd`'d to. Linux mounts it, and a
UEFI host can boot it if the ISO is a *hybrid* image (most Linux installers;
Windows install ISOs are not, so they are readable but not bootable this way).

```yaml
volumes:
  netinst:
    type: http-iso
    url: http://mirror.lan/debian-13.2.0-amd64-netinst.iso
    cache: /data/bf2-storage/iso-cache   # or `ram` (the default)
    # chunk_size: 1M      the piece that is fetched and cached (64K-64M)
    # readahead: 1M       fetch at least this much per request (up to 64M)
    # cache_size: 512M    the RAM cache's limit; least recently used go first
```

- Every read the cache cannot answer becomes **one** HTTP Range request for
  whole chunks, at least `readahead` long; two readers missing the same chunk
  share one request. Raise `readahead` to be gentler on the server: reading
  a 67 MiB ISO took 67 requests at the default and 12 at `readahead: 8M`.
- A **directory cache** keeps a sparse copy that survives restarts. Once it
  holds the whole ISO, the volume opens and serves with the server gone.
- **Checked at `volume create`:** the server must answer Range requests and
  the file must be an ISO, so a wrong URL fails there, not on the host.
  `status` shows the volume label, whether it is bootable, and the cache.
- The file must not change while in use: its ETag (or Last-Modified) is
  recorded and sent along as `If-Range`, so a replaced ISO turns into read
  errors on the host instead of a mix of two releases.
- Plain `http://` only (no TLS, no passwords in the URL); redirects are
  followed when the volume opens. A fetch gives up after 20 s, so the host
  sees a read error before its own 30 s timeout.
- The DPU itself has to reach the server. At boot, a volume whose server is
  not reachable yet (and that has no complete cache) fails to open;
  `bf2-storage config reload` retries it.

Swapping the ISO is `detach` one volume and `attach` another: the host sees
the change at once, like a disc change.

### Config syntax

Any YAML 1.2 is accepted (parsed with [saphyr](https://crates.io/crates/saphyr)).
Values are read as written, so `firmware: 1.10` stays `1.10`. Duplicate keys
and unknown settings are errors, reported with their line number.

### What the host sees

The daemon answers the NVMe Identify commands itself, so **model, serial,
firmware revision, subsystem NQN** and the namespace IDs are set here. The
**PCI** IDs `lspci` shows are firmware settings instead (`mlxconfig ...
NVME_EMULATION_VENDOR_ID`, `_DEVICE_ID`, `_SUBSYSTEM_VENDOR_ID`,
`_SUBSYSTEM_ID`) and need a host power cycle.

## Writing a backend

A backend answers three questions -- how big, read bytes, write bytes:

```rust
pub trait Backend: Send + Sync {
    fn geometry(&self) -> Geometry;
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
    fn flush(&self) -> io::Result<()> { Ok(()) }                  // optional
    fn supports_discard(&self) -> bool { false }                    // optional
    fn discard(&self, offset: u64, len: u64) -> io::Result<()> { .. } // optional
    fn details(&self) -> Option<String> { None }   // optional: a line for `status`
}
```

Then describe it with a `Kind` (its `type:` name, its settings, an `open`
function), add it to `KINDS` in [src/backend/mod.rs](src/backend/mod.rs), and
run the shared `conformance::check` in its tests. The config file and the CLI
pick it up from there. Calls are blocking and come from worker threads, so a
slow backend (say, one that speaks HTTP) only delays its own requests. The full
contract is at the top of `src/backend/mod.rs`; `src/backend/ram.rs` is the
smallest complete example, `src/backend/http_iso.rs` one that talks to a server.

## Building

Everything runs in Docker, as with bf2-tool -- no Rust toolchain on the host.

```sh
make test      # unit tests
make build     # out/bf2-storage, static aarch64 binary for the DPU
make check     # tests + aarch64 and x86_64 builds, static-checked
make deploy    # build, then scp to $(DPU):/usr/local/sbin (DPU=root@...)
```

## Licence

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE),
at your option. See [NOTICE](NOTICE).
