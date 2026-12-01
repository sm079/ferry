# pc-iphone-transfer

Move files between a Windows PC and an iPhone over a USB cable. Nothing to
install on the phone, no accounts, and no internet. Python standard library only.

Three ways to use it:

- **Wi-Fi sync with the iPhone app** (`wifi_sync.py` + `ios/`): the PC Transfer
  app syncs a folder with the PC over your home Wi-Fi. See below.
- **Automatic cable sync** (`autostart.py`): plug in the phone and a folder
  syncs both ways. See below.
- **Browser transfer** (`transfer.py`): a page you open in Safari, over the
  iPhone's USB Personal Hotspot (needs mobile data on to enable) or Wi-Fi.

## Sync over Wi-Fi with the PC Transfer app

The iPhone app in `ios/` keeps its own **PC Transfer** folder (also shown in
the Files app under **On My iPhone › PC Transfer**) identical to a folder on
the PC whenever both are on the same Wi-Fi.

It is completely separate from the cable sync below: its own PC folder,
login item and log. On the PC:

```
python wifi_sync.py "D:\PC Transfer" --install   # serve that folder now and at every login
python wifi_sync.py --uninstall                  # stop it and remove it from login
python wifi_sync.py "D:\PC Transfer"             # or run it in this window
```

The Wi-Fi network must be set to **Private** in Windows, and Python allowed
through the firewall on private networks. Bonjour (installed with Apple's
software) lets the app find the PC by itself; otherwise type the PC's address
into the app's Settings.

On the iPhone, open the app. The first time, it asks to pair: the PC shows a
6-digit code in a notification, which you type into the app.

- **Sync rules:** the two folders are kept the same. New files are copied
  across, and moves, renames and deletes are repeated on the other side. A file
  changed on one side replaces the other; a file changed on both sides is kept
  twice, with the iPhone's copy renamed `name (iPhone).ext` until you choose
  one in the app. If one side was edited and the other deleted, the edit wins.
- **Nothing is lost by accident:** deleted and replaced files are kept for 30
  days (in the hidden `.pctransfer` folder, which holds all the sync's own files), and a side that is suddenly completely
  empty passes on no deletions.
- **Tidy root:** files never sit loose in the folder's root. Anything that lands
  there, on either side, is moved into **Photos & Videos**, **Documents**,
  **Apps** or **Other** (`wifi_sync.py --keep-root` turns this off).
- **Progress and pausing:** every file shows in the app, synced or not, with a
  progress bar per file and for the whole sync. Files can be paused one at a
  time or all at once, and resume where they stopped.
- **When it syncs:** when you open the app, pull down on the list or tap
  **Sync now**, and now and then in the background. For a sync whenever you
  get home, make a Shortcuts automation (Wi-Fi › your network) that opens
  `pctransfer://sync`.
- **Building the app:** `ios/build.sh` builds an unsigned `.ipa` with
  [xtool](https://github.com/xtool-org/xtool); install it with SideStore.
- Traffic is plain HTTP on the local network, so use it on networks you trust.

## Sync automatically over the cable (no hotspot needed)

`autostart.py` talks to the iPhone directly over USB through Apple's own
driver, the same way the Apple Devices app does. It needs no hotspot, mobile
data, Wi-Fi or internet.

```
python autostart.py --install            # run now and at every login
```

Whenever the iPhone is plugged in (and has trusted this PC), the PC folder
`share/` is synced both ways with **On My iPhone > <app> > PC Transfer** in
the Files app, and a Windows notification says what moved. While the phone
stays plugged in, it re-syncs every few seconds.

- **Which app:** iOS only lets the PC write into an app's own folder, so the
  sync folder lives inside an app that exposes its files in Files. Apple's free
  Pages, Numbers or Keynote are used if installed, otherwise a file-manager app
  like ZArchiver. `python autostart.py --list-apps` shows the options, and
  `--app <ID>` picks one.
- **Sync rules:** new files are copied to the other side; if a file changed on
  both, the newer one wins. Nothing is ever deleted: a file you delete on one
  side stays deleted there and isn't copied back.
- `python autostart.py --once` syncs once and exits.
- `python autostart.py --uninstall` stops the watcher and removes it from startup.
- Activity is logged to `autostart.log`.

The first time, unlock the iPhone and tap **Trust** when you plug it in (or
open the Apple Devices app once) so the PC is paired.

## Browser transfer (`transfer.py`)

### How it works

With the iPhone plugged in and **Personal Hotspot** turned on, iOS creates a
private network link over the cable (the phone is `172.20.10.1`). The script
serves a small web page on that link only. In Safari you can download files
from the PC or upload files to it.

### Requirements

- Python 3.8+
- Apple's iPhone USB driver, which comes with the **Apple Devices** app or iTunes
- Personal Hotspot available on the iPhone (some carriers or SIM-less phones hide it)

### Usage

1. Plug in the iPhone, unlock it and tap **Trust** if asked.
2. On the iPhone: **Settings > Personal Hotspot > Allow Others to Join**.
3. On the PC:

   ```
   python transfer.py            # shares ./share (created if missing)
   python transfer.py D:\Movies  # or any folder
   ```

4. In Safari on the iPhone, open the address it prints (e.g. `http://172.20.10.2:8000`).

- **PC to iPhone:** tap a file. It saves to **Files > Downloads**.
- **iPhone to PC:** tap **Choose files**. Uploads land in the shared folder.
  Existing files are never overwritten; duplicates get a ` (1)` suffix.

Allow Python through Windows Firewall on **private** networks if Windows asks.

### Options

| Flag | Default | Purpose |
| --- | --- | --- |
| `--port` | `8000` | Port to listen on |
| `--host` | iPhone USB link | Listen on a different address, e.g. `0.0.0.0` to use Wi-Fi instead |

By default the server binds only to the iPhone USB link, so the folder isn't
exposed on Wi-Fi or other networks.
