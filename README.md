# Remota

Control this Mac from a browser on another computer. Screen, sound, mouse, keyboard, clipboard and
files go straight between the two computers; there is no account and no server in between.

Remota is a Rust port of [TailRemote](https://github.com/LewisOrton/tailremote) (see
[NOTICE.md](NOTICE.md)). The Mac being controlled runs Remota. The other computer needs only a
current browser: Chrome, Edge, Safari or Firefox.

## Try it with two computers on one Wi-Fi

On this Mac:

1. Download the app from the [latest release](https://github.com/f8fvwgzc/remota/releases/latest) (Macs
   with Apple silicon, macOS 13 or later) and unzip it, or build it with `./scripts/build-app.sh`,
   which puts it in `dist`. Drag `Remota.app` into your Applications folder and open it there. If you
   open it inside Documents, Desktop or Downloads, macOS holds the picture back until you answer its
   question about access to that folder.

   Apple has not checked the downloaded app, so macOS refuses to open it the first time. Go to
   **System Settings → Privacy & Security**, scroll down and click **Open Anyway**. An app you built
   yourself opens directly.
2. In the Remota window, allow **Screen Recording** and **Accessibility**. macOS may ask you to
   quit and reopen Remota after the first one.
3. Choose the **LAN / VPN** tab and turn it on. If macOS asks about the local network or incoming
   connections, allow it.
4. Click **Copy Link**. The link looks like `http://192.168.1.2:7444/t/ABC123`.

On the other computer, open the link. This Mac's screen appears.

Then check, one by one: the picture moves smoothly, the mouse and keyboard work, copied text
arrives on the other side, and a file dragged into the browser lands on this Mac.

### Is it really peer-to-peer?

- **Simplest:** with the session running, unplug the router's internet cable but leave its Wi-Fi on.
  Everything keeps working, because nothing leaves your home.
- **Exact:** in Chrome or Edge on the other computer, open `chrome://webrtc-internals`. The selected
  candidate pair says `host` on both sides, and the remote address is this Mac's home address, such
  as `192.168.1.x`. The browser hides its own address: it is empty or a random name ending in
  `.local`. Remota sets up no STUN or TURN servers, so there is no relay it could use.

Screen, sound, mouse and keyboard use an encrypted UDP connection. The web page, files and most
copied text use HTTP, also directly between the two computers. (Text of up to 64 KB that you copy on
this Mac is sent encrypted.)

### If it does not connect

| What you see | What to do |
| --- | --- |
| The page does not open | Both computers must be on the same Wi-Fi. Guest networks and "client isolation" on the router block this. |
| The page opens but there is no picture | Allow Screen Recording, then quit and reopen Remota. Make sure it runs from the Applications folder. |
| The picture works but the mouse does not | Allow Accessibility. |
| The code keeps being refused | After 5 wrong tries that computer has to wait up to a minute. Then use the current link. |

To tell a network problem from a permission problem, run Remota in a terminal with a moving test
picture, which needs no permission. Quit the app first:

```bash
REMOTA_TEST_PATTERN=1920x1080@60 /Applications/Remota.app/Contents/MacOS/remota serve
```

## Good to know

- **LAN mode uses plain HTTP**, as in the original. On your Wi-Fi the access code, copied text and
  files are not encrypted, in either direction; the screen, sound, mouse and keyboard are. Do not copy
  or paste passwords, and use it only on a network you trust. Browsers also limit clipboard access on
  HTTP pages. With Tailscale on both computers, use the Tailscale tab instead, which is HTTPS
  throughout.
- **Start at login** is switched on the first time the app opens, as in the original. Turn it off in
  the window.
- **Updates**: Remota does not check for updates.
- **Signing**: builds are signed ad hoc, so macOS asks for the permissions again after each rebuild,
  and a **Remote unlock** service from the old build refuses the new one. Turn Remote unlock off
  before you rebuild and on again afterwards. Set `SIGN_IDENTITY` to a certificate name before
  building, for example `SIGN_IDENTITY="Apple Development"`, to avoid both.

## Command line

`/Applications/Remota.app/Contents/MacOS/remota --help` lists the commands. The most useful are `status`,
`direct on`, `direct off`, `direct rotate-token` and `serve`.

## Code

A Cargo workspace on the latest stable Rust (pinned in `rust-toolchain.toml`).
[port/MAP.md](port/MAP.md) shows where each part of the original went, and
[port/DECISIONS.md](port/DECISIONS.md) why things are the way they are.

```bash
cargo test --workspace
```

Only the macOS host is ported. The original's Windows and Linux hosts are not.

## Licence

GNU AGPL v3.0, the same as the original. See [LICENSE](LICENSE). If other people use your copy, also
only through the browser, the licence asks you to offer them its source code, for example with a link
to a public repository. Remota does not show such a link yet.
