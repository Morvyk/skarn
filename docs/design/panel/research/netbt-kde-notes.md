# NETBT: raw reading notes on KDE Plasma (bluedevil, plasma-nm, bluez-qt, networkmanager-qt)

Status: research notes behind `docs/design/panel/05-network-bluetooth.md`.
Everything below is a paraphrase of observed behaviour and D-Bus protocol in our
own words. KDE code is GPL/LGPL and Skarn is MIT, so **nothing here is copied
code or copied UI strings**; short D-Bus interface and property names are used
as identifiers only. Sources were shallow clones (depth 1, default branch,
October 2026) kept in the scratchpad and deleted afterwards. Paths are relative
to each repository root so implementers can re-check.

---------------------------------------------------------------------------
## Part A. Bluetooth (bluedevil + bluez-qt)
---------------------------------------------------------------------------

### A.0 Files read
- `bluedevil/src/applet/{main.qml, qml/FullRepresentation.qml, qml/Toolbar.qml, qml/DeviceItem.qml}`
- `bluedevil/src/applet/{devicesproxymodel.cpp, devicesstateproxymodel.cpp}`
- `bluedevil/src/wizard/{bluewizard.cpp, wizardagent.cpp, pages/discover.cpp, pages/pairing.cpp, pages/connect.cpp}`
- `bluedevil/src/kded/{bluedevildaemon.cpp, bluezagent.cpp, devicemonitor.cpp, helpers/requestconfirmation.cpp, helpers/requestpin.cpp}`
- `bluedevil/src/components/ForgetDeviceDialog.qml`, `bluedevil/src/kcm/ui/General.qml`
- `bluez-qt/src/{manager_p.cpp, manager.cpp, agent.cpp, agentadaptor.cpp, device.cpp, utils.cpp, adapter.cpp, pendingcall.cpp, rfkill.cpp}`

### A.1 Key finding: KDE's popup does NOT show discovered devices
The Plasma Bluetooth applet lists only devices that are **paired or connected**
(`DevicesProxyModel::filterAcceptsRow`: `Paired || Connected`; blocked ones are
hidden in the applet). Discovery lives only in the **pairing wizard** (the
"Pair device" action launches a separate process, `bluedevil-wizard`;
`wizard/pages/discover.cpp`). The user's requirement ("live view of available
devices while the popup is open") is therefore a deliberate extension of KDE.
We reuse the wizard's *rules* for the "Available" section (named first, then by
RSSI, unnamed hidden/shown by toggle) and the applet's rules for the "Paired"
section.

### A.2 Applet list (paired section)
- Model chain: `BluezQt::DevicesModel` (all devices of all adapters, built from
  ObjectManager) -> `DevicesStateProxyModel` (adds Connecting / Disconnecting /
  ConnectionFailed roles by tracking pending D-Bus calls per device) ->
  `DevicesProxyModel` (filter + sort + section).
- Filter: keep `Paired || Connected`; drop `Blocked`.
- Section: Blocked -> "Blocked"; Connected -> "Connected"; otherwise the section
  KDE calls "Available" (it really means paired but not connected).
- Sort: `QSortFilterProxyModel` with `sort(0, Qt::DescendingOrder)` and
  `lessThan`: (1) blocked is "less" so it ends last; (2) not-connected is "less"
  than connected so connected is first; (3) otherwise `localeAwareCompare(name_l,
  name_r) > 0` is "less", which after the descending inversion is
  **ascending, locale-aware alphabetical by alias**. Observable behaviour:
  connected first, then alphabetical by alias.
- Duplicate address (same device through two adapters): title gets suffix
  " - hciN".
- Row (expandable list item): icon from the `Icon` role; title = alias;
  subtitle = parts joined with " · ": Connecting / Disconnecting (short-circuit,
  nothing else), "Connection failed" when the last call errored, "NN% Battery"
  when a Battery1 object exists, then a type label (headset, headphones, audio
  device, keyboard, mouse, joypad, drawing tablet, phone, camera, printer) or, for
  other types, a list of profiles inferred from UUIDs (file transfer, send file,
  input (HID), audio (A2DP source), network (NAP)), fallback "Other device".
- Default action button toggles Connect/Disconnect; ignored while a call is in
  flight. Expanded view: details grid (remote name only if the alias differs,
  address, paired, trusted, adapter name + hciN), right-click copies a value.
  Contextual actions: browse files (OBEX FTP UUID), send file (OBEX push UUID),
  **Forget**.
- Forget: confirmation dialog; accept -> `Adapter1.RemoveDevice(devicePath)`.
  The dialog auto-closes if the device vanishes or the adapter powers off.
- Failure tracking: a set of in-flight Connect/Disconnect calls per device;
  on completion `connectionFailed = error present && error != AlreadyConnected`;
  cleared when a new call starts or when the device turns Connected. A failed
  connect raises a notification "Could not connect to device X": error
  `org.bluez.Error.Failed` with message "Host is down" -> device unreachable,
  other `Failed` -> connection failed, `NotReady` -> device not ready.
- Tooltip: title "Bluetooth"; subtitle: blocked -> disabled (hint: middle-click
  enables); no adapters -> "No adapters available"; not operational -> offline;
  none connected -> "No connected devices"; one -> "<name> connected" plus
  battery; several -> count plus a bullet per device with battery; trailing hint
  "middle-click to disable". Middle-click toggles Bluetooth.
- Icon: connected devices -> "activated" glyph; not operational -> "inactive"
  glyph; else plain. Optional numeric badge of connected devices. Busy indicator
  while any connect/disconnect is pending.
- Header: on/off switch (initial focus when the popup opens; hidden if there are
  no adapters), "pair device" tool button, a menu (badge toggle), "configure".
- Placeholder states: rfkill state Unknown (no adapter) -> "No Bluetooth adapters
  available" (no action); not operational -> "Bluetooth is disabled" with an
  Enable action; operational and zero devices -> "No devices paired" with a Pair
  action.
- Keyboard: Down from the switch goes into the list; Up from the first row goes
  back to the switch.
- "Bluetooth operational" (`Manager::isBluetoothOperational`) =
  `!rfkillBlocked && bluezRunning && objectsLoaded && usableAdapter != null`;
  usable adapter = first adapter with `Powered == true`.
- On/off: rfkill block/unblock (via /dev/rfkill) **and** `Adapter1.Powered = b`
  for every adapter.

### A.3 Discovery (wizard) and throttling
- Wizard page entry: `usableAdapter.startDiscovery()` (`Adapter1.StartDiscovery`);
  stopped when the user picks a device (`stopDiscovery` if `Discovering`);
  restarted if the usable adapter changes. No `SetDiscoveryFilter` is used.
- kded `startDiscovering(timeout_ms)` has an optional single-shot timer that calls
  stop (0 = forever): KDE's rule is "explicit start, explicit stop, optional
  safety timer". There is no scan throttling beyond BlueZ itself.
- Wizard filter: not paired; adapter Powered AND Pairable (else a warning bar with
  a "fix it" button that unblocks rfkill and sets Powered+Pairable); search string
  contained in the display name (case-insensitive); **unnamed devices (RemoteName
  empty) hidden** unless the "show unnamed devices" checkbox is on.
- Wizard sort (descending view order): devices whose display name is **not** just
  the address (the address with `:` replaced by `-`, which is BlueZ's Alias
  fallback) rank above ones whose display name equals the address; ties by RSSI,
  strongest first (`Device1.RSSI`, int16 dBm, absent when out of range).
  This is exactly the user's request: **named on top, MAC-only below**.

### A.4 Pairing flow (wizard + agent)
The wizard registers its own agent at `/agent`. On selecting a device:
1. PIN choice: random up to 6 digits, or lookup in a bundled pin-code database
   (by device type / OUI / name; legacy keyboards and audio get fixed PINs;
   the value "NULL" means skip pairing and only connect); the user can type a
   manual PIN (digits, 1..16).
2. Stop discovery. `Device1.Pair()` runs (may take tens of seconds). Agent
   callbacks during it:
   - `RequestPinCode(device)`: reply with the wizard's PIN; shown to the user
     ("enter this PIN on the device; on a keyboard press Enter").
   - `DisplayPinCode(device, pin)`: show it.
   - `RequestPasskey(device)`: reply uint32 parsed from the same PIN string.
   - `DisplayPasskey(device, passkey, entered)`: show passkey (and typed count).
   - `RequestConfirmation(device, passkey)`: show the 6-digit zero-padded passkey,
     buttons "Matches" / "Does not match"; accept -> method return; reject ->
     `org.bluez.Error.Rejected`. A Cancel button calls `Device1.CancelPairing()`.
3. Connect page: `Device1.Trusted = true`, then `Device1.Connect()`; success
   waits 500 ms then closes; failure shows a Fail page.
Capability: bluez-qt's default is `DisplayYesNo`; the base class rejects ("cancel"
-> `org.bluez.Error.Canceled`) every request it does not override. Registration
sequence: `AgentManager1.RegisterAgent(path, capability)` and, for the long-lived
agent, `RequestDefaultAgent(path)`, whenever BlueZ becomes operational (service
watcher re-registers after bluetoothd restarts); `UnregisterAgent` on shutdown.
Passkey text: always 6 digits, zero padded.

### A.5 Always-on kded agent (remote-initiated pairing)
`kded/bluezagent.cpp` at `/modules/bluedevil/Agent`, default agent:
- `RequestConfirmation`: persistent notification "Verify PIN for device X /
  X is asking if the PIN is correct: NNNNNN" with buttons PIN correct / PIN
  incorrect; dismissing it or `Cancel()` = incorrect.
- `RequestPinCode` / `RequestPasskey`: persistent notification with an "Introduce
  PIN" button which opens a small dialog; validators: passkey `[0-9]{1,6}`,
  pincode `[A-Za-z0-9]{1,16}`; OK disabled while empty; cancel = reject.
- `RequestAuthorization` / `AuthorizeService`: dialog Accept / Accept and trust /
  Reject; accept-and-trust sets `Trusted=true`.
- `Release()` / `Cancel()` cancel all open prompts.
- DeviceMonitor: restores the saved powered state per adapter at login/resume,
  reconnects devices that were connected at shutdown, works around missing
  power events after resume.

### A.6 BlueZ D-Bus sequence summary
| Step | Call |
|---|---|
| Is bluez present | `org.freedesktop.DBus.NameHasOwner("org.bluez")`; watch `NameOwnerChanged` |
| Enumerate | `GetManagedObjects()` on `/`; `InterfacesAdded/Removed`; `PropertiesChanged` per path |
| Interfaces | `org.bluez.Adapter1`, `Device1`, `Battery1`, `AgentManager1`, `ProfileManager1`, `MediaPlayer1`, `Input1` |
| Adapter props | Address, Name, Alias, Powered, Discoverable(+Timeout), Pairable(+Timeout), Discovering, UUIDs |
| Device props | Address, Name (remote), Alias, Class, Appearance, Icon, Paired, Trusted, Blocked, Connected, UUIDs, RSSI, Adapter, Modalias |
| Battery | `Battery1.Percentage` (byte) on the device's path |
| Power | `Properties.Set(Adapter1,"Powered")` (+ rfkill for "blocked") |
| Discovery | `Adapter1.StartDiscovery()` / `StopDiscovery()`, optional `SetDiscoveryFilter` |
| Pair / forget | `Device1.Pair()`, `CancelPairing()`, `Adapter1.RemoveDevice(path)` |
| Connect | `Device1.Connect()` / `Disconnect()`; errors `org.bluez.Error.{Failed,NotReady,AlreadyConnected,InProgress,AuthenticationFailed,...}` |
| Trust | `Properties.Set(Device1,"Trusted",true)` |
| Agent | `AgentManager1.RegisterAgent(o,cap)`, `RequestDefaultAgent(o)`, `UnregisterAgent(o)`; we export `org.bluez.Agent1` |

Device type derivation (`bluez-qt/src/utils.cpp`): Class-of-Device major class
(bits 8..12): 1 computer, 2 phone (minor 4 modem), 3 network, 4 audio/video
(minor 1/2 headset, 6 headphones, otherwise generic A/V), 5 peripheral (bits 6-7:
1 keyboard; 2 pointing, minor 5 tablet else mouse; 0 with minor 1/2 joypad),
6 imaging (bit 7 printer, bit 5 camera), 7 wearable, 8 toy, 9 health. When
Class==0 the GAP `Appearance` category (`value >> 6`) is used instead.
BlueZ also supplies an `Icon` string; KDE overrides it for headset/headphones.

---------------------------------------------------------------------------
