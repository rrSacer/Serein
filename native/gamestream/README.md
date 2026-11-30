# Native Sunshine/Moonlight adapter (Linux x86_64)

This directory builds a separate GPL-3.0-or-later process, `serein-moonlight`.
It links the **actual moonlight-common-c** Streaming Core, uses **Moonlight Embedded's
libgamestream** for NvHTTP launch/pairing, and **FFmpeg** for low-delay H.264 decoding
with hardware probing and software fallback, plus HEVC/AV1 on validated hardware. It does not create a player window.
Serein uploads its decoded NV12/I420 planes to the existing wgpu video renderer in the call panel.

The Sunshine host is the official `v2026.914.233613` Linux x86_64 AppImage,
extracted beside the application, with its upstream binaries, assets and notices intact.
The pinned download is checked against SHA-256 before extraction. No existing Sunshine
configuration, paired clients, service or process is modified.

## Pinned source

- Sunshine: https://github.com/LizardByte/Sunshine/tree/63d35f702ee9e362e43263742981836ec0710384
- Moonlight Streaming Core: https://github.com/moonlight-stream/moonlight-common-c/tree/b618ef257573b49d779ed8bf47ff1f46deca7154
- Moonlight Embedded pairing: https://github.com/moonlight-stream/moonlight-embedded/tree/33142e58ebd576085a076f4ce24881d20b3c4ef5

CMake fetches the exact commits, including Moonlight's own ENet/nanors submodules.
`prepare.py` copies the original pairing library with its notices and applies small,
checked changes: random client identity, bounded certificate/HTTP data, trusted server
certificate and network timeouts. The adapter's complete corresponding source, the
pinned Moonlight sources and these build files are included in CI packages.
Sunshine's corresponding source is available at the source commit above.

## Data path and lifetime

Serein's certificate-pinned QUIC invitation carries **only authentication, the Sunshine
server certificate, stream parameters and ephemeral pairing approval**. Video, audio,
FEC and recovery go directly between Sunshine and Moonlight over their own protocol.
There is no QUIC media relay or second encoding stage in this path.

One isolated Sunshine process is owned by each share. Its configuration, RSA identity,
admin credentials and paired client state live in a fresh directory with mode 0700;
private files have mode 0600. Keyboard/mouse/controller input and UPnP are disabled.
The local admin API accepts loopback clients only. The server certificate reaches the
receiver over the pinned invitation channel, and NvHTTP HTTPS trusts that certificate.
The helper is killed when watching ends. The private host process is killed and its
state is deleted when sharing ends. Leaving a viewer lease disables its paired certificate, terminates that native session and removes the identity. Cleanup failure stops the host rather than retaining access. Old QUIC invitations remain a separately identified
legacy path. Ordinary packages without the native runtime retain that explicitly labeled legacy path; opening a native invitation without its receiver produces an installation error.

The helper output is bounded: one latest decoded picture, eight stereo audio packets,
4K SDR pictures and at most 6 MiB per compressed frame. The Rust reader validates every
IPC header and plane length before forwarding frames. Audio stays stereo, including
while the mono participant voice call is active, and uses Serein's selected media device
and stream volume. Helpers do not access a microphone.

## Current limits and acceptance

The adapter always supports **H.264 SDR** with software fallback. It advertises HEVC/AV1 SDR only after successfully decoding a generated 720p keyframe on a hardware surface; mere driver/context creation is insufficient. HDR and 4:4:4 are not advertised.
FFmpeg hardware decoding currently downloads a decoded surface into system memory;
Serein then uploads its native YUV planes. This avoids recompression but is **not** the
same GPU presentation path as Moonlight Qt and is **not zero copy**. Preserving or
improving latency must be demonstrated by measurements on the target machines.

The Linux host offers monitor selection through the system picker or the full X11 desktop. The pinned Sunshine portal captures monitors with the cursor included; per-window capture and hiding the cursor are unavailable in this native path. Output resolutions are explicit: the old unknown-size `Source` bound is not advertised as an actual 4K source. The sharer sees a muted 640×360, 15 FPS Moonlight preview from the same capture over
loopback. It uses a separate encoder/decoder session and does not count as a remote viewer. Sunshine chooses
its encoder, including its software fallback. High resolution/FPS on CPUs without codecs
must be measured rather than promised. On Linux, system audio mixes identifiable application playback streams through PulseAudio or
PipeWire-Pulse. Sunshine receives only that mix through a temporary PulseAudio sink. Serein's
call playback, notifications and watched streams are always excluded. The share dialog can also
exclude other applications by executable name. Applications appear once they play sound and the
list is refreshed. Selections apply to the next share and stay in memory until Serein exits.
If the filtered output cannot be created, start sharing with audio off. Additional viewers consume host bandwidth and
may require additional encoder resources; a selected bitrate is per viewer.

CI builds this adapter and the Rust client, runs bounded-envelope tests, and exercises
Sunshine/Moonlight on a synthetic Xvfb display, including remote rejoin while the local preview stays active. This does not establish real GPU performance,
Tailscale route quality, sustained gaming FPS, or visual parity on two physical computers.
Use the same hardware, route, display settings, codec and bitrate for the acceptance
comparison against the original Sunshine/Moonlight. Compare encode/decode/presentation
latency, presented FPS, drops and motion detail. Also check join/leave/rejoin, multiple
viewers, cancellation and machines without hardware codecs.

The v0.2.0 release used the legacy QUIC implementation. Releases beginning with v0.3.0 bundle the native runtime.
