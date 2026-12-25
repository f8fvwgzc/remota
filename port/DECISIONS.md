# Decisions

The original is `reference/tailremote` (tailremote v2.4.0, commit f35f252, AGPL-3.0, by Lewis Orton).

## ADR-001: Remota is a pure Rust app, not a wrapper
Status: accepted (2026-12-25)
Decision: every host component is rewritten in Rust; no Swift or C from the original is compiled in.
Consequences: Mbed TLS is replaced by the `dimpl` crate (DTLS) and RustCrypto (SRTP). Apple frameworks are called through the `objc2` crates.

## ADR-002: Latest stable Rust, pinned
Status: accepted (2026-12-25)
Context: Rust has no LTS channel.
Decision: `rust-toolchain.toml` pins 1.101.0, the latest stable. The user's global default is untouched.

## ADR-003: The browser viewer stays JavaScript
Status: accepted (2026-12-25)
Context: `web/` runs inside the other computer's browser, not on the host.
Decision: ship it as is, rebranded, embedded in the binary. Translations are served by the host instead of being fetched from the original author's CDN.

## ADR-004: Own identity
Status: accepted (2026-12-25)
Decision: all names come from `remota_core::brand`. Remota does not discover, or share settings with, TailRemote installs. Ports are unchanged (17581 loopback, 7443 tailnet, 7444 LAN), so the two cannot run at the same time.
Consequences: LICENSE stays AGPL-3.0 and NOTICE.md credits the original.

## ADR-005: No update feed
Status: accepted (2026-12-25)
Context: the original's updater downloads, verifies and installs signed TailRemote builds, which would replace Remota.
Decision: the update API and status payload exist (the viewer reads them) and always report `idle`. Nothing is downloaded or installed until Remota has a feed of its own.

## ADR-006: Threads, not async
Status: accepted (2026-12-25)
Context: the original uses Swift actors and the main actor.
Decision: blocking std threads with `parking_lot` locks; one thread per HTTP connection, one I/O thread per WebRTC session. Work that AppKit requires on the main thread hops there explicitly.
Consequences: never hold a lock while calling out (events, hooks, main-thread hops).

## ADR-007: Order of hosts
Status: accepted (2026-12-25)
Decision: macOS first, because it can be built and tested on this machine. The portable crates depend only on the traits in `remota-core`, so Linux and Windows hosts can follow.

## ADR-008: A second copy leaves the first alone
Status: accepted (2026-12-25)
Decision: a second copy that cannot open its port leaves the first copy's key file alone. The original overwrites and then deletes it, which locks out the first copy's command line. The host takes its port first, writes the key, and only then accepts connections, so a command never meets a host without a key.

## ADR-009: Test picture
Status: accepted (2026-12-25)
Decision: `REMOTA_TEST_PATTERN=1920x1080@60` in the host's environment replaces the screen with a moving pattern, to test a connection without the Screen Recording permission. No network request can turn it on.

## ADR-010: The lock-screen daemon checks its clients more strictly
Status: accepted (2026-12-25)
Context: a program of the logged-in user could connect to the root daemon, send input, and then turn itself into the genuine Remota binary before the signature check ran. The original makes the same checks in the same order.
Decision: the daemon also refuses a socket that was inherited rather than opened by the client, and a client whose identity changes during the check.
Consequences: a client must keep its socket close-on-exec. The check still has to be confirmed with the real root daemon.

## ADR-011: Permission status is cached once
Status: accepted (2026-12-25)
Decision: only `remota-host` caches the permission and login-item status (2 s); `remota-macos` always reads it from macOS.

## ADR-012: A dead session always says so
Status: accepted (2026-12-25)
Context: in the original, a failed socket wait ends a session's I/O thread without a disconnect event, and a crash ends the whole program. The host then waits for silence, or for ever.
Decision: whenever anything but `close()` ends the I/O thread, a panic included, the engine clears its connected flags and reports the disconnect once.

## ADR-013: DTLS records are put in order before dimpl sees them
Status: accepted (2026-12-25)
Context: dimpl keeps the first fragment of a handshake message for ever and only joins fragments that line up. A repeated flight cut into other sizes, or one forged record, could stall a handshake that the original completes.
Decision: a small sequencer in `remota-rtc` hands dimpl whole messages in order. It keeps at most 8 messages of 16 KiB.

## ADR-014: Offers with `a=setup:passive` are accepted
Status: accepted (2026-12-25)
Decision: as in the original library's default build, the host becomes the DTLS client. The original's packaged apps switch this off to save space. Browsers never send such an offer.

## ADR-015: Settings survive a bad file and a second writer
Status: accepted (2026-12-25)
Context: the original treats a damaged settings file as empty and erases it on the next save, and its lock covers one process, so the app and the command line can undo each other's changes.
Decision: a damaged file is kept as `settings.json.unreadable` before saving, and saving takes a lock that both processes respect. LAN settings are read and changed under that lock, and the app reads them again once its port is open; from then on the command line asks the app. The home folder comes from the user database, not from `$HOME`.

## ADR-016: A full LAN port makes room for a new device
Status: accepted (2026-12-25)
Context: the port allows 96 connections, 32 per device; the original has no limit. Three devices without the code could fill it and lock the owner out.
Decision: when all are taken, the oldest connection that has not signed in is closed, of the device that holds the most of those, unless the newcomer holds as many. Connections that sent a valid code or cookie are never closed for a newcomer, until the code is replaced.

## ADR-017: No tailnet route without the local port
Status: accepted (2026-12-25)
Context: when another program holds port 17581, the original's open window can still publish that port to the tailnet.
Decision: nothing asks Tailscale for a route until this process has the port. The window shows the start-up error on both tabs instead, and no link; LAN mode cannot be switched on then, so that nothing is reachable while the window says so. Opening the app again, or refreshing, tries to start again.

## ADR-018: The source is not served by the host
Status: proposed; the owner decides
Context: AGPL section 13 asks for an offer of the source to everyone who uses a modified version over a network. As long as the owner is the only user, nobody needs the offer.
Decision: the host does not hand out the source by itself, because that would publish the owner's code without asking. Before others use it, add a link to a public repository to the viewer, or serve an archive.
