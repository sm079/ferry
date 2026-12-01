# Ferry

Keep a folder on a Windows PC and a folder on an iPhone identical. The iPhone
app syncs with the PC over your home Wi-Fi: no accounts, no cloud, no internet.

```
pc/     the PC side: a small server (Python standard library only)
  ferry.py        sync rules, Wi-Fi server, pairing, Bonjour, login item
  cable.py        sync over the USB cable
  apple_usb.py    talks to the iPhone through Apple's USB driver
  hub.py          sync progress, history and settings, for the tray app
  winnotify.py    Windows notifications
  tests/          unit tests for the sync rules and the HTTP API
windows/  Ferry.exe, the tray app (Rust, Tauri)
ios/    the iPhone app (SwiftUI), built with xtool
```

## On the PC: the tray app

`Ferry.exe` puts Ferry in the taskbar's corner. It starts the sync server in
the background (or uses one that's already running) and starts it again if it
stops. Click the icon for a panel showing whether the iPhone can be reached
over Wi-Fi and the cable, the sync in progress and recent syncs; right-click
for the menu. Settings has the synced folder, start with Windows, the cable,
notifications (by default only when something needs you, like a pairing
code) and paired iPhones. It follows the Windows light or dark theme.

```
cd windows
cargo build --release          # windows/target/release/Ferry.exe
```

It needs Python on the PATH and finds `pc/ferry.py` above itself, so run it
from where it's built (or set `FERRY_PC` to the `pc` folder).

## On the PC: the server alone

```
python pc/ferry.py "D:\Ferry" --install   # sync that folder, now and at every login
python pc/ferry.py --uninstall           # stop it and remove it from login
python pc/ferry.py                       # or run it in this window
python pc/ferry.py --where               # show which folder is synced
```

The synced folder can have any name and be anywhere. The folder you give is
saved (in `pc/ferry-config.json`) and used from then on; to change it, run
`--install` again with the new one. The sync's own records live inside the
folder, so it can also be renamed or moved and pointed to again. If the folder
is missing when Ferry starts (say, a drive that isn't plugged in), it doesn't
sync.

Python must be allowed through the Windows firewall for the network the PC is
on. Bonjour (installed with Apple's software) lets the app find the PC by
itself; otherwise type the PC's address into the app's Settings.

Pairings are stored in `pc/ferry-devices.json` and activity is logged to
`pc/ferry.log`. Settings live in `pc/ferry-config.json`, and the history of
recent syncs in the folder's hidden `.ferry`.

## Over the cable

While the iPhone is plugged in (and trusts the PC), the same server syncs the
folder with **On My iPhone › Pages › Ferry** through Apple's own USB driver,
and again every few seconds while it stays plugged in. It needs Apple's free
Pages app on the iPhone and the Apple Devices app (or iTunes) on the PC; the
Ferry app doesn't need to be open, or even installed. It follows the same
rules as Wi-Fi and shares the record of the last sync with it; only one of the
two runs at a time.

```
python pc/ferry.py --once       # sync once over the cable and exit
python pc/ferry.py --no-cable   # Wi-Fi only
```

## On the iPhone

Open the app. The first time, it asks to pair: the PC shows a 6-digit code in
a notification, which you type into the app. The synced files appear in the
Files app under **On My iPhone › Ferry**.

## How syncing works

- **Sync rules:** the two folders are kept the same. New files are copied
  across, and moves, renames and deletes are repeated on the other side. A file
  changed on one side replaces the other; a file changed on both sides is kept
  twice, with the iPhone's copy renamed `name (iPhone).ext` until you choose
  one in the app. If one side was edited and the other deleted, the edit wins.
- **Nothing is lost by accident:** deleted and replaced files are kept for 30
  days in the hidden `.ferry` folder, which holds all the sync's own files. If
  the iPhone's folder is suddenly completely empty (say, Ferry can't read it),
  its deletions aren't passed on.
- **Tidy root:** files never sit loose in the folder's root. Anything that lands
  there, on either side, is moved into **Photos & Videos**, **Documents**,
  **Apps** or **Other** (`ferry.py --keep-root` turns this off).
- **Progress and pausing:** every file shows in the app, synced or not, with a
  progress bar per file, per folder and for the whole sync. Files and folders
  can be paused and resume where they stopped.
- **When it syncs:** when you open the app or tap **Sync now**, and now and then
  in the background. For a sync whenever you get home, make a Shortcuts
  automation (Wi-Fi › your network) that opens `ferry://sync`.
- Traffic is plain HTTP on the local network, so use it on networks you trust.

## Development

```
python -m unittest discover -s pc/tests   # PC tests
cd ios && bash build.sh                   # unsigned build/Ferry.ipa (Linux, WSL or macOS)
```

`ios/build.sh` uses [xtool](https://github.com/xtool-org/xtool); install the
`.ipa` with SideStore.
