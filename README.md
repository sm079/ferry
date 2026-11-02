# pc-iphone-transfer

Move files between a Windows PC and an iPhone over a USB cable. Nothing to
install on the phone, no accounts, and no internet. It's a single Python
script that uses only the standard library.

## How it works

With the iPhone plugged in and **Personal Hotspot** turned on, iOS creates a
private network link over the cable (the phone is `172.20.10.1`). The script
serves a small web page on that link only. In Safari you can download files
from the PC or upload files to it.

## Requirements

- Python 3.8+
- Apple's iPhone USB driver, which comes with the **Apple Devices** app or iTunes
- Personal Hotspot available on the iPhone (some carriers or SIM-less phones hide it)

## Usage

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

## Start automatically when the iPhone connects

```
python autostart.py --install            # or: --install D:\Shared --port 8000
```

This starts a background watcher now and at every login (via a shortcut in
the Startup folder; no admin rights needed). Whenever the iPhone's USB
hotspot link appears, it starts the server and shows a Windows notification
with the address to open in Safari. Unplugging stops the server.

- Activity is logged to `autostart.log` next to the script.
- `python autostart.py --uninstall` removes it from startup.
- `python autostart.py` runs the watcher in the current window, for debugging.

## Options

| Flag | Default | Purpose |
| --- | --- | --- |
| `--port` | `8000` | Port to listen on |
| `--host` | iPhone USB link | Listen on a different address, e.g. `0.0.0.0` to use Wi-Fi instead |

By default the server binds only to the iPhone USB link, so the folder isn't
exposed on Wi-Fi or other networks.
