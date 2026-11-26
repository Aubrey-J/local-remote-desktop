# Lantern Desktop

Lantern is a LAN-first desktop application for viewing and controlling another computer from a workspace. The controller and controlled computer run the same Tauri 2 application.

## Remote-control preview

1. Build and launch Lantern on both computers with `npm install` and `npm run tauri dev`, or install a desktop bundle.
2. On the computer to be controlled, select **启动被控端**. Lantern listens on TCP port `4200` and displays the LAN address it detects. In **应用设置 → 画面与控制**, choose which connected display to share; the selection applies to the next connection.
3. On the controller, add that private LAN address (for example, `192.168.1.24:4200`) and choose **连接控制**.
4. Approve the incoming request on the controlled computer. Only then does Lantern start sending the primary screen and accept mouse/keyboard events. Focus the remote screen to type; on a Mac controller, Command shortcuts are mapped to Control shortcuts on a Windows controlled computer. Windows receives physical key transitions for standard US-layout alphanumeric, punctuation, modifier, navigation, function, and numpad keys, so chords such as Shift+; produce the shifted key on the controlled computer's active keyboard layout. Use the expand button in the remote view to enter fullscreen, and press Escape or the button again to leave fullscreen.

Devices can be added manually or discovered on the local network when the other computer is running Lantern's controlled-device service; discovery only fills in the name and address after you select a result, and connection still requires the existing approval flow. The current computer is excluded from discovery results, and saving a device address checks all local network interfaces and rejects addresses that resolve back to this computer. Devices can be edited or removed from the three-dot menu on their card; removal requires a second confirmation. Device names and LAN addresses are stored locally. The workspace supports grid, tile, and list layouts. Grid/tile cards show a read-only live preview; click **在独立窗口中控制** to open the separate resizable control window. While it is open, the card preview is blurred and its status/action follows the independent connection; **断开** closes that window and disconnects. In list layout, use **打开控制窗口**. The control window connects independently and supports fullscreen. The desktop app uses native window fullscreen so Escape remains available to the remote computer and does not accidentally leave fullscreen; use the fullscreen button to exit. In browser preview, Lantern attempts to lock Escape, but support depends on the platform WebView and a warning appears if the key cannot be locked. Local OS window-switching/quit shortcuts remain local. The local pointer remains a standard pointer rather than changing to a crosshair. Application settings are grouped into **画面与控制**, **声音**, **剪贴板**, **窗口行为**, and **信任设备** sections. Every device has an ed25519 device key (`device-identity.json` in the app's local data directory, readable only by the current user on Unix). Each connection starts with a mutual challenge-response that signs both public keys and both nonces, so neither side can be impersonated by relaying messages. The approval dialog and **本机信息** show a device fingerprint (first 10 bytes of SHA-256 of the public key) so you can compare both screens. Trust is optional and only added after the controlled computer approves a request with **信任此设备** checked; it is bound to the device key, not to an IP address, so a different device that inherits the same IP is not auto-approved. The trust list in settings shows name, fingerprint, trusted time and last connection, and each entry can be revoked. The controller records the controlled computer's fingerprint on first connection and refuses a later connection if it changes (**重新信任此设备** accepts the new one). The old IP-based trust list is retired on upgrade (renamed to `trusted-devices.legacy.json`), so previously trusted controllers must be approved once more. Both computers must run the same version.

Clipboard synchronization is opt-in in settings on both computers. When enabled, text copied on either computer is synchronized automatically; each receiver approves the first clipboard update per connection, and later updates are written automatically until disconnect. Each new connection asks again. Manual send actions are also available. When a connection, clipboard, or file approval is waiting, Lantern shows and focuses its main window so the prompt is visible. Transfers are limited to 100 GiB; file reading, streaming SHA-256 hashing, resumable writes and flow control (1 MiB chunks, acknowledged sliding window) all run in Rust, and files are verified and saved to

Screen video is sent over a direct WebRTC media connection. In application settings, choose a connected display and choose quality-first (up to 2560 pixels wide, 8–20 Mbps), balanced (up to 1920 pixels wide, 4–12 Mbps), or smoothness-first (up to 1600 pixels wide, 16 ms capture interval and 3–12 Mbps). These are target limits; actual frame rate, resolution, and bitrate depend on the controlled display, hardware, and network. The selected display and quality mode apply when starting a new connection. Optional system audio is sent one way from the controlled computer to the controller over a WebRTC audio track. It is off by default and requires **在本机播放远端系统声音** on the controller and **允许本机系统声音共享** on the controlled computer; no microphone audio is captured. Linux requires a running PipeWire session. On macOS, loopback capture requires macOS 14.4 or later and may request system audio permission; screen control remains available on macOS 13–14.3. Audio capture errors do not interrupt screen control. If an established connection drops unexpectedly, the controller retries automatically up to 6 times (about 50 seconds, 1–20 s backoff); this can be turned off in **应用设置 → 画面与控制** and can be cancelled from the banner. Retries are not attempted after you disconnect, after the controlled computer rejects the request or stops its service, or after an agent-side error. The controlled computer issues a one-time, in-memory resume token valid for 2 minutes after the session ends, so an unexpected drop does not prompt for approval again; it is bound to the controller's device key and cleared when the controlled service stops. Keyboard and mouse input use a WebRTC data channel; the WebSocket on TCP port `4200` is retained for approval and connection signaling. The app prefers H.264 when the platform encoder is available and otherwise falls back to WebRTC's software codec. The live view reports the active codec/encoder and whether the encoder reports hardware acceleration. Hardware encoding uses VideoToolbox on macOS. On Windows the controlled computer probes the GPU's H.264 Media Foundation encoder (NVIDIA NVENC, AMD AMF, Intel Quick Sync) at connection time: if the controller offers H.264 and the probe succeeds, the screen is converted to NV12 on the CPU, encoded by the GPU as Constrained Baseline H.264, and pushed to WebRTC as a pre-encoded track (key-frame requests and bitrate updates from WebRTC are forwarded to the encoder). If the probe or the encoder fails, or hardware encoding is turned off in settings, it falls back to WebRTC's software codec, and a runtime failure disables hardware encoding until the app restarts. Linux currently uses software encoding. While connected, the controller can switch which of the controlled computer's displays is shown from the remote toolbar. Accounts and Internet/relay connectivity are not implemented yet.

Closing the main window hides Lantern in the system tray by default, leaving the remote-control service available. The tray menu can restore the window or exit; **应用设置 → 关闭窗口时** can change this to quit immediately. When a connection, clipboard, or file approval needs attention, Lantern attempts to show and focus its main window; if Windows keeps another app in the foreground, it requests OS attention (such as a flashing taskbar button) so you can switch back and respond. Linux tray visibility depends on the desktop environment's tray support.

Connections are limited to loopback, private, and link-local IP addresses; the controlled computer requires local approval unless that source IP was explicitly trusted. WebRTC encrypts media and control traffic between peers. The initial signaling handshake is LAN-only and has no account authentication, so use it only on a trusted network and do not expose port `4200` to the Internet. Allow TCP port `4200` and UDP ports `4201–4210` through the local firewall on the controlled computer. Optional LAN device discovery uses UDP broadcast on port `42011`; manual address entry remains available if broadcast is blocked. A connection that does not establish within 90 seconds is closed and can be retried from the error banner. Connection recovery remains manual. Disconnecting releases held keys and mouse buttons; incomplete file transfers remain available for the 30-day resume window unless canceled.

The **应用设置 → 诊断日志** page shows a small, rotating local event log that can be copied for troubleshooting. It records UTC Unix-millisecond timestamps, fixed event categories, and limited numeric counters (for example audio RTP packets/bytes, submitted frame counts, transfer sizes/progress, and input-message counts). It does not include device names or addresses, file names or contents, key values, clipboard data, screen content, or raw error text. Logs remain on this computer under the operating system's Lantern application log directory; nothing is uploaded.

### Operating-system permissions and limitations

- **macOS 13 or later:** required by the bundled WebRTC engine. Grant Lantern Screen Recording and Accessibility permissions in System Settings. Depending on the OS version, restart Lantern after changing permissions.
- **Windows:** standard desktop capture and input are supported by the underlying libraries; the secure desktop/UAC prompt cannot be controlled. Some games and elevated applications may ignore injected mouse events because they use exclusive fullscreen, raw-input paths, integrity-level isolation, or anti-cheat input filtering. Try windowed/borderless mode and run both applications at the same privilege level. Lantern does not bypass anti-cheat or secure-desktop protections.
- **Linux:** screen capture and input depend on the display server and desktop-session permissions. Wayland support varies by compositor and may require an X11 session.

## Development

Install JavaScript dependencies and start the desktop application:

```sh
npm install
npm run tauri dev
```

Build the frontend:

```sh
npm run build
```

Tauri's platform prerequisites are required to build desktop bundles. See the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) for Windows, macOS, and Linux.

The shared Lantern mark is maintained in [`public/lantern-icon.svg`](./public/lantern-icon.svg) and used by the app UI, favicon, tray, and native bundles. After changing it, regenerate the platform icons with:

```sh
npm run tauri -- icon public/lantern-icon.svg --output src-tauri/icons
```

To build a macOS DMG locally, run:

```sh
npm run build:mac
```

This uses the Clang runtime archive required by the bundled WebRTC engine and writes the DMG to `src-tauri/target/release/bundle/dmg/`.

## Cross-platform builds

The GitHub Actions workflow builds native installers on Linux, Windows, and macOS runners whenever a branch is pushed or a pull request is opened. It also supports manual runs from the repository's **Actions → Build desktop apps → Run workflow** page. Download the `lantern-linux`, `lantern-windows`, or `lantern-macos` artifact from a completed workflow run. Artifacts are retained for 14 days.

The workflow produces Debian and AppImage bundles on Linux, an NSIS installer on Windows, and a DMG on macOS. These are unsigned preview builds; publishing signed installers requires configuring the platform signing credentials in GitHub Actions secrets.

### Publish a versioned release

Pushing a version tag such as `v0.0.1` runs the three platform builds and creates a GitHub Release containing the `.deb`, `.AppImage`, `.exe`, and `.dmg` installers. After the tag's Actions run succeeds, users can download them from the [latest release](https://github.com/Aubrey-J/local-remote-desktop/releases/latest). To publish the initial release:

```sh
git tag v0.0.1
git push origin v0.0.1
```

The product version in `package.json`, `src-tauri/Cargo.toml`, `src-tauri/Cargo.lock`, and `src-tauri/tauri.conf.json` must match the tag before building.

### Product home page

The standalone product home page is in [`docs/index.html`](./docs/index.html). Enable GitHub Pages for the repository using **Settings → Pages → Deploy from a branch → main → /docs**. The page links downloads to GitHub Releases and directs bug reports to GitHub Issues.

## Planned

Accounts and Internet/relay connectivity are planned for later iterations.
