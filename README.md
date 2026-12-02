<p align="center"><img src="assets/logo.svg" alt="Glasshouse logo" width="128" height="128"></p>

<h1 align="center">Glasshouse</h1>

<p align="center"><em>Share your Windows desktop over RDP on your private LAN. Everything visible, nothing hidden.</em></p>

Glasshouse (binary: `glasshouse`) is an RDP server for Windows 10/11 that shares your logged-in desktop with standard clients
(mstsc, FreeRDP) on your local network, protected by TLS and a username/password.
Written in Rust on [IronRDP](https://github.com/Devolutions/IronRDP) (`ironrdp-server`).

## Quick start (Windows)

```powershell
glasshouse setup                                  # asks IP, username, password (>= 12 chars); creates cert; offers firewall rule
glasshouse start --ip 192.168.1.10 --port 3390    # tray icon appears; leave this console open
# on the other PC:  mstsc /v:192.168.1.10:3390   (enter the username/password you chose)
glasshouse stop                                   # or tray menu > Stop server, or Ctrl+C
```

On first connect mstsc shows a certificate warning (self-signed). Compare the SHA-256
fingerprint with the one printed by `glasshouse setup` before accepting.

Other commands: `glasshouse remove-firewall`, `glasshouse ips`, `glasshouse install-service` / `uninstall-service`
(see *Lock screen / UAC*), `glasshouse start --test-pattern` (serve a test image instead of the desktop).

## What it does

| Area | Behaviour |
|---|---|
| Transport / auth | TLS (self-signed, generated at setup) + username/password. No anonymous mode. Password is stored only as an Argon2id hash. Never logged. |
| Network policy | Binds to the one IP you choose (never `0.0.0.0`). Clients must be RFC1918 / link-local / ULA (or loopback). Others are dropped before TLS. |
| Lockout | 5 failed logins -> all logins locked for 5 min (`max_failed_attempts`, `lockout_seconds`). |
| Sessions | One client at a time; extra connections are refused. Unauthenticated connections are dropped after 30 s. Input and screen are only served after the validator accepted the session. |
| Visibility | Tray icon is always shown while running (the app refuses to run without it), balloon notification on connect/disconnect/lockout, menu: **Disconnect client**, **Stop server**. No hidden mode, no auto-start. |
| Video | DXGI Desktop Duplication (native dirty rectangles), all monitors composed into one virtual desktop; GDI fallback with tile diffing. Only the changed bounding region is encoded and sent; capped at `max_fps` (30). Host resolution/monitor changes are handled (resize). |
| Mouse | `SendInput` absolute, in physical pixels (the process is Per-Monitor-V2 DPI aware) so coordinates are exact under 125/150/200 % scaling and multi-monitor layouts (incl. negative origins). Wheel (vertical/horizontal), X buttons. |
| Keyboard | Scancodes with extended flag, Unicode (any character), modifiers, lock-key sync. All held keys/buttons are released on disconnect. |
| Clipboard | Text and images, both directions. |
| File transfer | Copy files in Explorer on one side, paste on the other. Host -> client is streamed on paste. Client -> host is downloaded to `Downloads\glasshouse\received-<time>\` then placed on the clipboard. Names are sanitised (no traversal, device names, ADS), limits: 1 GiB / 10 000 files (`max_transfer_mb`). |
| Audio | Host sound (WASAPI loopback of the default output) streamed as PCM. |
| Lock screen / UAC | Optional, via the manual-start service (below). |
| Internet clients | Off. `allow_public = true` in `config.toml` lifts the private-network checks; TLS + password + lockout still apply, but exposing RDP to the internet is strongly discouraged (use a VPN). |

Config: `%APPDATA%\glasshouse\config.toml` (also `server-cert.pem`, `server-key.pem`).

## Lock screen / UAC prompts

Windows only lets SYSTEM processes see the secure desktop. `glasshouse install-service` (elevated)
registers a **manual-start** service. `net start glasshouse` launches a visible `glasshouse start`
console in the active session with a SYSTEM token; the helper then follows the input desktop
(Winlogon / UAC) using GDI capture and injects input there. Stopping via the tray or
`net stop glasshouse` ends it. Without the service, the screen freezes on the last frame while a
secure desktop is shown and returns afterwards.

## Build

Local (Windows, Rust stable + MSVC): `cargo build --release` -> `target\release\glasshouse.exe`.
CI: `.github/workflows/build.yml` runs the tests and builds `glasshouse.exe` on `windows-latest`
and uploads it as the **glasshouse-windows-x64** artifact (and to the release for `v*` tags).
On macOS/Linux the crate builds in a development mode (test pattern + logged input) so the
protocol/auth code can be tested: `cargo test`.

## Tests

* Unit: password policy, Argon2, lockout (5 failures, reset, expiry), private-network policy,
  coordinate normalisation (exact for every pixel at 1280..3840 wide, negative multi-monitor origins),
  stuck-key release, dirty-rect handling, audio resampling, transfer path sanitising/limits.
* `tests/e2e.rs`: real RDP client handshake against the real server: valid login, second client
  refused, wrong password, wrong user, lockout (correct password refused while locked), recovery.

## Manual test checklist (Windows)

1. M1: `glasshouse start --ip <ip> --test-pattern`; mstsc connects, colour bars + moving square.
2. M2: wrong password -> "access denied"; 5 wrong -> tray "Logins locked", correct password refused ~5 min; 12-char minimum enforced at setup.
3. M3: normal start; open a window and drag it; CPU stays low when idle.
4. M4: set display scaling to 150 %; click corners/small buttons: pointer lands exactly.
5. M5: Ctrl+C/V, Shift, Alt+Tab, AltGr, type `€ é 日本` (Unicode), hold Ctrl and kill the client: Ctrl is not stuck.
6. M6: disconnect and reconnect repeatedly; change host resolution mid-session; plug a monitor.
7. M7: tray icon red while connected, notification shown, Disconnect and Stop server work; `glasshouse stop`; firewall rule exists only for the Private profile (`netsh advfirewall firewall show rule name="glasshouse (Private)"`).
8. Clipboard: copy text both ways; copy a file in Explorer, paste on the other machine (both directions).
9. Audio: play a video on the host; sound on the client (enable "Play on this computer").

## Known limitations

* Verified here only by unit/e2e tests on macOS and cross-compilation checks; the Windows-specific
  code (capture, SendInput, tray, clipboard, audio, service) needs the manual checklist above.
* Credentials are checked after the TLS handshake (RDP "TLS security" mode), not with NLA/CredSSP,
  because NLA needs the plaintext password or NT hash on the server. mstsc therefore asks for the
  username/password in its own dialog (use "Show Options" > username) and may warn the server does not
  support NLA. The self-signed certificate must be verified manually (fingerprint).
* Ctrl+Alt+Del cannot be injected (Windows blocks it); use Ctrl+Alt+End in mstsc for the security screen.
* The classic RDP mouse PDU used by mstsc has no middle button in IronRDP's decoder; middle click and
  X buttons work only with clients that use the extended/relative PDUs (FreeRDP).
* Remote cursor *shape* is not sent; the client shows its local cursor.
* Rotated monitors are captured unrotated. HDR/protected content may appear black.
* Multiple monitors appear as one wide desktop (no per-monitor RDP layout); the client window can be scaled.
* The client cannot resize the host desktop; host resolution changes are followed.
* Client -> host file transfer downloads eagerly when the client copies (bounded by `max_transfer_mb`).
* One failed-login counter is shared by all clients, so a LAN attacker can lock the owner out for 5 minutes.

## For future work (developer notes)

Layout: `src/` is platform independent (config, auth, netpolicy, tls, server loop, display pipeline,
input logic, transfer planning, audio conversion); `src/platform/windows_impl/` holds everything
Win32 (DXGI/GDI capture, SendInput, tray, clipboard, audio, service). `src/platform/other.rs` is the
macOS/Linux development backend.

Rules to keep when changing things:
* Never log or store a plaintext password; never add a mode without the tray icon or without auth.
* New remote-controlled data (clipboard, files) must be size-limited and path-sanitised (`transfer.rs`).
* Anything that touches input/screen must stay behind the "validator accepted" gate in `server.rs`.
* Run `cargo test` before pushing; CI builds the Windows exe from the same tree.

Roadmap ideas: NLA/CredSSP with a Credential-Manager-backed secret, remote cursor shape, per-monitor
layout (`/multimon`), lazy (on-paste) client->host file streaming via an OLE `IDataObject`,
per-IP lockout, H.264/EGFX for lower bandwidth, MSI installer.
