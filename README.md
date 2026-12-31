# Fongle Ur Frame

Makes a Wi-Fi adapter with the RTL8832CU chip work like Valve's Steam Frame Wireless Adapter.

It puts Valve's own driver on the adapter, then runs a tiny Windows service that:

1. Tries the Frame every 30 seconds until it connects.
2. Sets the connection to Private and turns on the driver's VR mode.
3. Does nothing at all while you play.
4. Turns VR mode off when the Frame disconnects, and goes back to step 1.

There's no window, tray icon or settings screen.

> [!WARNING]
> This is unofficial and not made or supported by Valve, Realtek or MSI. Valve's driver was made for Valve's
> adapter, so use it at your own risk.
>
> This is an early version that has only been tested on one PC.

## Tested adapters

| Adapter | USB ID |
|---|---|
| MSI AXE5400 | `0DB0:991D` |

Tested with driver version 5.33.1028.2026.

## Set up

You need 64-bit Windows 11 and a Steam Frame.

1. Install the **adapter's own driver** from its manufacturer. It may include transmit power settings for your adapter, and
   uninstalling goes back to it.
2. In your Steam library, install the tool **Steam Frame Wireless Adapter Driver**.
3. On the Frame, turn on its hotspot in the Remote Play settings (Connection Management: Custom).
4. Download `fongle-ur-frame.exe` from [Releases](https://github.com/Minty245/Fongle-Ur-Frame/releases), open it, and type the hotspot name and password from the Frame.

Open it again to change the hotspot name or password.

**The adapter's LED stays off** with Valve's driver. That's normal, and doesn't mean it stopped working.

You can move the adapter to another USB port. If the log then says that Valve's driver isn't on it, run setup again.

### If you also have Valve's adapter

Both can stay plugged in. If setup finds Valve's adapter, it asks whether to use both.

- **No:** Steam keeps using Valve's adapter as usual. While Steam does, this program waits instead of looking for the Frame.
- **Yes:** each time the Frame wakes up, both adapters connect for a moment, and the one with the stronger signal stays.
  This is useful with the adapters in different rooms. Turn Valve's adapter off in Steam's settings, or the two will
  fight over it.

It doesn't switch adapters while you play, because checking the other one would cause hitches. If the connection drops, it
compares them again. Two adapters at the same time don't help, since they share the hotspot's channel.

### For the smoothest connection

- **Connect the Frame to your home Wi-Fi on 5 GHz.** Its hotspot then uses 6 GHz. While the Frame isn't connected to
  any Wi-Fi, it seems to keep searching for networks, which causes short hitches.
- **Use a fixed bandwidth of 200 to 250** in SteamVR.

## Something isn't working

Look in `C:\Program Files\Fongle Ur Frame\log.txt`. It says when it connected and whether VR mode turned on.

If anything goes wrong, **unplug the adapter**. The service does nothing without it.

If the PC or the service crashes within 30 seconds of turning VR mode on, VR mode stays off after that, so it can't keep
crashing. Run setup again to retry.

## Uninstall

Plug the adapter in, open a terminal as administrator in the folder with the program, and run:

```
.\fongle-ur-frame.exe uninstall
```

This removes the service and the saved hotspot, and puts back the adapter's original driver, name and settings. Valve's driver stays in
Windows' driver list, in case you also use Valve's adapter.

## Untested adapters

Other adapters with the RTL8832CU chip may work. Find the USB ID in Device Manager under Details > Hardware Ids, then run:

```
.\fongle-ur-frame.exe --adapter 0BDA:C832
```

If it works, open an issue with the name and USB ID so it can be added to the list.

## What it changes

- The adapter's driver, and five of its settings to match Valve's adapter: 2.4 GHz off, 5 GHz on, USB mode Auto,
  roaming Low, and no powering down. The original values are saved for uninstalling.
- The adapter's name, which becomes "Fongle Ur Frame (RTL8832CU)".
- A saved Wi-Fi network that Windows doesn't connect to by itself. Windows encrypts the password, and this program doesn't
  keep it.
- A service called `FongleUrFrame`, with its program in `C:\Program Files\Fongle Ur Frame`.
- Valve's DLL lets normal programs send commands to Wi-Fi drivers. Steam does the same with Valve's adapter, and
  uninstalling doesn't undo it.

It never writes to the adapter's firmware or permanent memory. No Valve or Realtek files are included here.

## Check your download

GitHub builds every release from the code here. With the [GitHub CLI](https://cli.github.com), you can check that your
file is one of them:

```
gh attestation verify fongle-ur-frame.exe --repo Minty245/Fongle-Ur-Frame
```

## Build

Install [Rust](https://rustup.rs), then run `cargo build --release`.
