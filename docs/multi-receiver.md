# Native multi-receiver development

Status: design and implementation plan  
Development branch: feature/native-multi-receiver-linux  
Initial runtime target: Linux x64  
Long-term package targets: Linux x64/arm64, Windows x64 and Android

## Goal

Run multiple physical DAB SDR receivers inside one MagicDAB process and one web
interface. Each receiver is independently tuned and demodulated. The receivers
share the station/ensemble database and transmitter database, while retaining
their own RF measurements and reception provenance.

This is different from the existing ETI/EDI channel maps and IQ side slots:
those consume already-demodulated multiplex streams or recordings. A physical
receiver slot owns an SDR input and an independent ReceiverHandle, and can
therefore provide live RF measurements such as SNR, spectrum and TII.

## Initial milestone (Linux)

The first end-to-end milestone uses the hardware already available on the
Schalkau Linux host: one RTL-SDR stick and one HackRF One, in one MagicDAB
process. The existing main receiver remains receiver 0; the additional
receiver is configured as a persistent physical slot.

- open and configure the RTL-SDR and HackRF independently;
- assign each receiver a stable ID and a human-readable antenna label;
- tune each receiver to a different DAB channel at the same time;
- run one DAB demodulator per device;
- expose both receiver states and independent signal/TII information;
- merge identical ensembles in the station list without losing per-receiver
  reception details;
- leave the existing single-device configuration and one-receiver startup
  behavior unchanged when only one receiver is configured.

The initial UI must identify the receiver/antenna that produced each measurement.
The receiver count is configured and resource-limited; it is not an unlimited
hardware promise.

## Architecture principles

### 1. One receiver engine per physical input

Each physical receiver owns:

- a magicdab_sdr::InputDevice;
- a magicdab_dab::receiver::ReceiverHandle;
- its own sample callback/queue and event forwarding;
- channel/frequency, gain, PPM, bandwidth and antenna configuration;
- ensemble, services, signal statistics and TII decoding state;
- device status, reconnect/error state and optional raw recording state.

The existing ReceiverHandle is already self-contained (thread, sample queue,
ETI frame channel, command channel and event channel). The radio controller
should dispatch receiver events by a stable receiver ID rather than assuming
all events belong to the single current receiver.

### 2. Shared application services

These remain shared at application scope:

- web server, WebSocket hub and authentication;
- transmitter database and TII lookup/cache;
- SPI/logo and programme-guide stores;
- ensemble/service index and change log;
- public tunnel and server-map identity;
- application settings and API tokens.

Per-receiver information must not be stored in global fields that silently
overwrite another receiver's state.

### 3. Shared station database with reception provenance

An ensemble is identified by its broadcast identity (at minimum ECC/EId and
the tuned DAB channel), not by the receiver that heard it. The station list
must not show duplicate ensemble entries merely because several tuners heard
the same multiplex.

Each ensemble entry should retain a list of reception observations keyed by
receiver ID. Each observation carries its own last-seen timestamp, SNR and TII
codes. Existing aggregate fields and old servicelist.json files must remain
readable; new serialized fields need defaults/migration tests.

TII must remain attached to the receiver observation that decoded it. Do not
combine TII codes from different receiver inputs into a measurement that looks
as though one antenna decoded all of them.

### 4. Distinguish physical receivers from ETI/EDI and recording slots

Do not turn ETI/EDI channel maps into a fake physical receiver. Preserve the
current mapped-source implementation and behavior. The internal slot model
may be generalized only where this reduces duplication without conflating:

- live RF receivers (IQ samples and RF measurements);
- ETI/EDI streams (decoded transport frames, no live RF spectrum/TII);
- IQ recordings (sample playback);
- DX recording playback (recorded RF side information).

### 5. Portable SDR layer

Multi-receiver orchestration belongs in platform-independent Rust. Device
opening stays behind magicdab_sdr::InputDevice and platform-specific backends:

- Linux: first hardware implementation and validation;
- Windows: same receiver orchestration, with the appropriate bundled/runtime
  device libraries and USB drivers;
- Android: the same orchestration, with the Kotlin USB bridge extended to
  request and pass multiple independently opened USB file descriptors.

Do not put Linux-only device enumeration, file descriptors or USB assumptions
in the shared radio controller. Platform-specific capabilities must be
reported explicitly by the SDR layer.

## Configuration compatibility

The existing single device setting must continue to work. A future list
setting (provisionally devices) should take precedence only when explicitly
present and valid. Loading an old settings file must not create duplicate
receivers or silently select a different tuner.

Each configured receiver needs a stable identifier, label, input configuration,
enabled state and, where supported, initial channel. Duplicate physical device
selections must be rejected with a clear error rather than racing to open the
same device twice.

## Implementation stages

1. **Inventory and refactor seam** — identify every main-receiver field and
   event handler in radio.rs; document which state is per-receiver and which
   is shared. Add tests before moving state.
2. **Receiver model** — introduce a typed receiver collection and event
   dispatch keyed by receiver ID. Keep a single configured receiver behavior
   unchanged.
3. **RTL-SDR + HackRF on Linux** — open one of each backend, tune independently,
   receive concurrently, and report independent status/SNR/TII. The initial
   Schalkau validation is this mixed-device configuration.
4. **Shared ensemble index** — aggregate identical ensembles and services while
   preserving per-receiver observation records and backward-compatible JSON.
5. **Web interface** — receiver cards/selection, antenna labels, per-receiver
   status, signal and TII display; preserve existing single-receiver UI.
6. **Additional Linux backends** — validate RTL-SDR + HackRF and supported
   SoapySDR hardware. Add explicit backend capability reporting.
7. **Windows and Android** — build/test the portable Rust core on Windows;
   extend Android USB permission/descriptor handling and test multiple sticks.
8. **Release readiness** — CI builds, migration tests, hardware test notes,
   updated README and documentation, then a separate upstream pull request.

## Acceptance criteria for the first Linux milestone

- One MagicDAB process and one HTTP port only.
- One RTL-SDR and one HackRF are open at the same time.
- Each receiver can be tuned without changing the other receiver's frequency.
- Each receiver reports independent lock/sync and SNR.
- TII codes remain attributed to the receiver that decoded them.
- Identical ensembles appear once in the shared list, with two reception
  observations.
- Stopping or losing one receiver does not stop or retune the other.
- One-device configurations and existing data directories continue to work.
- No changes are made to a production MagicDAB installation as part of tests.

## Out of scope for the first milestone

- Arbitrarily large receiver counts without hardware/CPU/USB limits.
- Automatic selection of the "best" antenna or RF diversity combining.
- Simultaneous multi-receiver DX scan scheduling.
- Android multi-stick support before the Linux receiver model is stable.
- Changes to the independent FMLIST/DABLIST TII database prototype.

## Test strategy

Start with unit tests and a deterministic sample/recording test path, then use
the Schalkau Linux test host with one RTL-SDR and one HackRF. Test both devices
on different DAB channels, then swap their configured roles if the SDR drivers
and USB topology permit. Record CPU use, dropped samples, USB topology and
device reconnect behavior. The production Schalkau instance and its data
directory are not test targets.
