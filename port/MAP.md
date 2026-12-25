# Source map

Paths on the left are in the original, `reference/tailremote` (not part of this repository); `S` is `macos/Sources/TailRemote`.

| Original | Remota |
| --- | --- |
| shared types spread over `S` | `crates/remota-core` (types, settings, control frames, traits between layers) |
| `tailrtc/` (C WebRTC engine), Mbed TLS | `crates/remota-rtc` |
| `S/{TailHTTP,Server,ServerDirectAuth,DirectNetwork,DirectNetworkBonjour}.swift`, `web/` | `crates/remota-net` |
| `S/{TSAccess,TailscaleProxyPeer,PeerDiscovery,WakeOnLAN}.swift`, `shared/MiniQr.c` | `crates/remota-tailnet` |
| `S/{HostController,HostControllerRoutes,PlatformStatusCache,CLI,AITroubleshoot,Updater*}.swift` | `crates/remota-host` |
| `S/Media/*.swift` | `crates/remota-macos/src/media` |
| `S/Platform/{PlatformDisplays,PlatformDisplayMode,PlatformPower,PlatformPermissions}.swift`, `VirtualDisplay` | `crates/remota-macos/src/{displays,system}` |
| `S/Platform/{PlatformInput,PrivilegedInputDaemon}.swift` | `crates/remota-macos/src/input` |
| `S/Platform/{PlatformTransfer,DropTargetProbe,NativeFileDrag}.swift` | `crates/remota-macos/src/transfer` |
| `S/UI/*.swift`, `S/NonModalAlert.swift` | `crates/remota-ui` |
| `S/App.swift` | `crates/remota-app` |
| `macos/build.sh`, `macos/Packaging` | `scripts/build-app.sh`, `packaging` |

Not ported: `windows/` and `linux/` hosts, `shared/TailOpus.c` (only those hosts use it),
`S/UpdaterInstall.swift` (ADR-005), `S/UI/UITestHarness.swift` and the benchmark hooks
(development tools), and the Mbed TLS acceleration variants in `tailrtc/src` (no Mbed TLS here).

Kept as the original does it, though a user may notice:

- Quitting Remota during an upload leaves the unfinished file under its final name.
- A pasted file whose name contains a backslash or a line break is uploaded and then refused.
- macOS does not let the host ask Finder which folder a window shows, because the app does not say
  why it wants to. A file dropped on a Finder window goes to Downloads.
- Someone on the same network can make a signed-in viewer's computer wait up to a minute before it
  can sign in again, by sending wrong codes from its browser.
