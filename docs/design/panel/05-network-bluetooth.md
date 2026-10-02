# 05 — Skarn shell, panel extension: Bluetooth, Wi-Fi and Ethernet (design)

> **Status.** Research and design only (package NETBT.D). No feature code exists yet. Written
> 2026-10-02 against `main` at `80ed0f8`. It extends the S2 panel documents `00`–`04` in this
> directory and never overrides their contract; where it has to touch something they fixed, it says
> so and names the change as a package task (§6). The raw reading notes with the full D-Bus call
> tables are in [`research/netbt-kde-notes.md`](research/netbt-kde-notes.md) (cited as **[N§…]**).
>
> **Licence note.** KDE's code is GPL/LGPL and Skarn is MIT. This design records behaviour and
> D-Bus protocol, in our own words; implementers re-implement independently, copy no KDE source or
> string verbatim, and may use only D-Bus interface and property names as identifiers.
>
> **What the user asked for.** In the native panel: (1) **Bluetooth**: paired devices, a live list of
> discoverable devices that updates while the popup is open and shows **named devices above
> MAC-only ones**, connect/disconnect, pair (with the PIN/passkey confirmation flow), forget,
> trust, adapter on/off, battery, type icons; (2) **Wi-Fi and Ethernet**: connect to Wi-Fi (open,
> WPA/WPA2/WPA3-personal with a password prompt, hidden SSIDs, WPA-Enterprise if reasonable),
> **auto-connect to known networks** (NetworkManager's saved profiles, an "Automatically connect"
> toggle, "Forget"), Ethernet status (cable, connected, speed, IP), Wi-Fi on/off, airplane mode if
> cheap, a live network list sorted like KDE's, signal, security lock, the connected network on top
> and details (IP, gateway, DNS, link speed); (3) both **"pretty much identically to KDE"**.

## Contents

1. [KDE behaviour study](#1-kde-behaviour-study): the exact rules and D-Bus sequences
2. [The Skarn architecture](#2-the-skarn-architecture)
3. [Configuration](#3-configuration)
4. [Sandbox, secrets and failure handling](#4-sandbox-secrets-and-failure-handling)
5. [Testing plan](#5-testing-plan)
6. [Work packages](#6-work-packages)
7. [Open questions for the user](#7-open-questions-for-the-user)
8. [TTY checklist rows](#8-tty-checklist-rows)
9. [What was verified here, and what was not](#9-what-was-verified-here-and-what-was-not)

---

## 0. Summary of the decisions

| # | Decision | Why |
|---|----------|-----|
| ND1 | **Two new bar buttons, Network and Bluetooth, each opening its own popup** (like the Mixer), placed immediately left of the volume button: `… tray, bell, network, bluetooth, volume, control centre, clock`. Not tiles in the control centre. | KDE's applets are tray icons with their own popups, and the user wants KDE behaviour. The control centre here is a read-only dashboard (clock, weather, media, monitor) with no toggles; tiles would duplicate every control and cannot show a live list. Tooltips, middle-click and `panel-toggle network` / `panel-toggle bluetooth` give the quick toggles. |
| ND2 | **All D-Bus work is in `skarn-panel-helper`**: two new services, `network` (NetworkManager client and secret agent) and `bluetooth` (BlueZ client and `Agent1`), on the system bus the helper already connects. Skarn stays free of D-Bus, as the S2 contract (A8, A9, U8) requires. | Existing architecture; the Landlock sandbox does not restrict connecting to the system bus socket (verified in `sandbox.rs`), so the only sandbox change is `/dev/rfkill` (§4.1). |
| ND3 | **Replicated domains, not request/reply, for everything that is state**: `Domain::Network` and `Domain::Bluetooth`, in the existing snapshot/upsert/remove/done model. The helper does the NetworkManager-specific merging (APs grouped by SSID, joined with saved profiles, security classified) and publishes **ready-to-draw rows**; **Skarn sorts** them with a pure comparator it owns (§2.6). | The S2 replication model and its tests apply unchanged; sorting is presentation, so it lives next to the UI and its unit tests, and the helper never re-publishes an order. |
| ND4 | **Agent prompts are replicated objects** (`NetPrompt`, `BtPrompt`). The helper holds the D-Bus method call open (with its own timeout); Skarn shows the prompt in the popup; the answer comes back as a request (`Req::PromptDecision`) or, when it carries a password or PIN, as a dedicated **non-cloneable** `ToHelper::PromptSecret` message holding a `Secret`. | The panel link has no helper-to-Skarn request mechanism and does not need one. A replicated "a prompt exists" object has the right lifetime semantics: the helper removes it when bluetoothd or NetworkManager cancels, on timeout, or when the peer disappears. A `Secret` cannot ride in `Req` (which is `Clone`). |
| ND5 | **First connection to a secured Wi-Fi network: the password is typed before NetworkManager is asked**, and goes in the `AddAndActivateConnection` settings (`key-mgmt` chosen from the AP's flags, `psk` set), exactly as KDE does; the **secret agent** serves the cases the profile cannot: a wrong or missing secret on retry (`REQUEST_NEW`), 802.1X secrets, a profile whose secrets NM does not hold. | Deterministic first connect; the agent is exercised only on failure, which keeps its exposure small. A profile gets `psk-flags = 0` (system-owned): **NetworkManager stores the password, Skarn never does**. |
| ND6 | **Discovery and scans run only while the popup is open** (`WatchSet::BLUETOOTH` / `WatchSet::NETWORK`), start on open, stop 1.5 s after close, are throttled (Wi-Fi: NM's own 10 s limit; Bluetooth: one session per adapter, a ten-minute cap), and **never survive the helper**: BlueZ ties a discovery session to the caller's bus connection, and the helper also stops it explicitly on every exit path. | The user's rule: never leave discovery running. |
| ND7 | **Airplane mode is an `rfkill` operation** (`/dev/rfkill`, write `RFKILL_OP_CHANGE_ALL` for WLAN, Bluetooth and WWAN), not a bookkeeping feature: both NetworkManager and BlueZ follow rfkill, and the state is derived (all soft-blocked), so there is nothing to persist or restore. | "If cheap": it is. The ACL on `/dev/rfkill` already gives the session user write access on this machine. |
| ND8 | **No password reveal button, no stored passwords, no passwords in logs, command lines or the environment.** The field is the kit's `SecretEdit`; the secret lives in locked pages (`SecretPage`) end to end except for the unavoidable copy into the D-Bus message. | The user's secrets policy; precedent: the polkit dialog and the lock screen. |
| ND9 | **Delivery: a serial plumbing package `NB.0`** that makes every edit to a file both areas touch (proto enums, config, registry, slots, popup ids), then the two vertical lanes (`NET.1 → NET.2 → NET.3` and `BT.1 → BT.2 → BT.3`) run in parallel on disjoint files (§6). | Two implementers can work with almost no merge conflicts. |

---

## 1. KDE behaviour study

Sources, all shallow clones at depth 1 of the default branches (October 2026), kept only in the
scratchpad and deleted afterwards. Paths are relative to each repository so the implementers can
re-check them.

| Repository | Files read |
|---|---|
| `invent.kde.org/plasma/bluedevil` | `src/applet/{main.qml, qml/FullRepresentation.qml, qml/Toolbar.qml, qml/DeviceItem.qml, devicesproxymodel.cpp, devicesstateproxymodel.cpp}`, `src/wizard/{bluewizard.cpp, wizardagent.cpp, pages/discover.cpp, pages/pairing.cpp, pages/connect.cpp}`, `src/kded/{bluedevildaemon.cpp, bluezagent.cpp, devicemonitor.cpp, helpers/requestconfirmation.cpp, helpers/requestpin.cpp}`, `src/components/ForgetDeviceDialog.qml`, `src/kcm/ui/General.qml` |
| `invent.kde.org/frameworks/bluez-qt` | `src/{manager_p.cpp, manager.cpp, agent.cpp, agentadaptor.cpp, device.cpp, utils.cpp, adapter.cpp, pendingcall.cpp, rfkill.cpp}` |
| `invent.kde.org/plasma/plasma-nm` | `applet/{main.qml, PopupDialog.qml, ConnectionListPage.qml, ConnectionItem.qml, Toolbar.qml, PasswordField.qml, DetailsText.qml}`, `libs/models/{networkmodel.cpp, networkmodelitem.cpp, appletproxymodel.cpp}`, `libs/{handler.cpp, availabledevices.cpp, enabledconnections.cpp, networkstatus.cpp, connectionicon.cpp}`, `libs/editor/{connectiondetails.cpp, uiutils.cpp}`, `kded/{secretagent.cpp, passworddialog.cpp, notification.cpp}` |
| `invent.kde.org/frameworks/networkmanager-qt` | `src/{wirelessnetwork.cpp, wirelessdevice.cpp, utils.cpp, secretagent.{h,cpp}, settings/connectionsettings.cpp, accesspoint.h, device.h, activeconnection.h}` |
| D-Bus truth | BlueZ master `doc/org.bluez.{Agent,AgentManager,Adapter,Device,Battery}.rst`; `/usr/share/dbus-1/interfaces/org.freedesktop.NetworkManager*.xml` (NetworkManager 1.58.1) and read-only `busctl --system tree/introspect org.freedesktop.NetworkManager` |

### 1.1 The most important finding

**KDE's Bluetooth popup does not show discoverable devices.** `DevicesProxyModel::filterAcceptsRow`
keeps only *paired or connected* devices; discovery exists only in the separate pairing wizard
(`bluedevil-wizard`, `pages/discover.cpp`). The user's "live view of available devices that updates
while the popup is open" is therefore a deliberate extension. We use the applet's rules for the
paired section and the wizard's rules for the "nearby" section (§1.2 B7-B10) and put both in one
popup. Likewise KDE's network popup has **no autoconnect toggle and no Forget** (both live in the
KCM) and **cannot join hidden networks** (the applet ignores APs with an empty SSID); we add them
(§1.4 divergences).

### 1.2 Bluetooth: the rules (BlueDevil and bluez-qt)

* **B1 Enumeration.** `GetManagedObjects()` on `/` of `org.bluez`, then `InterfacesAdded`,
  `InterfacesRemoved` and `PropertiesChanged` on every object. A device is an object with
  `org.bluez.Device1` whose `Adapter` is a known `Adapter1`. Battery is `Battery1.Percentage` on the
  device's object. `org.bluez` going away (`NameOwnerChanged`) clears everything; coming back reloads
  [N§A.6, N§C.1].
* **B2 "Bluetooth is operational"** = not rfkill-blocked, bluez running, objects loaded, and a
  usable adapter exists (the first adapter with `Powered = true`). **On/off** = `Adapter1.Powered`
  on every adapter **and** rfkill block/unblock via `/dev/rfkill` [N§A.2].
* **B3 The paired list (applet).** Shown: `Paired || Connected`, never `Blocked`. Sections: "Connected",
  then the rest (KDE calls it "Available", which means paired but not connected). Order: connected
  above not connected; then **locale-aware alphabetical by alias**. Same address on two adapters:
  title gets " - hciN" [N§A.2].
* **B4 A row.** Icon from the device type; title = alias; subtitle = parts joined by " · ":
  `Connecting`/`Disconnecting` (alone), `Connection failed` after a failed call, `NN% Battery` if a
  `Battery1` exists, then a type label (Headset, Headphones, Audio device, Keyboard, Mouse, Joypad,
  Drawing tablet, Phone, Camera, Printer) or the profiles inferred from UUIDs (File transfer,
  Send file, Input, Audio, Network) or "Other device". Default button: Connect/Disconnect (`Device1.
  Connect()`/`Disconnect()`, ignored while a call is pending). Expanded: remote name (if the alias
  differs), address, paired, trusted, adapter. Context actions: browse files, send file, **Forget**
  (confirm dialog, `Adapter1.RemoveDevice(path)`; the dialog closes itself if the device vanishes
  or the adapter powers off).
* **B5 Failure tracking.** Per device, in-flight Connect/Disconnect calls; on completion
  `failed = error present && error != AlreadyConnected`; cleared by the next call or when the device
  turns Connected. A failed connect raises a notification: `org.bluez.Error.Failed` with message
  "Host is down" -> the device is unreachable; other `Failed` -> connection failed; `NotReady` ->
  not ready.
* **B6 Tooltip and icon.** Tooltip: no adapter / blocked / offline / "No connected devices" /
  "<name> connected" plus battery / a count with a bullet per device; a hint that middle-click
  toggles Bluetooth. Icon: activated when anything is connected, inactive when not operational.
  Placeholder states in the list area: no adapter (no action), "Bluetooth is disabled" (Enable
  action), "No devices paired" (Pair action).
* **B7 Discovery (wizard).** `usableAdapter.startDiscovery()` when the discover page opens, stopped
  when a device is chosen (`if Discovering -> stopDiscovery()`), restarted if the usable adapter
  changes; no `SetDiscoveryFilter`. The kded service offers `startDiscovering(timeout_ms)` with an
  optional single-shot stop timer: KDE's rule is "explicit start, explicit stop, optional safety
  timer"; there is no throttling beyond BlueZ's [N§A.3].
* **B8 Nearby filter (wizard).** Not paired; adapter powered **and pairable** (else a warning bar
  with a "fix it" button: unblock, power on, make pairable); a search string matches the display
  name; **unnamed devices (empty remote name) are hidden unless the user ticks "show unnamed
  devices"**.
* **B9 Nearby order (wizard)**, which is the rule the user asked for: devices whose display name is
  **not** just the address (the address with `:` turned into `-`, which is BlueZ's alias fallback)
  rank above those whose name is the address; ties by **RSSI, strongest first** (`Device1.RSSI`).
* **B10 Pairing (wizard + agent).** The wizard registers its own agent at `/agent` with capability
  `DisplayYesNo` (bluez-qt's default; the base class rejects every request it does not override).
  Sequence: choose a PIN (random, from a legacy-device database by type/OUI/name, or typed;
  "NULL" means skip pairing and just connect) -> **stop discovery** -> `Device1.Pair()` (a long
  call) with the agent callbacks `RequestPinCode`, `DisplayPinCode`, `RequestPasskey`,
  `DisplayPasskey(passkey, entered)`, `RequestConfirmation(passkey)` ("matches" / "does not match";
  reject = `org.bluez.Error.Rejected`), a Cancel button calling `Device1.CancelPairing()` -> on
  success `Device1.Trusted = true` and `Device1.Connect()`. **Passkeys are always shown as six
  digits, zero-padded.**
* **B11 The always-on agent (kded).** Registered at `/modules/bluedevil/Agent` as the **default**
  agent (`RegisterAgent(path, cap)` then `RequestDefaultAgent(path)`) each time BlueZ becomes
  operational. For remote-initiated requests it raises persistent **notifications** with buttons:
  confirmation ("PIN correct" / "PIN incorrect"; dismissing it counts as incorrect), PIN or passkey
  entry (button opens a small dialog; passkey `[0-9]{1,6}`, PIN `[A-Za-z0-9]{1,16}`; empty or
  cancelled = reject), authorization (Accept / Accept and trust / Reject; accept-and-trust sets
  `Trusted`). `Cancel()` and `Release()` cancel every open prompt. It also restores each adapter's
  saved powered state at login and resume and reconnects the devices connected at logout.
* **B12 Device type** from the Class-of-Device major class, else from the GAP `Appearance` category
  (table in [N§A.6]); headsets and headphones override the BlueZ `Icon`.

### 1.3 Network: the rules (plasma-nm and networkmanager-qt)

* **N1 One flat model built from three sources** [N§B.1]: saved profiles (`Settings.ListConnections`),
  devices (every managed non-loopback device: its `AvailableConnections` tie a profile to a device;
  for Wi-Fi every `WirelessNetwork` is added and either **merged into the matching profile row**
  (same SSID, and the profile's BSSID / restricted MAC if any agree) or becomes an **unknown
  access-point row**), and active connections (state, device, statistics). A profile available on two
  devices is duplicated per device and the title gets the interface in brackets.
* **N2 Grouping of access points.** Per Wi-Fi device, APs are grouped **by SSID**; an AP with an
  **empty SSID (hidden network) gets no group and never shows**. A group's signal is its **active
  AP's** strength if the device is connected to this SSID, else its **strongest** AP's; that AP is
  the "reference AP" a connection is activated against [N§B.2].
* **N3 Item types and the filter** [N§B.3]. *AvailableConnection*: a profile with a device;
  *AvailableAccessPoint*: Wi-Fi, no profile; *UnavailableConnection*: a profile with no device (not in
  range). **The applet shows only the first two**: saved networks out of range are invisible there.
  Bridge/bond ports are hidden unless a search is active; a search filters on the unique name.
* **N4 The sort** (the proxy sorts descending; this is the visible result, each step deciding only
  if the values differ): (1) available above unavailable; (2) **activated** above everything not
  activated; (3) by connection state, **activating above deactivating above idle**; (4) **rows with a
  saved profile above rows without** ("known before unknown"); (5) by type rank: **Wired, Wireless**,
  Gsm, Cdma, Pppoe, Adsl, Infiniband, OLPCMesh, Bluetooth, Wireguard, Vpn, Vlan, Bridge, Bond, Team,
  Unknown; (6) **most recently used first** (the profile's `connection.timestamp`); (7) **stronger
  signal first**; (8) name, locale-aware ascending. Sections: "Connected" for Activating /
  Activated / Deactivating, "Available" for idle ones. Icon bucket from the percentage: 0, <20,
  <40, <60, <80, else full; a lock for secured networks.
* **N5 Scans** [N§B.4]. `Device.Wireless.RequestScan({})` on every Wi-Fi device that is not
  Unavailable. **Rate limit 10 s per device** (against `LastScan` and the last request); a request
  inside the window is not sent but rescheduled for the remainder (+1 ms); a failed request retries
  after 2 s. The applet asks for a scan **when the popup expands and every 10.2 s while it stays
  expanded** (not in airplane mode, not while a row is expanded); collapsing **destroys the whole
  model**, so nothing is followed while closed. "Scanning" shows as a busy indicator from the
  request until `LastScan` changes. **While a row is expanded the model queues inserts, removals
  and updates and applies them on collapse**, so the list does not jump under the pointer.
* **N6 Connecting** [N§B.5]. Known profile: `ActivateConnection(profile, device, ap)`. Unknown
  network whose password is "predictable" (WEP, WPA-PSK, WPA2-PSK, SAE): the **row expands into a
  password field** (validation: WEP 5/13 characters or 10/26 hex digits; otherwise **8 to 64
  characters**) and Connect calls `AddAndActivateConnection(settings, device, ap)`. Unknown open
  network: `AddAndActivateConnection` at once. EAP types: KDE opens its full connection editor.
  Disconnect: `Device.Disconnect()` of the active connection's device.
* **N7 The new profile's settings** [N§B.5]. `connection`: `id` = SSID, `uuid` = a new random UUID,
  `type` = `802-11-wireless`, **`autoconnect` = true**, `permissions` = this user only when a keychain
  exists, else **system-wide** (empty). `802-11-wireless`: `ssid` (raw bytes), `mode`
  = `infrastructure`, `security` = `802-11-wireless-security` (a legacy back-reference) when
  secured. `802-11-wireless-security`: `key-mgmt` from the **best security type**, in this order, the
  first valid for **both the AP and the device's capabilities**: WPA3-Suite-B-192, **SAE**, WPA2-EAP,
  **WPA2-PSK**, WPA-EAP, WPA-PSK, static WEP, dynamic WEP, LEAP, OWE, none. Mapping: SAE -> `sae` +
  `psk`; WPA-PSK and WPA2-PSK -> `wpa-psk` + `psk`; WEP -> `none` + `wep-key0`; OWE -> `owe`; open ->
  no security section. IPv4/IPv6 sections are left out; NM completes them from the device and AP.
  AP flag bits: `Flags` bit 0 = privacy; `WpaFlags`/`RsnFlags`: PSK 0x100, 802.1X 0x200, **SAE 0x400**,
  OWE 0x800, OWE transition 0x1000, EAP-Suite-B-192 0x2000 (pairwise TKIP 0x4, CCMP 0x8). A
  WPA2/WPA3 transition AP advertises both PSK and SAE: SAE wins when the device supports RSN.
* **N8 Wrong password** [N§B.5, N§B.6]. KDE does not detect it itself. NM fails the 4-way handshake,
  moves the device to `NeedAuth` (60) and calls the registered secret agent's `GetSecrets` for
  `802-11-wireless-security` with flags **`REQUEST_NEW` (0x2)** (and `ALLOW_INTERACTION` 0x1 when the
  activation was user-requested): the existing secret is wrong, ask again. KDE's agent shows its
  password dialog again. Cancel -> `UserCanceled`, the activation fails: device `Failed`, reason
  `NoSecrets` (7). If the dialog is switched off the agent answers `NoSecrets`, tells the applet, and
  the applet **deletes the profile it just created** ("Authentication to X failed. Wrong password?").
* **N9 Saved profiles.** **Forget** is the KCM's remove: `Settings.Connection.Delete()` (plasma-nm
  also deletes profiles whose `connection.master` is this UUID). **Autoconnect and its priority** are
  edited only in the KCM; the popup never writes them, and new profiles are created with
  `autoconnect = true`, priority 0 (the property is serialised only when non-zero).
* **N10 The SecretAgent** [N§B.6]. Identifier `org.kde.plasma.networkmanagement`, registered with
  `AgentManager.RegisterWithCapabilities(id, caps)` each time NM appears, serving
  `/org/freedesktop/NetworkManager/SecretAgent`: `GetSecrets(a{sa{sv}} connection, o path, s setting,
  as hints, u flags)`, `CancelGetSecrets(o, s)`, `SaveSecrets(a{sa{sv}}, o)`, `DeleteSecrets(...)`.
  Calls are **queued, one dialog at a time**; a repeated call for the same path and setting
  cancels the first. Flags: `ALLOW_INTERACTION` 0x1, `REQUEST_NEW` 0x2, `USER_REQUESTED` 0x4. The
  dialog shows when `REQUEST_NEW`, or `ALLOW_INTERACTION` with needed secrets, or `ALLOW_INTERACTION`
  with `USER_REQUESTED`; without interaction and without stored secrets the answer is a `NoSecrets`
  error. The reply is `{setting: {psk: ...}}`. Errors are named
  `org.freedesktop.NetworkManager.SecretAgent.{NotAuthorized, InvalidConnection, UserCanceled,
  AgentCanceled, InternalError, NoSecrets}`; rejecting the dialog is `UserCanceled`, a
  `CancelGetSecrets` or NM leaving is `AgentCanceled`. NM tries the next registered agent on
  `NoSecrets`. Secret flags: 0 system-owned (NM stores it, asked only on `REQUEST_NEW` or when absent), 1
  agent-owned, 2 not saved, 4 not required.
* **N11 Notifications and errors** [N§B.7]. One notification when a device goes `Failed`, text from
  the **state reason** (about 60 mapped values; the ones that matter: NoSecrets 7, supplicant 8-11,
  config 4-6, DHCP 15-17, carrier 40, SSID not found 53); none during the first 10 s of the
  daemon; handler failures post "Failed to ..." with the D-Bus message. **Connectivity "Portal"**
  shows an info bar "You need to log in to this network" with a Log in button opening
  `ConnectivityCheckUri`. Tooltip: "Networks" and the active connections, or "NetworkManager service
  is not running". Placeholders: airplane mode, Wi-Fi deactivated, "Looking for Wi-Fi networks", no
  matches, "No available connections".
* **N12 Switches** [N§B.8]. Wi-Fi: `Properties.Set(NetworkManager, WirelessEnabled)`; disabled when
  `WirelessHardwareEnabled` is false or there is no Wi-Fi device. **Airplane mode** is KDE's own
  bookkeeping: remember the Wi-Fi/WWAN state, power the Bluetooth adapters off (remembering which
  were on), disable Wi-Fi and WWAN; undo restores only what was on. Middle click on the icon toggles
  it. Hotspot, WWAN, QR share and a traffic graph exist and are out of scope here (§7).
* **N13 Details** [N§B.9]. Two columns, copy on right click: **Ethernet**: speed (active only), MAC.
  **Wi-Fi**: SSID, signal %, security, speed (active only), frequency with channel, BSSID, MAC.
  **General**: interface. **IPv4**: address, gateway, DNS 1 and 2. **IPv6** likewise. Subtitle of a
  known idle row: "Last used ..." relative text (minutes, hours, yesterday, a date) or "Never used";
  while activating: the device state. KDE shows bit rates in the wrong unit (NM's `Bitrate` is
  kbit/s; its formatter calls them "Bit/s"); we do it correctly.
* **N14 Keyboard.** Down from the header enters the list, Up from the first row returns, Ctrl+F focuses
  the search box, Left/Right switch tabs, Alt+Left pops a sub page.

### 1.4 Where Skarn deliberately differs

| Topic | KDE | Skarn |
|---|---|---|
| Discoverable Bluetooth devices | only in a separate wizard | **in the popup**, live, with named devices above unnamed ones |
| Unnamed Bluetooth devices | hidden unless a checkbox is ticked | **shown below the named ones**; `[panel.bluetooth] hide_unnamed` for KDE's behaviour |
| Autoconnect / Forget for Wi-Fi | KCM only | per-row switch and button in the expanded row, plus a "Saved networks" page for out-of-range profiles |
| Hidden SSIDs | KCM only | "Connect to hidden network..." in the popup |
| Ethernet with the cable out | hidden (unavailable) | shown with "Cable unplugged" |
| Password reveal button | yes | **no** (§4.2) |
| Search field | yes | not in v1 (§7) |
| Failure reports | desktop notifications | the row's subtitle, plus a notification only when the popup is closed |
| Starting the BlueZ service | `Manager::startService()` when it is not running | **never**: a read-only check, and a message telling the user what to enable |
| Airplane mode | applet-level bookkeeping | one rfkill write, derived state |
| Bit rates | mislabelled | correct units |
| Agent default | KDE registers as default | same, configurable (`agent = false`) |

---
