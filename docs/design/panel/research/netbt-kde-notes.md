# NETBT: raw reading notes on KDE Plasma (bluedevil, plasma-nm, bluez-qt, networkmanager-qt)

Status: research notes behind `docs/design/panel/05-network-bluetooth.md`.
Everything below is a paraphrase of observed behaviour and D-Bus protocol in our
own words. KDE code is GPL/LGPL and Skarn is GPL-3.0-or-later, so **nothing here is copied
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

---------------------------------------------------------------------------
## Part B. NetworkManager (plasma-nm + networkmanager-qt)
---------------------------------------------------------------------------

### B.0 Files read
- `plasma-nm/applet/{main.qml, PopupDialog.qml, ConnectionListPage.qml, ConnectionItem.qml, Toolbar.qml, PasswordField.qml, DetailsText.qml}`
- `plasma-nm/libs/models/{networkmodel.cpp, networkmodelitem.cpp, appletproxymodel.cpp, networkitemslist.cpp}`
- `plasma-nm/libs/{handler.cpp, availabledevices.cpp, enabledconnections.cpp, networkstatus.cpp, connectionicon.cpp}`
- `plasma-nm/libs/editor/{connectiondetails.cpp, uiutils.cpp}`
- `plasma-nm/kded/{secretagent.cpp, passworddialog.cpp, notification.cpp}`
- `networkmanager-qt/src/{wirelessnetwork.cpp, wirelessdevice.cpp, utils.cpp (findBestWirelessSecurity, securityIsValid, securityTypeFromConnectionSetting), secretagent.{h,cpp}, settings/connectionsettings.cpp}`
- D-Bus truth: `/usr/share/dbus-1/interfaces/org.freedesktop.NetworkManager*.xml` (NetworkManager 1.58.1 on this machine) and a read-only `busctl --system tree/introspect org.freedesktop.NetworkManager`.

### B.1 How KDE enumerates (a): one flat model, built from three sources
`NetworkModel` (a flat `QAbstractListModel` of `NetworkModelItem`s) is fed by
1. **saved connections**: `Settings.ListConnections` -> one item per profile
   (`addConnection`): name = `connection.id`, uuid, type, timestamp (the profile's
   `connection.timestamp`, "last used"), for Wi-Fi also SSID, mode and the security
   type derived from the profile's `802-11-wireless-security` (`securityTypeFromConnectionSetting`).
   Items for profiles with an empty id or uuid are skipped.
2. **devices**: every device from `GetAllDevices`/`Devices` that is `Managed` and not
   loopback. For each device: its `AvailableConnections` (profiles that could be
   activated on it right now) tie the profile item to the device (`addAvailableConnection`:
   sets device path/name/state, and for Wi-Fi the signal and the AP's path); a profile
   that is available on two devices is **duplicated** per device (`checkAndCreateDuplicate`).
   For Wi-Fi devices every `WirelessNetwork` (see B.2) is added too (`addWirelessNetwork`):
   when it matches an existing profile item (same SSID, and the profile's BSSID /
   restricted MAC, if any, match) the profile item is updated (signal, AP path, security
   from the AP) otherwise a new item with no profile is created: an **available access
   point** (unknown network).
3. **active connections**: `Manager.ActiveConnections` -> sets the item's connection
   state (`Activating`, `Activated`, `Deactivating`, `Deactivated`) and the active
   connection path, by matching uuid and device. Statistics (RxBytes/TxBytes) only while
   a row is expanded: `Device.Statistics.RefreshRateMs` is set to 2000 ms for the
   connected row's device and back to 0 when collapsed.
Live updates: signals `ActiveConnection.StateChanged`, `Settings.NewConnection` /
`ConnectionRemoved`, `Settings.Connection.Updated`, `Manager.DeviceAdded/Removed`,
`Device.StateChanged`, `Device.AvailableConnections` changes, `Device.Wireless
AccessPointAdded/Removed`, `AccessPoint.Strength` changes, IP config changes.
**ItemType** (`NetworkModelItem::itemType`): *AvailableConnection* when the item has a
device path (or is a virtual type) and a profile; *AvailableAccessPoint* when it has
a device but no profile and is Wi-Fi; *UnavailableConnection* otherwise (a saved
profile whose network is not in range / device missing).

### B.2 Wi-Fi grouping (networkmanager-qt)
`WirelessDevice` keeps one `AccessPoint` per `AccessPoints` entry and groups them in
`WirelessNetwork` objects **by SSID** (`accessPointAdded`: an AP with an empty SSID (a
hidden network) is not given a network, so **hidden APs never show in KDE's list**). A
`WirelessNetwork`'s signal strength and "reference AP" are chosen by
`updateStrength`: the **active AP** if it has this SSID, else the AP with the highest
`Strength` (ties go to the later one). A network disappears when its last AP is
removed. `Strength` is NM's 0..100 percentage (a `y`).

### B.3 Sorting and grouping the list (b), exact rules
Filter (`AppletProxyModel::filterAcceptsRow`): hide "slave" items (bridge/bond ports)
unless a search is active; hide connection types the applet does not support;
keep only AvailableConnection / AvailableAccessPoint (so **saved networks that are not
in range are hidden** from the applet; they only show in the KCM); a search box filters
case-insensitively on the unique name (SSID, with " (device)" appended when the same
name occurs twice).
Sort (`lessThan`, with `sort(0, Descending)`, so what is written as "left less" ends
below): evaluated in this order, each step decides only when the values differ:
1. available (not "unavailable") items above unavailable;
2. **activated** above not activated;
3. then by the connection state number (Unknown 0, Activating 1, Activated 2,
   Deactivating 3, Deactivated 4): a **higher number ranks lower**, so an activating row
   sits above a deactivating one and both above an idle (Deactivated) one: **connecting
   rows sit directly under the connected one(s), above idle ones**;
4. **items with a saved profile (non-empty UUID) above items without one**
   ("known before unknown");
5. by connection *type* rank (`SortedConnectionType` in `libs/editor/uiutils.h`: Wired,
   Wireless, Gsm, Cdma, Pppoe, Adsl, Infiniband, OLPCMesh, Bluetooth, Wireguard, Vpn,
   Vlan, Bridge, Bond, Team, Unknown), the lower rank first, so Ethernet profiles are
   above Wi-Fi ones within the same state/known group;
6. **most recently used first** (the profile's timestamp; unknown networks have none);
7. **stronger signal first**;
8. name, locale-aware, ascending.
Section header per row (`sectionType`): state Deactivated and available -> "Available";
state Activating/Activated/Deactivating -> "Connected"; unavailable -> "Previously
Used, Unavailable" (never shown in the applet because of the filter). So the popup
reads: a **Connected** group (the active connection and ones still connecting), then
one **Available** group: known networks (most recently used first), then unknown ones
by signal. Wired profiles are rows in the same list (type rank puts them first).
Icons: signal bucket from the percentage: 0 -> none, <20 -> 20, <40 -> 40, <60 -> 60,
<80 -> 80, else 100; a lock overlay for secured ones (the icon name comes from the
security type); connecting rows show a busy indicator.

### B.4 Scans (c): when and how often
- `Handler::requestScan` -> `Device.Wireless.RequestScan({})` for every Wi-Fi device
  whose state is not Unavailable. **Rate limit 10 s per device** (`NM_REQUESTSCAN_LIMIT_RATE`):
  if the device's `LastScan` or the last request is younger than 10 s, no request is sent
  and a retry timer is armed for the remaining time (+1 ms). A failed `RequestScan`
  retries after 2 s. "Scanning" is true from the request until `LastScan` changes
  (shown as a busy indicator next to the Wi-Fi switch for at least one "human moment").
- The applet requests a scan **when the popup expands** and then every **10.2 s while
  it stays expanded** (a repeating timer, only if airplane mode is off and no row is
  in "delayed updates" mode). Collapsing the popup stops the timer and **destroys the
  whole model** (no D-Bus signals followed while closed). A hotspot AP created by the
  applet itself is not listed as an available network.
- **Delayed model updates**: while a row is expanded (details or the password field),
  inserts/removes/updates of the model are queued and flushed on collapse so the list
  does not jump under the pointer; the scan timer also pauses.

### B.5 Connecting (d) and saved connections (e)
Row action `changeState` (paraphrased decision tree; "predictable password" =
no profile + Wi-Fi + security in {WEP, WPA-PSK, WPA2-PSK, SAE}):
- Disconnect: for the active connection's device, `Device.Disconnect()` (VPNs:
  `DeactivateConnection(activePath)`).
- Known network (has a profile): `Manager.ActivateConnection(profilePath, devicePath,
  specificObject = AP path)`. On failure a notification "Failed to activate X" with
  the D-Bus error text.
- Unknown network with a predictable password: the row **expands in place into a password
  field**, which is validated (WEP: 5 or 13 ASCII chars or 10 or 26 hex digits; else
  **8..64 characters**) and Enter/Connect calls
  `Manager.AddAndActivateConnection(settings, devicePath, apPath)`.
- Unknown open network or EAP: for open ones `AddAndActivateConnection` is called at
  once with no password; EAP types (WpaEap, Wpa2Eap, Wpa3SuiteB192, Dynamic WEP, LEAP)
  open KDE's full connection editor dialog (modal) and add the result.
**The settings dictionary** for a new Wi-Fi profile (`addAndActivateConnectionInternal`):
`connection`: `id` = SSID, `uuid` = new random UUID, `type` = `802-11-wireless`,
`autoconnect` = true (explicitly), `permissions` = default (set by
`setConnectionDefaultPermissions`: current user only, unless the "system connections by
default" option is on or there is no keychain); `802-11-wireless`: `ssid` (bytes, raw
SSID of the AP), `mode` = `infrastructure` (`adhoc` only for an ad-hoc AP), and
`security` = `802-11-wireless-security` when the network is secured;
`802-11-wireless-security`: `key-mgmt` chosen from the **best security type**:
- `none` -> no security section; WEP -> `key-mgmt=none` plus `wep-key0=<password>`
  (key type guessed by NM); **OWE** -> `key-mgmt=owe`; **SAE** -> `key-mgmt=sae` plus
  `psk=<password>`; WPA/WPA2 PSK -> `key-mgmt=wpa-psk` plus `psk=<password>`; ad-hoc
  -> `wpa-none`.
- IPv4/IPv6 sections are left out: NM fills in `auto` from the device and AP
  (`AddAndActivateConnection` completes missing settings from the device and the
  specific object).
`findBestWirelessSecurity` order (first one valid for this AP **and** this device's
capabilities wins): WPA3-Suite-B-192, SAE, WPA2-EAP, WPA2-PSK, WPA-EAP, WPA-PSK, static
WEP, dynamic WEP, LEAP, OWE, none. Validity looks at the AP's `Flags` (bit 0x1 =
Privacy), `WpaFlags` and `RsnFlags` (bits: pair WEP40 0x1, WEP104 0x2, TKIP 0x4, CCMP
0x8, group ... 0x10-0x80, **key-mgmt PSK 0x100, 802.1X 0x200, SAE 0x400, OWE 0x800,
OWE-TM 0x1000, EAP-Suite-B-192 0x2000**) and the device's `WirelessCapabilities`
(CIPHER_WEP40/104/TKIP/CCMP 0x1-0x8, WPA 0x10, RSN 0x20, AP 0x40, ADHOC 0x80,
FREQ_VALID 0x100, 2GHZ 0x200, 5GHZ 0x400, 6GHZ 0x800, MESH 0x1000, IBSS_RSN 0x2000). In short: RSN flags with KEY_MGMT_SAE -> SAE
(WPA3-personal); RSN with KEY_MGMT_PSK -> WPA2-PSK; WPA flags with PSK -> WPA-PSK; a
transition-mode AP advertises both PSK and SAE: SAE is preferred when the device supports RSN.
**Wrong password**: KDE does not decide it itself. NM activates; the supplicant's 4-way
handshake fails; NM moves the device to `NeedAuth` and calls the registered
**SecretAgent** `GetSecrets` for `802-11-wireless-security` with flags
`REQUEST_NEW` (0x2) | `ALLOW_INTERACTION` (0x1) (the existing secret is wrong); KDE's
agent then shows a password dialog again ("wrong password" is implied by RequestNew).
Cancelling returns `UserCanceled`, the activation fails with device state `Failed` and
reason `NoSecrets` (7) and a notification is shown. If the user's configuration
has the dialog turned off the agent returns `NoSecrets`, emits `secretsError`, and the
handler **deletes the profile** it just created (`removeConnection`) with the message
"Authentication to X failed. Wrong password?".
Handling of profiles: **Forget** is not in the popup; it is the KCM's
"Remove" = `Settings.Connection.Delete()` (plasma-nm `removeConnectionInternal` also
deletes profiles whose `connection.master` is this uuid). **Autoconnect** and its
priority are edited only in the KCM's connection editor; the popup never writes them.
New profiles from the popup have `autoconnect=true` and the default priority 0
(`autoconnect-priority` is serialised only when non-zero).

### B.6 The SecretAgent (f)
`kded/secretagent.cpp` (`NetworkManager::SecretAgent`, identifier
`org.kde.plasma.networkmanagement`, capability VpnHints) registers with
`AgentManager.RegisterWithCapabilities(identifier, caps)` on the system bus whenever
`org.freedesktop.NetworkManager` appears (service watcher) and implements, on
`/org/freedesktop/NetworkManager/SecretAgent`, `org.freedesktop.NetworkManager.SecretAgent`:
`GetSecrets(a{sa{sv}} connection, o path, s setting_name, as hints, u flags) -> a{sa{sv}}`,
`CancelGetSecrets(o, s)`, `SaveSecrets(a{sa{sv}}, o)`, `DeleteSecrets(a{sa{sv}}, o)`.
Behaviour:
- Calls are queued (**one dialog at a time**); a call with the same connection path and
  setting name as a pending one cancels the old call first ("called again").
- Flags (NM): `ALLOW_INTERACTION` 0x1, `REQUEST_NEW` 0x2, `USER_REQUESTED` 0x4
  (and 0x8 WPS-PBC active, 0x40000000 no-errors, 0x80000000 only-system). The dialog
  is shown when `REQUEST_NEW`, or (`ALLOW_INTERACTION` and secrets are needed), or
  (`ALLOW_INTERACTION` and `USER_REQUESTED`). Without interaction and without stored
  secrets: an error `NoSecrets`.
- Secrets already in the keychain (KDE: libsecret/KWallet, JSON per `{uuid};setting`)
  are returned without a dialog unless `REQUEST_NEW`. On accept the reply is the map
  `{setting_name: {psk: ...}}` (only secrets); for connections that are not system-wide
  the agent additionally "saves offline" to the keychain.
- Errors are D-Bus errors named `org.freedesktop.NetworkManager.SecretAgent.<Name>`
  with `<Name>` in {NotAuthorized, InvalidConnection, UserCanceled, AgentCanceled,
  InternalError, NoSecrets} (`networkmanager-qt/src/secretagent.cpp::sendError`): rejecting the dialog -> `UserCanceled`; `CancelGetSecrets` or NM leaving
  -> `AgentCanceled`.
- `SaveSecrets` is called when something else changed agent-owned secrets; `DeleteSecrets`
  when a profile is removed: the agent updates or removes its keychain entries and
  replies with an empty reply (late replies are allowed: they are delayed replies).
- `psk-flags`: 0 = **system-owned** (NM stores the PSK in the profile file; the agent is
  asked only on `REQUEST_NEW` or when the file has none), 1 = agent-owned (the agent
  stores it), 2 = not saved (asked every time), 4 = not required.

### B.7 Notifications and errors (g)
`kded/notification.cpp` watches every device's `StateChanged`: on `Failed` it posts one
notification whose text maps the **reason** enum (`NM_DEVICE_STATE_REASON_*`) to a
sentence: e.g. NoSecrets (7) "no secrets were provided", the AuthSupplicant* group (8-11: disconnect, config failed, failed, timeout; NM's enum has UNKNOWN 0, NONE 1)
"authorization supplicant failed / timed out", ConfigFailed (4), Dhcp* (15-17 "DHCP
failed"), Carrier (40) "the cable was disconnected", ... (about 60 mapped values; the
implementers should map the same ones in their own words). On `Activated` the open
notification of that device closes. Notifications are suppressed for the first 10 s
after the daemon starts. Handler failures (activate, add, deactivate, remove) post
"Failed to ..." with the D-Bus error's message. **Connectivity** (`Manager.Connectivity`):
"Portal" shows an info bar "You need to log in to this network" with a "Log in"
button opening `ConnectivityCheckUri`'s page; "Limited"/"None" show in the tooltip
and the icon (a question or warning overlay).
Tooltip of the tray icon: "Networks"; sub text: the list of active connections
(`"<id>: <device/state>"`) or "NetworkManager service is not running" / the status.
Placeholders in the empty list: Airplane mode on; Wi-Fi deactivated; "Looking for Wi-Fi
networks" while scanning; no matches (search); "No available connections".

### B.8 Switches and radios
- Wi-Fi: `Properties.Set(org.freedesktop.NetworkManager, WirelessEnabled, b)`; the
  hardware switch is `WirelessHardwareEnabled` (read-only): when false the Wi-Fi switch
  is disabled. Shown only if a Wi-Fi device exists (`availabledevices`).
- Airplane mode (applet-level, config key `airplaneModeEnabled`): on = remember
  the current Wi-Fi and WWAN states, turn Bluetooth adapters off (`Adapter1.Powered=
  false` for each adapter, remembering which were on), `WirelessEnabled=false`,
  `WwanEnabled=false`; off = turn Bluetooth back on (only the ones that were on) and
  restore Wi-Fi/WWAN to the remembered states. The Wi-Fi and WWAN switches are disabled
  meanwhile. Middle click on the tray icon toggles airplane mode.
- Networking itself: `Manager.Enable(b)` / `NetworkingEnabled` (not in the applet's UI).
- Hotspot (not planned for Skarn v1): an ad-hoc/AP profile with `ipv4.method=shared`,
  created with `AddAndActivateConnection2({persist: "volatile"})`.

### B.9 Details view (h)
Expanding a connected or known row shows (a two-column key/value list, right-click
copies a value, sections by type): **Ethernet**: connection speed (only when active),
MAC address; **Wi-Fi**: SSID, signal strength %, security type, connection speed (active
only), frequency with the channel, BSSID, MAC; **General**: device interface name;
**IPv4**: address, default gateway, primary and secondary nameserver; **IPv6**:
address(es), gateway, nameservers. A **Speed / Details** tab bar shows a live traffic
graph (download/upload from `Device.Statistics` sampled every 2 s) while the row is
connected. Subtitle of a row: "Last used ..." relative text for known inactive networks
("Never used" when no timestamp, "Last used N minutes ago/hours ago/yesterday/on
<date>"), the transfer rates when connected and expanded, the device state while
activating. Row actions: Connect/Disconnect default button; context actions "Share"
(Wi-Fi QR code, using `Connection.GetSecrets` for the PSK) and "Configure...". The
header: Wi-Fi switch, WWAN switch, airplane switch, Hotspot toggle, search field
(Ctrl+F focuses it). Keyboard: Down from the search field enters the list, Up from the
first row returns, Left/Right switch the Speed/Details tab, Alt+Left or Back pops a
sub page.

### B.10 NM D-Bus call table (system bus, `org.freedesktop.NetworkManager`)
| Purpose | Object / interface | Member |
|---|---|---|
| devices | `/org/freedesktop/NetworkManager` `.NetworkManager` | `GetAllDevices()`, `Devices` (ao), `DeviceAdded/Removed` |
| radios | same | props `WirelessEnabled` (rw), `WirelessHardwareEnabled`, `WwanEnabled`, `NetworkingEnabled`, `RadioFlags` |
| state | same | `State` (u), `Connectivity` (u), `PrimaryConnection`, `ActiveConnections`, `ConnectivityCheckUri`, signal `StateChanged` |
| activate known | same | `ActivateConnection(o profile, o device, o specific) -> o active` |
| add + activate | same | `AddAndActivateConnection(a{sa{sv}}, o device, o ap) -> (o, o)`; `AddAndActivateConnection2(..., a{sv} options)` with `persist` = disk/memory/volatile, `bind-activation` |
| deactivate | same / `Device` | `DeactivateConnection(o)`; `Device.Disconnect()` |
| profiles | `/org/freedesktop/NetworkManager/Settings` | `ListConnections`, `GetConnectionByUuid`, `AddConnection`, signals `NewConnection`, `ConnectionRemoved`, prop `Connections` |
| one profile | `.../Settings/N` `.Settings.Connection` | `GetSettings()`, `Update(a{sa{sv}})`, `Update2`, `Delete()`, `GetSecrets(s)`, `ClearSecrets`, signal `Updated`/`Removed`, props `Flags`, `Unsaved`, `Filename` |
| device | `.../Devices/N` `.Device` | props `Interface`, `IpInterface`, `DeviceType` (1 ethernet, 2 wifi, 14 generic ...), `State`, `StateReason` (uu), `Managed`, `Autoconnect` (rw), `ActiveConnection`, `AvailableConnections`, `Ip4Config`, `Ip6Config`, `HwAddress`, `Capabilities`; signal `StateChanged(new, old, reason)` |
| wired | `.Device.Wired` | `Speed` (u, Mbit/s), `Carrier` (b), `HwAddress` |
| wifi | `.Device.Wireless` | `RequestScan(a{sv})`, `GetAllAccessPoints()`, props `AccessPoints`, `ActiveAccessPoint`, `Bitrate` (u, kbit/s), `LastScan` (x, ms of CLOCK_BOOTTIME), `WirelessCapabilities`, `Mode`; signals `AccessPointAdded/Removed` |
| AP | `.../AccessPoint/N` `.AccessPoint` | `Ssid` (ay), `Strength` (y, 0..100), `Flags`, `WpaFlags`, `RsnFlags`, `Frequency` (MHz), `HwAddress` (BSSID), `Mode`, `MaxBitrate`, `Bandwidth`, `LastSeen` (i, CLOCK_BOOTTIME seconds; -1 never) |
| active | `.../ActiveConnection/N` `.Connection.Active` | props `Connection`, `SpecificObject`, `Id`, `Uuid`, `Type`, `Devices`, `State` (u: 0 unknown, 1 activating, 2 activated, 3 deactivating, 4 deactivated), `StateFlags`, `Ip4Config`, `Default`, signal `StateChanged(state, reason)` |
| ip | `.IP4Config` / `.IP6Config` | `AddressData` (aa{sv} address/prefix), `Gateway`, `NameserverData`, `Domains` |
| stats | `.Device.Statistics` | `RefreshRateMs` (rw), `RxBytes`, `TxBytes` |
| agent | `/org/freedesktop/NetworkManager/AgentManager` `.AgentManager` | `Register(s id)`, `RegisterWithCapabilities(s, u)`, `Unregister()` |
| we implement | `/org/freedesktop/NetworkManager/SecretAgent` | `GetSecrets`, `CancelGetSecrets`, `SaveSecrets`, `DeleteSecrets` |
State enums: device state 10 unmanaged, 20 unavailable, 30 disconnected, 40 prepare,
50 config, 60 need-auth, 70 ip-config, 80 ip-check, 90 secondaries, 100 activated,
110 deactivating, 120 failed. Connectivity: 1 none, 2 portal, 3 limited, 4 full.
Observed on this machine (read-only introspection, NM 1.58.1): `eno1` ethernet and
`wlp10s0` Wi-Fi plus a `wifi-p2p` device (`p2p-dev-wlp10s0`, ignore device types
other than ethernet and wifi); about 26 `AccessPoint` objects exist at once with
duplicates per SSID (many BSSIDs, stale entries): group by SSID and consider
`LastSeen`.

### B.11 What KDE's UI looks like (h), summary
Network applet popup (about 20 grid units wide, 20 high): header = [Wi-Fi switch]
[mobile switch] [airplane switch] [Hotspot button] [search field]; body = a list with
section headers "Connected" / "Available", rows of an expandable list item (icon with
a signal glyph and lock, SSID, subtitle, a Connect/Disconnect button on the right,
a busy spinner while activating); expanding shows tabs Speed | Details; the password
row replaces the details. Bluetooth applet popup (24 x 24 grid units): header =
[switch "Enable"][add device][menu][configure]; body = sections (Connected / Available
(= paired, not connected)), rows with the device icon, name, a subtitle ("NN% Battery
· Headset"), a Connect/Disconnect button, an expandable details area (remote name,
address, paired, trusted, adapter) and context actions (Forget). Tray tooltips, as in
A.2 and B.7.

---------------------------------------------------------------------------
## Part C. BlueZ API facts, this machine, and the mock probe
---------------------------------------------------------------------------

### C.1 BlueZ docs read (BlueZ master `doc/org.bluez.{Agent,AgentManager,Adapter,Device,Battery}.rst`)
(fetched into the scratchpad from the BlueZ repository's raw files; `/usr/share/doc/bluez`
here has only text notes, no API docs)
- `Agent1`: `Release()`, `RequestPinCode(o) -> s` (1-16 chars, alphanumeric),
  `DisplayPinCode(o, s)` (always 6 digits, zero padded), `RequestPasskey(o) -> u`
  (0..999999), `DisplayPasskey(o, u passkey, q entered)` (called repeatedly as the user
  types on the remote device), `RequestConfirmation(o, u)`, `RequestAuthorization(o)`
  (incoming just-works pairing / cable pairing), `AuthorizeService(o, s uuid)`,
  `Cancel()` (the request failed before a reply was returned). Errors allowed in
  replies: `org.bluez.Error.Rejected`, `org.bluez.Error.Canceled`.
- `AgentManager1` at `/org/bluez`: `RegisterAgent(o, s capability)` with capability in
  {"" (= KeyboardDisplay), DisplayOnly, DisplayYesNo, KeyboardOnly, NoInputNoOutput,
  KeyboardDisplay}; one agent per application (`AlreadyExists` otherwise);
  `RequestDefaultAgent(o)` (may need permission); `UnregisterAgent(o)`.
  **Without an agent registered, `Device1.Pair()` uses the default agent; if none, it
  fails.** An application's own agent is used for the actions that application triggers.
- `Adapter1`: `StartDiscovery()` (**each client gets one session per adapter; the scan is
  shared and stops when all sessions ended; BlueZ imposes an RSSI delta threshold while
  discovering unless a filter is set**), `StopDiscovery()`, `SetDiscoveryFilter(a{sv})`
  (UUIDs, RSSI int16, Pathloss, Transport auto|bredr|le, DuplicateData, Discoverable,
  Pattern, AutoConnect), `GetDiscoveryFilters()`, `RemoveDevice(o)`; properties Address,
  Name, Alias (rw), Class, Powered (rw), PowerState, Discoverable (rw),
  DiscoverableTimeout, Pairable (rw), PairableTimeout, Discovering, UUIDs.
  Setting `Powered` while rfkill-blocked fails.
- `Device1`: `Connect()` (errors NotReady, Failed, InProgress, AlreadyConnected,
  BREDR.ProfileUnavailable), `Disconnect()` (also cancels a running Connect),
  `Pair()` (errors InvalidArguments, Failed, AlreadyExists, AuthenticationCanceled,
  AuthenticationFailed, AuthenticationRejected, AuthenticationTimeout,
  ConnectionAttemptFailed), `CancelPairing()`; properties Address, AddressType, **Name
  (optional: absent when the remote name is unknown)**, **Alias (rw; "if no alias is set
  it reflects the name"; when neither exists BlueZ shows the address with dashes)**, Icon
  (optional), Class (optional), Appearance (optional), UUIDs, Paired, Bonded, Connected,
  Trusted (rw), Blocked (rw), LegacyPairing, RSSI (optional int16: only while seen),
  TxPower, ManufacturerData, ServiceData, ServicesResolved, Adapter (o).
- `Battery1` (`org.bluez.Battery1`): `Percentage` (byte, optional) on the device's own
  object path; newer BlueZ also has experimental "component battery" objects (opaque
  paths, a `Device` property tying them to the parent): read `Percentage` from any
  `Battery1` object whose path is under the device or whose `Device` property names it.
- ObjectManager at `/`: `GetManagedObjects`, `InterfacesAdded`, `InterfacesRemoved`;
  `PropertiesChanged` per object.
- **Our rule for "named"**: `Name` present and non-empty, **or** `Alias` different from
  the address with `:` replaced by `-`. (KDE's wizard tests display name != the dashed
  address; its other filter uses `RemoteName` empty.)

### C.2 This machine (verified read-only, 2026-10-02)
- NetworkManager 1.58.1 active; `eno1` ethernet (connected, profile "Wired connection 1"),
  `wlp10s0` Wi-Fi (disconnected), `p2p-dev-wlp10s0` (wifi-p2p), `lo`. `WIFI-HW enabled`,
  `WIFI enabled`, `WWAN-HW missing`, connectivity `full`.
- **Correction of the task statement:** BlueZ **is installed and running now**:
  `pacman -Q` shows `bluez 5.87-2.1` and `bluez-utils 5.87-2.1`, `/usr/bin/bluetoothctl`
  exists, `systemctl is-active bluetooth` = `active`, `is-enabled` = `enabled`
  (`/usr/share/dbus-1/system-services/org.bluez.service` has `SystemdService=
  dbus-org.bluez.service`). `hci0` (a USB controller) exists with rfkill0 unblocked
  (soft 0, hard 0); rfkill1 is the Wi-Fi (also unblocked). The "service not running / not
  installed" popup states are still required by the user's request (other machines, a
  crash, a restart) and are specified as designed states, but the first real-hardware pass
  will find BlueZ running.
- `/dev/rfkill` is `crw-rw-r-- root:rfkill` **with an ACL entry giving user `morvyk` rw**
  (logind's uaccess), so a user process can both read events and write block/unblock
  requests. Landlock's write restriction would block that write, so `/dev/rfkill` must
  join the sandbox's writable device list (like `/dev/nvidia*`).
- The panel helper's sandbox (`panel-helper/src/sandbox.rs`) handles only write-type
  rights and `Execute`; reads and connecting to Unix sockets are unrestricted, so the
  system bus socket `/run/dbus/system_bus_socket` already works (the logind and power
  services use it; `Buses.system` connects once at start).
- `org.freedesktop.NetworkManager` object tree has about 26 `AccessPoint` objects on
  this machine (the neighbourhood plus stale entries).

### C.3 The mock probe (outside the repo, deleted afterwards)
A 250-line throwaway crate (zbus 5.19, `default-features = false, features = ["tokio"]`,
tokio; no other dependency) started a private `dbus-daemon` (system type, the same
configuration as `testkit/src/bus.rs`) and ran, in one process, a mock `org.bluez`, a
mock `org.freedesktop.NetworkManager` and a client playing the helper. Verified:
1. `ObjectManager` served at `/` by zbus: `GetManagedObjects` lists the objects; adding
   a Device1 with `object_server().at(..)` **automatically emits `InterfacesAdded`**,
   and removing it emits `InterfacesRemoved`; changing a property and calling the
   generated `<name>_changed(emitter)` emits `PropertiesChanged`
   (adapter `Discovering`, device `RSSI`).
2. **Gotcha:** zbus derives the D-Bus property name by PascalCasing the Rust name, so a
   field `rssi` becomes `Rssi`, but BlueZ's property is `RSSI` (also `UUIDs`, `TxPower`
   is fine): the mock needs `#[zbus(name = "RSSI")]`. Same for NM's `Ip4Config`-style
   names (check every property against the XML in `/usr/share/dbus-1/interfaces`).
3. A **held-open agent call**: the mock's `Device1.Pair()` calls the client's
   `Agent1.RequestConfirmation(device, 123456)`; the client's handler awaited a oneshot
   fed by the "UI" (300 ms later) with a 5 s timeout; `Pair()` returned only after the
   answer (302 ms). A "reject" answer made `Pair()` fail. The error **name** needs a
   `#[derive(zbus::DBusError)]` enum with `#[zbus(prefix = "org.bluez.Error")]` for the
   mock to return real `org.bluez.Error.*` names (the probe used `fdo::Error::Failed`
   and so carried the name only in the message).
4. `AgentManager1.RegisterAgent` handler can read the caller's unique name from the
   message header (`#[zbus(header)] Header`), and the mock calls back to that name and
   path: the whole registration -> callback cycle works on a private bus.
5. `NameOwnerChanged` for `org.bluez` fires with `new_owner = None` when the mock
   releases its name (simulating `bluetoothd` stopping), which is the helper's resync
   trigger.
6. NM mock: `AddAndActivateConnection` without a PSK made the mock call the client's
   `SecretAgent.GetSecrets(connection, path, setting, hints, flags = 3)` registered
   through `AgentManager.Register`; the client held the call 200 ms and returned
   `{ "802-11-wireless-security": { "psk": ... } }`; the mock saw the secret. A writable
   property (`WirelessEnabled`) round-tripped through `Properties.Set`.
7. Cleanup: the daemon, its socket directory and the target directory were removed.
Not verified (left to the implementation): property fidelity of a full NM object tree
(devices, APs, active connections, IP configs), `Settings.Connection.Update`/`Delete`
semantics, and `Device1.Pair()` driving `RequestPinCode`/`RequestPasskey`/
`DisplayPasskey` with `Cancel()`; all of these are plain zbus interfaces of the same shape.
