# Ferry

Keep a folder on a Windows PC and a folder on an iPhone identical, over your
home Wi-Fi or the USB cable. No accounts, no cloud, no internet.

<p align="center">
  <img src="docs/screenshots.png" alt="The iPhone app's setup screen, the app syncing a folder from the PC, and the PC's tray panel">
</p>

```
windows/  Ferry.exe: the sync and its tray app (Rust, Tauri)
  src/rules.rs     the sync rules: what moves where, moves, conflicts, tidy root
  src/store.rs     the PC folder and the sync's own records in its .ferry folder
  src/server.rs    the Wi-Fi server the iPhone app talks to
  src/usb.rs       the iPhone over USB, through Apple's driver (usbmux, lockdown, AFC)
  src/cable.rs     the cable sync
  src/hub.rs       progress, history and settings for the panel
  src/engine.rs    runs it all on the chosen folder
  ui/              the tray panel and Settings
ios/      the iPhone app (SwiftUI), built with xtool
```

## On the PC

Run `Ferry.exe`. It sits in the taskbar's corner: click it for a panel showing
whether the iPhone can be reached over Wi-Fi and the cable, the sync in
progress and recent syncs; right-click for the menu. The first time, it asks
for the folder to sync, which can have any name and be anywhere.

Settings has the synced folder, start with Windows, the cable, notifications
(by default only when something needs you, like a pairing code) and paired
iPhones. Everything follows the Windows light or dark theme.

Ferry keeps its settings, pairings and log in `%APPDATA%\Ferry`, and its
records of each sync in the synced folder's hidden `.ferry`, so the folder can
be renamed or moved and pointed to again. If the folder is missing (say, a
drive that isn't plugged in), Ferry doesn't sync until it's back.

Windows asks once whether Ferry may use the network: allow it, on public
networks too if your Wi-Fi is set to public. The app finds the PC by itself;
Ferry announces itself on the network and doesn't need Apple's Bonjour.

## On the iPhone

The synced folder is **On My iPhone › Pages › Ferry**: inside Apple's free
Pages app, so it survives Ferry being deleted and the PC can reach it over the
cable. The Ferry app's setup screen explains this and asks you to pick it.

The first time, the app asks to pair: the PC shows a 6-digit code, which you
type into the app. The pairing is kept in the Keychain, so a reinstall doesn't
need it again.

## Over the cable

While the iPhone is plugged in (and trusts the PC), Ferry syncs the same
folder through Apple's own USB driver, and again every few seconds while it
stays plugged in. It needs the Apple Devices app (or iTunes) on the PC and
Pages on the iPhone; the Ferry app doesn't need to be open, or even installed.
It follows the same rules as Wi-Fi and shares the record of the last sync with
it; only one of the two runs at a time.

## How syncing works

- **Sync rules:** the two folders are kept the same. New files are copied
  across, and moves, renames and deletes are repeated on the other side. A file
  changed on one side replaces the other; a file changed on both sides is kept
  twice, with the iPhone's copy renamed `name (iPhone).ext` until you choose
  one in the app. If one side was edited and the other deleted, the edit wins.
- **Nothing is lost by accident:** deleted and replaced files are kept for 30
  days in the hidden `.ferry` folder on each side. If the iPhone's folder is
  suddenly completely empty (say, Ferry can't read it), its deletions aren't
  passed on.
- **Your folders, your way:** files stay wherever you put them. Ferry never
  sorts or moves anything on its own; it only repeats your moves on the other
  side.
- **Progress and pausing:** every file shows in the app, synced or not, with a
  progress bar per file, per folder and for the whole sync, and the PC's panel
  shows the same. Syncing can be paused on either side.
- **When it syncs:** over Wi-Fi when you open the app or tap **Sync now**,
  within a couple of seconds of a change on either side while the app is open,
  and now and then in the background (a Shortcuts automation that opens
  `ferry://sync` makes it sync whenever you get home); over the cable whenever
  it's plugged in.
- Wi-Fi traffic is plain HTTP on the local network, so use it on networks you
  trust.

## Development

```
cd windows
cargo test                     # the sync rules, server, cable (with a simulated iPhone)
cargo build --release          # windows/target/release/Ferry.exe

cd ios && bash build.sh        # unsigned build/Ferry.ipa (Linux, WSL or macOS), install with SideStore
```

`ios/build.sh` uses [xtool](https://github.com/xtool-org/xtool).

## License

Ferry is free software under the [GNU General Public License v3.0](LICENSE) or
any later version. You may use, change and share it; if you share a changed
version, it must stay under the same license, with its source available.
