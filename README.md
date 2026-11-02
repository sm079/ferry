# pc-iphone-transfer

Move files between a Windows PC and an iPhone over a USB cable. Nothing to
install on the phone, no accounts, and no internet. Python standard library only.

Two ways to use it:

- **Automatic cable sync** (`autostart.py`): plug in the phone and a folder
  syncs both ways. See below.
- **Browser transfer** (`transfer.py`): a page you open in Safari, over the
  iPhone's USB Personal Hotspot (needs mobile data on to enable) or Wi-Fi.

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
