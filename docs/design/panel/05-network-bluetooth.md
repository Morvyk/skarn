# 05 — Skarn shell, panel extension: Bluetooth, Wi-Fi and Ethernet (design)

> **Status.** Research and design only (package NETBT.D). No feature code exists yet. Written
> 2026-10-02 against `main` at `80ed0f8`. It extends the S2 panel documents `00`–`04` in this
> directory and never overrides their contract; where it has to touch something they fixed, it says
> so and names the change as a package task (§6). The raw reading notes with the full D-Bus call
> tables are in [`research/netbt-kde-notes.md`](research/netbt-kde-notes.md) (cited as **[N§…]**).
>
> **Licence note.** KDE's code is GPL/LGPL and Skarn is GPL-3.0-or-later. This design records behaviour and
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
## 2. The Skarn architecture

### 2.1 Where things live

```
skarn-panel-helper                                  Skarn (compositor process)
  services/network/    NM client + SecretAgent         src/panel/network/      Network button, popup, prompts
  services/bluetooth/  BlueZ client + Agent1           src/panel/bluetooth/    Bluetooth button, popup, prompts
  services/dbus_objects.rs  shared object cache        src/panel/core/         replicas of the two domains
  services/rfkill.rs        /dev/rfkill                src/panel/apply.rs      intents -> requests, secret outbox
        |  system bus: org.freedesktop.NetworkManager, org.bluez
        +--------------- panel link (SOCK_SEQPACKET, postcard) --------------+
```

* **Helper services** (new directories, each a `ServiceSpec` appended to `services::registry()`):
  `services/network/{mod.rs, nm.rs, model.rs, settings.rs, requests.rs, agent.rs}` and
  `services/bluetooth/{mod.rs, bluez.rs, model.rs, discovery.rs, agent.rs}`; shared:
  `services/dbus_objects.rs` (a path -> interface -> properties cache fed by `GetManagedObjects`,
  `InterfacesAdded/Removed` and `PropertiesChanged`, with a pure `apply(signal)` so it is testable
  without a bus) and `services/rfkill.rs` (read events, write block/unblock; a seam,
  `SKARN_PANEL_RFKILL=<path>`, replaces `/dev/rfkill` in tests).
* **The pure parts are separate files** (`model.rs`, `settings.rs`, `discovery.rs`'s filter): AP
  grouping, security classification, the settings dictionary, profile matching, the "named" rule,
  device-type derivation, failure mapping. They take plain data and return plain data, so most of
  the logic is unit-tested without D-Bus.
* **Skarn side** (new directories, each a `Component` registered in `PanelUi`):
  `src/panel/network/{mod.rs, model.rs, sort.rs, list.rs, details.rs, prompt.rs, hidden.rs,
  saved.rs, tests.rs}` and `src/panel/bluetooth/{mod.rs, model.rs, sort.rs, list.rs, details.rs,
  prompt.rs, tests.rs}`. Components copy what they need from the model in `model_changed`, return
  `Intent`s, and never touch the helper, as the framework requires (UI-KIT §11).

### 2.2 The protocol additions (`panel-proto`)

All additions are **appended** (variant order is wire format, 01 §4.1). `BUILD_ID` changes with the
sources, so no compatibility code is needed.

```rust
// common.rs
pub enum Service { /* ... */ Network, Bluetooth }               // + NetworkAgent, BluetoothAgent are NOT services:
                                                                //   the agents' states are inside NetStatus / BtStatus
pub enum Domain  { /* ... */ Network, Bluetooth }               // DomainSet is a u16: bits 12 and 13
pub enum Unavailable { /* ... */ NotRunning }                   // installed, but the daemon is not on the bus
bitflags WatchSet { /* ... */ NETWORK = 1 << 6, BLUETOOTH = 1 << 7 }
```

`Unavailable::NotInstalled` means the bus name is neither owned nor activatable
(`ListActivatableNames` has no `org.bluez` / `org.freedesktop.NetworkManager`, read-only);
`NotRunning` means it is activatable but not running. **The helper never calls `StartServiceByName`
and never touches systemd**: it reports, and the popup tells the user what to run (§2.8.6).

```rust
// panel.rs: new Objects (replicated), one domain each
pub enum Object { /* ... */
    NetStatus(NetStatus),   // singleton
    NetDevice(NetDevice),   // ethernet and wifi devices
    NetRow(NetRow),         // one connectable thing: a wifi network and/or its profile, or a wired profile
    NetPrompt(NetPrompt),   // a secret NM is waiting for
    BtStatus(BtStatus),     // singleton
    BtAdapter(BtAdapter),
    BtDevice(BtDevice),
    BtPrompt(BtPrompt),     // an agent request bluetoothd is waiting for
}
pub enum ObjectRef { /* ... */ NetDevice(NetDeviceId), NetRow(NetRowId), NetPrompt(PromptId),
                               BtAdapter(BtAdapterId), BtDevice(BtDeviceId), BtPrompt(PromptId) }
```

Ids are `u64` counters the helper hands out per object path and **never reuses** (as the audio
nodes' ids are), stable across property changes; `NetRowId` is stable for a (device, SSID) pair or a
wired profile for as long as the row exists.

#### 2.2.1 Network types

```rust
pub struct NetStatus {
    pub networking: bool,                 // NetworkManager.NetworkingEnabled
    pub wifi: WifiRadio,                  // Absent | Present { enabled: bool, hardware_enabled: bool }
    pub connectivity: Connectivity,       // Unknown | None | Portal | Limited | Full
    pub portal_url: Option<String>,       // ConnectivityCheckUri, only with Portal; http(s) only
    pub primary: PrimaryLink,             // None | Wired | Wifi | Other   (the bar icon)
    pub scanning: bool,                   // a RequestScan of ours is in flight (until LastScan changes)
    pub agent: AgentState,                // Registered | NotRegistered(AgentWhy) ; AgentWhy = Disabled | Refused | NoSession
    pub rfkill: Option<Airplane>,         // None: /dev/rfkill unreadable; Some(Airplane { all_soft_blocked: bool })
    pub editor_available: bool,           // nm-connection-editor (or the configured command) is installed
}

pub struct NetDevice {
    pub id: NetDeviceId,
    pub kind: DeviceKind,                 // Ethernet | Wifi   (other NM device types are not published)
    pub iface: String,                    // "eno1", "wlp10s0"
    pub state: DeviceState,               // Unmanaged | Unavailable | Disconnected | Preparing | Configuring
                                          // | NeedAuth | IpConfig | IpCheck | Secondaries | Activated | Deactivating | Failed
    pub reason: u32,                      // raw NM state reason (for the log and the tests)
    pub carrier: Option<bool>,            // ethernet only
    pub speed_mbps: Option<u32>,          // ethernet Speed, or wifi Bitrate / 1000
    pub hw_address: String,
}

pub struct NetRow {
    pub id: NetRowId,
    pub device: NetDeviceId,
    pub kind: RowKind,                    // Wifi | Wired
    pub name: String,                     // SSID (lossy UTF-8) or the profile's id
    pub ssid: Vec<u8>,                    // raw, at most 32 bytes (empty for wired)
    pub signal: u8,                       // 0..=100, the reference AP's Strength; 0 when no AP is visible
    pub security: WifiSecurity,           // None | Owe | Wep | WpaPsk | Wpa2Psk | Sae | WpaEap | Wpa2Eap | Wpa3Eap | Unsupported
    pub in_range: bool,                   // an AP is visible (a hidden-SSID profile is in_range = false)
    pub hidden: bool,                     // the profile says 802-11-wireless.hidden
    pub known: Option<KnownProfile>,
    pub conn: ConnState,                  // Idle | Activating | Activated | Deactivating   (the active connection's)
    pub failure: Option<NetFailure>,      // the last attempt on this row failed; cleared by the next attempt or by Activated
    pub active: Option<ActiveInfo>,       // only while Activated
}
pub struct KnownProfile { pub uuid: String, pub id: String, pub autoconnect: bool, pub last_used: Option<u64> /* unix s */,
                          pub secrets_stored: bool }          // psk-flags = system-owned and a secret exists (never the secret)
pub struct ActiveInfo { pub ipv4: Vec<String> /* "192.168.1.5/24" */, pub gateway4: Option<String>, pub dns: Vec<String>,
                        pub ipv6: Vec<String>, pub gateway6: Option<String>,
                        pub link_mbps: Option<u32>, pub bssid: Option<String>, pub frequency_mhz: Option<u32>,
                        pub channel: Option<u32>, pub iface: String, pub hw_address: String }

pub enum NetFailure {                     // derived from the device's Failed state reason and our own errors
    WrongPassword,                        // NoSecrets / supplicant 8..11 after we supplied a password
    NoSecrets,                            // the user cancelled or the prompt timed out
    SsidNotFound, Dhcp, Config, Timeout, CableUnplugged, Denied /* polkit */, Unsupported /* EAP profile we cannot prompt for */,
    Other(u32),                           // raw reason
    Rejected(String),                     // a D-Bus error text, at most 256 bytes, sanitised
}

pub struct NetPrompt {
    pub id: PromptId, pub row: Option<NetRowId>, pub name: String /* profile id */, pub kind: SecretKind, pub retry: bool,
    pub expires_in_s: u16,                // how long the helper holds the call
}
pub enum SecretKind { WifiPsk, WifiWep, Eap { identity: bool, password: bool, key_password: bool } }
```

Strength changes are published with **hysteresis** in the helper: a row is re-published only when
`|Δ| >= 4`, or the icon bucket (20/40/60/80) changes, or the row is Activated; a scan that moves
twenty APs by one or two points publishes nothing. A burst of changes is one batch (`Done`).

#### 2.2.2 Bluetooth types

```rust
pub struct BtStatus {
    pub rfkill: BtRfkill,                 // Unknown | Unblocked | SoftBlocked | HardBlocked
    pub hardware: bool,                   // an adapter exists in BlueZ or in /sys/class/bluetooth (daemon may be down)
    pub agent: AgentState,
    pub discovering: bool,                // we hold a discovery session
    pub scan_capped: bool,                // the ten-minute cap ended it; "Scan again" restarts it
    pub airplane: Option<Airplane>,
}
pub struct BtAdapter { pub id: BtAdapterId, pub name: String, pub address: String, pub hci: String /* "hci0" */,
                       pub powered: bool, pub discovering: bool, pub pairable: bool, pub discoverable: bool }
pub struct BtDevice {
    pub id: BtDeviceId, pub adapter: BtAdapterId, pub address: String,
    pub name: String,                     // BlueZ's Alias (which falls back to Name, then to the dashed address)
    pub named: bool,                      // the helper's rule, §2.6.3
    pub kind: BtKind,                     // Computer | Phone | Modem | Network | Headset | Headphones | AudioVideo | Keyboard | Mouse
                                          // | Joypad | Tablet | Peripheral | Camera | Printer | Imaging | Wearable | Toy | Health | Unknown
    pub paired: bool, pub trusted: bool, pub blocked: bool, pub connected: bool,
    pub rssi: Option<i16>, pub battery: Option<u8>,
    pub profiles: BtProfiles,             // bitflags: AUDIO, HID, NETWORK, FILE_TRANSFER, SEND_FILE  (from the UUID list)
    pub op: BtOp,                         // Idle | Connecting | Disconnecting | Pairing | Forgetting   (helper-tracked)
    pub failure: Option<BtFailure>,       // HostDown | NotReady | AuthFailed | AuthRejected | AuthTimeout | AuthCanceled
                                          // | ConnectionFailed | InProgress | ProfileUnavailable | Other(String)
}
pub struct BtPrompt { pub id: PromptId, pub device: BtDeviceId, pub name: String, pub kind: BtPromptKind,
                      pub local: bool /* we started this pairing */, pub expires_in_s: u16 }
pub enum BtPromptKind {
    Confirm { passkey: String },          // "123456", six digits, zero padded
    EnterPasskey,                         // numeric, 1..=6 digits
    EnterPin,                             // alphanumeric, 1..=16 characters
    DisplayPasskey { passkey: String, entered: u16 },
    DisplayPin { pin: String },
    Authorize,                            // RequestAuthorization: an incoming just-works pairing
    AuthorizeService { service: String }, // a friendly name for the UUID, else the UUID
}
```

`BtDevice` carries only the devices the UI needs: paired or connected devices, and **unpaired devices
seen within the last 45 s while discovery runs** (§2.7); BlueZ's temporary cache entries from earlier
scans are not published. Bounds (appended to `bounds`): rows 256, BT devices 256, adapters 8,
prompts 8, every string at most `bounds::STRING`, SSIDs at most 32 bytes, DNS and address lists at
most 8 entries each; `Validate` is implemented for every new type and message (the helper truncates
on a character boundary and caps before sending, the receiver checks the same numbers).

#### 2.2.3 Requests, secrets and events

```rust
// Req (append): Clone, so nothing here carries a secret
NetSetWifi { on: bool }                 NetScan                          NetSetAirplane { on: bool }
NetActivate { row: NetRowId }           // known profile, or an open network (AddAndActivate with no security)
NetDisconnect { row: NetRowId }         NetForget { row: NetRowId }      NetSetAutoconnect { row: NetRowId, on: bool }
BtSetPowered { on: bool }               BtScan { on: bool }              // BtScan{true}: "Scan again" after the cap
BtConnect { device: BtDeviceId }        BtDisconnect { device: BtDeviceId }
BtPair { device: BtDeviceId }           BtCancelPairing { device: BtDeviceId }
BtForget { device: BtDeviceId }         BtSetTrusted { device: BtDeviceId, trusted: bool }
PromptDecision { prompt: PromptRef, accept: bool, trust: bool }   // Confirm, Authorize, AuthorizeService, cancel of anything
// route(): Net* -> Service::Network, Bt* -> Service::Bluetooth; PromptDecision by its PromptRef.

// ToHelper (append): carries a Secret, so ToHelper stops being Clone (nothing clones it today; ToAuth is the precedent)
NetConnectSecret { row: NetRowId, secret: Secret }                         // first connection to a secured network
NetConnectHidden { ssid: Vec<u8>, security: HiddenSecurity, secret: Option<Secret> }   // HiddenSecurity = Open | WpaPsk | Sae
PromptSecret { prompt: PromptRef, secret: Secret }                         // PromptRef = Net(PromptId) | Bt(PromptId)

// Event (append): transient, applied at their batch's Done; raised once per attempt
NetAttemptFailed { name: String, failure: NetFailure }
BtAttemptFailed  { name: String, op: BtOp, failure: BtFailure }
```

Results of the three secret messages are not replies (a non-request message has none): they are
**state**, which is what the UI watches anyway (the row's `conn` and `failure`, the prompt object
appearing or going). A message for a row that no longer exists is dropped after a `debug` line that
names the kind, never the secret. Deadlines for the requests: the default 5 s, except `BtPair`
(returns at once; the work is a task, its progress is `BtDevice.op` and `BtPrompt`) and
`NetSetAirplane` (2 s). Every request that changes something returns `Answer::Ok` as soon as the
call was **accepted** (so latest-wins slots free up), never when it finished; a refusal is
`Failure::Denied` (polkit), `Busy` (an operation is already running on that object),
`Gone`, or `Unavailable(service)`.

Golden-bytes tests, `fuzzing.rs`, `testing.rs` and `wire.rs` get the new variants (§5.2).

### 2.3 The helper: the network service

**Start.** Connect state: `Buses.system`. If absent -> `Unavailable { NoSystemBus }`. Otherwise
`NameHasOwner("org.freedesktop.NetworkManager")`; if not owned, `ListActivatableNames` decides
`NotInstalled` / `NotRunning`, and the service waits on `NameOwnerChanged` (no polling).
**NM appears:** one `GetManagedObjects()` on `/org/freedesktop` (NM serves an ObjectManager there;
about 20 KB on this machine) fills the cache; `InterfacesAdded/Removed` and a match rule for
`PropertiesChanged` from the NM name (path namespace `/org/freedesktop/NetworkManager`) keep it
current, so there is one signal stream, not a proxy per object. Then the agent is registered (§2.5).
**NM disappears:** the cache is dropped, the domain is published empty with
`Unavailable { NotRunning }`, held agent calls end (their peer is gone), and the cycle restarts when
the name returns. There is **no polling and no backoff loop** for presence; only agent registration
retries back off (1, 2, 4 ... 30 s).

**The model** (`model.rs`, pure) turns the cache into the objects of §2.2.1:

1. *Devices*: `DeviceType` 1 (ethernet) and 2 (Wi-Fi), `Managed`, not `Real = false` placeholders;
   `wifi-p2p`, loopback, bridges, tunnels are not published.
2. *Wi-Fi networks*: per device, group `AccessPoints` by SSID bytes, **dropping empty SSIDs and APs
   whose `LastSeen` (`CLOCK_BOOTTIME` seconds) is older than 3 minutes** (NM keeps stale AP objects; this machine has about 26 at
   once). The reference AP is the active one if its SSID matches, else the strongest, ties to the
   later one (N2).
3. *Profiles*: `Settings.Connections` -> `GetSettings` once per profile, re-read on `Updated`
   (cached; secrets are never requested). Wired and `802-11-wireless` profiles only (others, VPN
   included, are ignored in v1).
4. *Rows*: a Wi-Fi profile row is the profile merged with the group whose SSID equals the profile's
   `ssid` and whose BSSID / restricted MAC agree (N1); a group with no profile is an **unknown row**;
   a profile with no group is a row with `in_range = false` (and `hidden` from the profile). A wired
   profile is a row on each ethernet device where it is in `AvailableConnections`; **an ethernet device
   with no profile or no carrier still gets a row** (name = the device's interface, state from the
   device) so the cable state is visible (§1.4).
5. *Active state*: `ActiveConnections` joined by profile UUID and device -> `conn`, `active` (IP
   addresses from `IP4Config.AddressData`, gateway, `NameserverData`, IPv6 likewise, the device's
   `Bitrate`/`Speed`, the AP's `HwAddress`, `Frequency` -> channel).
6. *Security classification* (`classify(device_caps, ap) -> WifiSecurity`): N7's order restricted to
   what v1 can drive: SAE, WPA2-PSK, WPA-PSK, WEP, OWE, none, and the EAP kinds as `WpaEap`,
   `Wpa2Eap`, `Wpa3Eap` (listed, lock shown, activation only through an existing profile, §7). Anything
   else is `Unsupported`.

**Requests.** One task per operation, with a per-row guard (`Busy` for a second request on a row with
an attempt running):

| Request | NM call |
|---|---|
| `NetSetWifi` | `Properties.Set(NetworkManager, WirelessEnabled, b)` |
| `NetScan` | `RequestScan({})` on each Wi-Fi device, under §2.7's limits |
| `NetActivate` known | `ActivateConnection(profile, device, ap or "/")`; open and unknown: `AddAndActivateConnection(settings, device, ap)` with the settings of N7 and no `802-11-wireless-security` |
| `NetConnectSecret` | `AddAndActivateConnection` with `key-mgmt` from `classify` and `psk` (or `wep-key0`) borrowed from the `Secret` |
| `NetConnectHidden` | the same, with `802-11-wireless.hidden = true` and the specific object `"/"` |
| `NetDisconnect` | `Device.Disconnect()` (an activating connection: the same) |
| `NetForget` | `Settings.Connection.Delete()` |
| `NetSetAutoconnect` | `GetSettings`, set `connection.autoconnect`, `Settings.Connection.Update` (verify in the fixture and on hardware that a stored PSK survives; fallback `Update2` or a `GetSecrets` merge, §9) |
| `NetSetAirplane` | `rfkill`: write `RFKILL_OP_CHANGE_ALL` for WLAN, Bluetooth, WWAN |

`connection.permissions` is left empty (system-wide profile, NM stores the secret in its own
root-owned file); `connection.id` is the SSID; `uuid` is random; `autoconnect = true`;
`autoconnect-priority` untouched. **A profile created by an attempt that fails for good
(`NoSecrets`, `WrongPassword`, user cancel) before ever reaching `Activated` is deleted**, as KDE
does, so a half-made profile never autoconnects and prompts forever; `SsidNotFound` and DHCP failures
keep it (the password was right). `D-Bus` calls are **non-interactive** (no
`AllowInteractiveAuthorization`): a polkit "challenge" becomes `Failure::Denied` and the row says
"Not allowed", consistent with the power service (A19).

**Failure reporting.** The service follows each `Device.StateChanged(new, old, reason)` and the
active connection's `StateChanged`. A transition to `Failed` (120), or an activation that ends
`Deactivated` without ever having been `Activated` and with a reason other than `UserRequested`,
sets `NetRow.failure` and sends **one** `Event::NetAttemptFailed`. The mapping: `NoSecrets` (7) with a
password we supplied or an agent prompt that timed out/was cancelled -> `WrongPassword` / `NoSecrets`;
8..11 after a supplied password -> `WrongPassword`; 53 -> `SsidNotFound`; 15..17 -> `Dhcp`; 4..6 ->
`Config`; 40 -> `CableUnplugged`; the rest `Other(reason)`. The text shown for each is Skarn's
(`strings.rs`), in our own words.

### 2.4 The helper: the bluetooth service

**Start.** As above for `org.bluez`; `hardware` is true if BlueZ lists an adapter **or**
`/sys/class/bluetooth/hci*` exists (read-only; a seam `SKARN_PANEL_BT_SYSFS` overrides the directory),
so a machine whose daemon is stopped still shows the button and the "service not running" message.
**BlueZ appears:** `GetManagedObjects()` on `/`, signal streams as for NM, then the agent (§2.5) and,
if `Watch` has the Bluetooth bit, discovery. **BlueZ disappears:** cache dropped, empty snapshot,
`Unavailable { NotRunning }`, prompts removed.

**The model** publishes `BtAdapter` for each `Adapter1` and `BtDevice` per the filter of §2.2.2, with:
`kind` from `Class` (major class and minor bits, [N§A.6]) else `Appearance >> 6`, headsets and
headphones by minor class; `profiles` from the UUID list (A2DP sink/source, HSP/HFP, HID, PANU/NAP,
OBEX FTP/OPP); `battery` from the `Battery1` object whose path is under the device or whose `Device`
property names it; `name` = `Alias`; `named` per §2.6.3.

**Requests** (each a task with a per-device guard, errors mapped to `BtFailure`, one
`Event::BtAttemptFailed` per failed attempt):

| Request | BlueZ call |
|---|---|
| `BtSetPowered{on}` | `Properties.Set(Adapter1, Powered, on)` on every adapter; on `true`, first clear a soft rfkill block (`/dev/rfkill`, WRITE `RFKILL_OP_CHANGE` for the Bluetooth type) then power; on `false`, power off |
| `BtScan{true}` | (re)start the discovery session (clears `scan_capped`) |
| `BtConnect` | `Device1.Connect()`; **an unpaired device is paired first**, so the Pair button and the Connect button of a nearby device are the same code path |
| `BtPair` | stop discovery on that adapter, `Device1.Pair()` (a long call, up to the agent timeout), then on success `Trusted = true` and `Connect()` (the wizard's order); progress is `BtDevice.op = Pairing` and `BtPrompt` objects |
| `BtCancelPairing` | `Device1.CancelPairing()` |
| `BtDisconnect` | `Device1.Disconnect()` |
| `BtForget` | `Adapter1.RemoveDevice(path)` (the UI asks for a confirmation first, as KDE does) |
| `BtSetTrusted` | `Properties.Set(Device1, Trusted, b)` |

`Connect`/`Pair` use a generous per-call timeout (60 s for `Pair`, 30 s for `Connect`, matching what
BlueZ itself waits) so an unresponsive device cannot hold a task forever; `Disconnect()` is also how
a pending `Connect` is cancelled.

### 2.5 Agents and how a prompt crosses the link

Both agents are objects the helper exports on the system bus; each prompt is **one held method call**.

```
bluetoothd                helper (bluetooth/agent.rs)             Skarn (core, UI)                    user
   | RequestConfirmation(dev, 123456) |                                 |                               |
   |--------------------------------->| create BtPrompt{Confirm}, id=7  |                               |
   |                                  |--- Upsert BtPrompt(7) + Done -->| replica -> popup shows code   |
   |                                  |                                 |------------ "123 456" ------->|
   |                                  |                                 |<----------- [Pair] -----------|
   |                                  |<-- Req::PromptDecision{Bt(7), accept} (reply Ok at once)         |
   |<-- method return (empty) --------| Remove BtPrompt(7) + Done ----->| prompt gone                   |
   |                                  |   (timeout 55 s: reply Rejected, remove the prompt)             |
   | Cancel()                         | reply nothing, remove prompt immediately                         |
```

* **Timeouts.** The helper replies and removes the prompt itself after **55 s** (BlueZ gives up
  after 60 s) for Bluetooth and **100 s** for NetworkManager secrets. `expires_in_s` lets the UI
  show a quiet "waiting" hint; it does not count down visibly (no per-second repaint).
* **Queueing.** One prompt is shown at a time; at most 3 more are queued per service; a new request
  from the same device replaces the old (the old is answered `Canceled`); anything beyond the queue is
  rejected at once. **While the session is locked** every incoming Bluetooth prompt that is not part of
  a pairing the user started is rejected immediately, and every NM secret request is answered
  `UserCanceled`/`NoSecrets` (no pairing and no password entry on a locked screen).
* **Capabilities.** Bluetooth: `KeyboardDisplay` (the desktop has both a keyboard and a display, so
  numeric comparison, passkey entry in either direction and PIN entry all work; BlueZ's own default
  for the empty string); if BlueZ refuses it (`InvalidArguments`), `DisplayYesNo`. After
  `RegisterAgent` the helper calls `RequestDefaultAgent` so remote-initiated pairing reaches us
  (`[panel.bluetooth] agent = false` skips both and leaves it to another program). `Release()`
  (bluetoothd unregistered us) re-registers after the next `NameOwnerChanged`.
* **NetworkManager secrets.** Registered with `RegisterWithCapabilities(id, 0)` (id
  `org.skarn.panel.secret-agent`: D-Bus-name rules without `:`, characters `[A-Za-z0-9_.-]`, 3 to 255
  long, one agent per user session per identifier; no VPN hints), at
  `/org/freedesktop/NetworkManager/SecretAgent`. `GetSecrets` decision, from the flags (N10):
  without `ALLOW_INTERACTION` and without `REQUEST_NEW` -> error `NoSecrets` (NM tries other
  agents, then fails the activation without a prompt: autoconnect never asks); `802-11-wireless-security`
  (psk, wep-key0..3, leap-password) and `802-1x` (password, private-key password, identity when
  asked) -> a `NetPrompt` and the held call; any other setting (VPN, GSM, ...) -> error `NoSecrets`
  at once. The reply contains **only** the requested secrets: `{ setting: { psk: <value> } }`.
  `CancelGetSecrets` removes the prompt and answers `AgentCanceled`. `SaveSecrets` and
  `DeleteSecrets` are acknowledged with an empty reply and **store nothing**: Skarn has no store (ND8);
  secrets Skarn created are system-owned (flags 0) so NM keeps them itself, and an agent-owned secret
  made by another tool will simply be asked for again.
* **Wrong password (the whole sequence).** The user typed a password; `NetConnectSecret` ->
  `AddAndActivateConnection` (psk in the dictionary) -> row `Activating` -> the handshake fails ->
  NM calls `GetSecrets(..., REQUEST_NEW | ALLOW_INTERACTION)` -> `NetPrompt { retry: true }` -> the
  row's password field reappears with "Wrong password, try again" -> `PromptSecret` -> the reply goes
  to NM, which retries. Three failures (NM's own limit) or a cancel end it: device `Failed` /
  `NoSecrets`, the new profile is deleted, `Event::NetAttemptFailed { WrongPassword }`.

### 2.6 Models, sorting, grouping and filters (the comparators)

Skarn owns the order. All three functions are pure (`src/panel/network/sort.rs`,
`src/panel/bluetooth/sort.rs`), take the replicated structs, and are specified here as pseudo-code
**and** as the unit-test table in §5.1. `Less` means "above".

#### 2.6.1 Network rows (KDE's N3-N4)

```text
visible(row)      = row.kind == Wired && (row.device state != Unmanaged)          // ethernet rows always show (§1.4)
                 || row.kind == Wifi && (row.in_range || row.conn != Idle || (row.known && row.hidden))
                 // a saved network that is out of range is hidden here; it shows on the "Saved networks" page
section(row)      = if row.conn in {Activating, Activated, Deactivating} { Connected } else { Available }
type_rank(row)    = if Wired { 0 } else { 1 }
compare(a, b):
  1. a.conn == Activated          first                       (Activated before everything)
  2. state_rank: Activating 0, Deactivating 1, Idle 2         (lower first)  [KDE: higher state number ranks lower]
  3. a.known.is_some()            first                       (known before unknown)
  4. type_rank                    ascending                   (wired above wifi)
  5. known.last_used              descending (None last)      (most recently used first)
  6. signal                       descending                  (stronger first)
  7. name.to_lowercase()          ascending, then name        (locale-aware in the UI: compare on a collation key)
  8. row.id                       ascending                   (total order: no flicker between equal rows)
display_name(row) = row.name, plus " (iface)" when another visible row has the same name on another device
```

Dynamic updates follow KDE's **delay rule**: while a row is expanded or being edited (password field,
details), Skarn applies replica changes to what the popup draws only when it collapses, except that
the expanded row's own data keeps updating; scans and discovery continue regardless. A row that
**appears** while the pointer is over the list is inserted at its sorted place (no animation in v1).

#### 2.6.2 Bluetooth: two lists

```text
paired_visible(d)  = (d.paired || d.connected) && !d.blocked
paired_compare(a, b):  1. connected first   2. alias ascending (collation key, case-insensitive)   3. address
nearby_visible(d)  = !d.paired && !d.connected && !d.blocked && adapter(d).powered
                     && (hide_unnamed ? d.named : true)                         // [panel.bluetooth] hide_unnamed, default false
nearby_compare(a, b):
  1. a.named           first        (named devices on top; unnamed, i.e. MAC-only ones, below)
  2. rssi              descending   (None last: out of reach goes lowest)
  3. alias             ascending
  4. address
section(d) = Connected | Paired | Nearby;  within Nearby a thin divider "Unnamed devices (n)" precedes the first unnamed one
duplicate address on two adapters: title gets " - hciN" (B3)
```

Two identical devices never swap places because of RSSI noise: BlueZ imposes an RSSI delta threshold
during discovery, so updates are sparse, and the helper additionally publishes a device again for an
RSSI change only when it moves by at least 5 dB.

#### 2.6.3 "Named"

BlueZ's `Alias` always exists: it falls back to `Name`, then to the address with dashes. The helper
computes `named = Name present and non-empty || Alias != address.replace(':', '-')` (KDE's wizard
tests the second half; its filter the first). The test cases are in §5.1.

### 2.7 When scanning and discovery run

| Thing | Starts | Repeats | Stops | Never |
|---|---|---|---|---|
| **Wi-Fi scan** (`RequestScan`) | the popup opens (`WatchSet::NETWORK`) and the radio is on | every `scan_seconds` (default 10; NM refuses sooner: the helper rate-limits to **no sooner than 10 s after the later of `LastScan` and its own last request**, reschedules the remainder, retries a failed request after 2 s) | the popup closes, the session locks, the radio goes off | while a Wi-Fi device is in `Preparing`..`IpCheck` (scanning while associating disturbs it), or when `scan_seconds = 0` (then only on open and on the rescan button) |
| **Bluetooth discovery** | the popup opens (`WatchSet::BLUETOOTH`), an adapter is powered and not rfkill-blocked: `StartDiscovery()` on the **first powered adapter** (KDE's "usable adapter"); no discovery filter, so BlueZ's RSSI throttling applies | none: one session | the popup closes (after **1.5 s**, so a quick re-open does not restart it), a pairing starts on that adapter (the wizard does the same), the adapter powers off, the session locks, **10 minutes** pass (`scan_capped`, "Scan again" button), the helper stops or restarts | an unpowered or blocked adapter; any session the helper did not start (`Discovering` set by another client is never stopped by us) |

BlueZ ties a discovery session to the **D-Bus connection** that started it, so a crashed helper
cannot leave discovery on; the helper also calls `StopDiscovery()` on shutdown, on `Watch` clearing
and when BlueZ's `Discovering` is seen true while no bit is set. Unpaired devices **disappear from the
list 45 s after they were last seen** (an RSSI update, an `InterfacesAdded`, a manufacturer-data
change); BlueZ itself would keep them for about three minutes.

### 2.8 The UI

#### 2.8.1 The bar

Two new items, **Network** then **Bluetooth**, between the bell and the volume button (`Slot::Network`,
`Slot::Bluetooth`; right group; each `BarItem::Fixed(46)`; a button hidden by `show_in_bar` takes no
room). Glyphs are Nerd Font (Material Design set), chosen by state and drawn like the mixer's: a
glyph, no caption.

| Button | Glyph states | Overlay |
|---|---|---|
| Network | wired connected; Wi-Fi connected by signal bucket (none, 1-4); Wi-Fi connecting (pulsing between buckets, only while the bar repaints for other reasons: no timer); Wi-Fi on but disconnected; Wi-Fi off; airplane; no NetworkManager / unavailable | a small `!` (neutral colour) for connectivity `Limited`/`Portal`; `negative` dot when the last attempt failed and the popup is closed |
| Bluetooth | off; on; connected (count 1..9 as a caption, optional); unavailable | an accent dot when a prompt waits |

* **Tooltip** (the kit's tooltip, 400 ms): Network: first line "Network", then one line per active
  connection ("Wi-Fi: HomeNet, 86%", "Ethernet: eno1, 1 Gbit/s"), "No connection", "Airplane mode", "Wi-Fi is off";
  last line the hint "Middle-click: turn Wi-Fi off/on". Bluetooth: "Bluetooth", "Off", "No adapter",
  "N devices connected" with a bullet and battery per device (KDE B6), hint "Middle-click: turn Bluetooth off/on".
  A pending prompt is the tooltip's first line.
* **Clicks.** Left toggles the popup; **middle** toggles the radio (Wi-Fi radio / Bluetooth power),
  as KDE; no wheel action.
* **Actions and keys.** `panel-toggle network`, `panel-toggle bluetooth` (IPC and `[binds]`; no
  default chord, like the control centre).
* **Visibility** (`show_in_bar = "auto" | "always" | "never"`, §3): Network `auto` = shown whenever
  `[panel.network] enable` is on (it carries the message when NM is missing); Bluetooth `auto` = shown when
  BlueZ owns its name, **or** an adapter exists in sysfs, **or** `/dev/rfkill` lists a Bluetooth
  switch, so the user's machine (an `hci0`) always has the button and a stopped daemon shows the
  message, while a desktop with no Bluetooth hardware has no icon. The popup opens by `panel-toggle`
  even when the button is hidden.

#### 2.8.2 The Network popup (400 px wide, up to 560 px high, above its button)

```
+-----------------------------------------------------------+
| [Wi-Fi (o-)]  [Airplane]                  [rescan] [settings] |  header, 44 px
+-----------------------------------------------------------+
| ! You need to log in to this network            [ Log in ]  |  only for Portal / Limited
| Connected                                                   |
| [eth] Wired connection 1   Connected, 1 Gbit/s  [Disconnect]|
| [|||#] HomeNet             Connected, 866 Mbit/s [Disconnect]|
|     IPv4 192.168.1.23/24      Gateway 192.168.1.1           |  expanded details
|     DNS 192.168.1.1   Speed 866 Mbit/s   5 GHz, channel 36  |
|     [o- Connect automatically]               [ Forget ]     |
| Available                                                   |
| [||_#] Cafe          Last used yesterday        [Connect]   |  known first (N4)
| [|__#] Neighbour     WPA2                       [Connect]   |  then unknown by signal
| [|___] Guest         Open                       [Connect]   |  # = lock (secured)
+-----------------------------------------------------------+
| Connect to hidden network...        Saved networks...       |  footer
+-----------------------------------------------------------+
```

* **Row** (the kit's `list_row`, 52 px): icon (signal glyph, lock overlay), title, subtitle, the
  default action button at the right (Connect, Disconnect, "Cancel" while activating), a spinner
  while `Activating`. A click on the row (not the button) expands or collapses the details; the
  button and the Enter key do the default action; Right expands, Left collapses.
* **Subtitle** (our wording): `Activating` -> the device state in words (Connecting, Authenticating,
  Getting an address); `Activated` -> "Connected · <link rate>"; failed -> the failure text in the
  `negative` colour ("Wrong password", "Network not found", "No address from the router", ...);
  known idle -> "Last used ..." (minutes/hours/yesterday/date) or "Never used"; unknown -> the security
  name ("Open", "WPA2", "WPA3", "WEP (insecure)", "Enterprise").
* **First connection to a secured unknown network:** Connect expands the row into a **password
  field** (the kit's `secret_entry`, masked; validation WPA 8..=63 characters or 64 hex digits, WEP 5/13
  characters or 10/26 hex; a hint line under the field says what is wrong; the Connect button is
  disabled until valid); Enter or Connect sends `ToHelper::NetConnectSecret` (via the **secret outbox**,
  §4.2; never an `Intent`). While the field is open the list is frozen (N5's delay rule).
* **Agent prompts** (`NetPrompt`): rendered **in the row** named by `NetPrompt.row` when the popup is
  open ("Wrong password, try again", the same field, Cancel). When the popup is closed the popup opens
  itself (if no other popup is open; else the button's dot lights and the prompt waits there for
  the click), with `KeyboardMode::OnClick` so that it can never swallow keystrokes meant for another
  window.
* **Connect to hidden network...** opens an inline form in place of the list: SSID field, security
  dropdown (Open, WPA/WPA2 Personal, WPA3 Personal), password field (not for Open), Connect / Back.
* **Saved networks...** is a second page of the popup (back button, `Alt+Left`): every Wi-Fi profile
  (in range or not), sorted by last use, each with its "Connect automatically" switch and a Forget
  button (inline confirm). This is where an out-of-range network is forgotten.
* **Ethernet.** One row per ethernet device: title = the profile's name or the interface; subtitle =
  `Cable unplugged` (carrier false, no activation), `Connected · 1 Gbit/s`, or the failure; details: IPv4, gateway,
  DNS, speed, MAC. Disconnect/Connect works like Wi-Fi's. No password concept.
* **States** (the list area shows exactly one message when it would be empty, in the kit's placeholder
  style: glyph, headline, one explanatory line, optional action):

| State | Headline / line / action |
|---|---|
| NetworkManager not installed | "NetworkManager is not installed" / "Install NetworkManager and enable it: `systemctl enable --now NetworkManager`" / [Copy command] |
| not running | "NetworkManager is not running" / "Start it with `systemctl enable --now NetworkManager`." / [Copy command] |
| no system bus | "No system D-Bus" / "The panel cannot reach the system bus." |
| Wi-Fi off | "Wi-Fi is off" / (hardware switch: "Turned off by a hardware switch") / [Turn on] (disabled when hardware-off) |
| airplane | "Airplane mode is on" / "Turn it off to use Wi-Fi and Bluetooth." / [Turn off] |
| no Wi-Fi device | the Wi-Fi switch is hidden; Ethernet rows only |
| scanning, empty | "Looking for Wi-Fi networks…" |
| nothing available | "No networks found" / [Rescan] |
| helper restarting (`stale`) | rows dimmed, every control disabled (as the tray and the mixer) |
| secret agent not registered | a one-line warning under the header: "Password prompts are handled by another program" (`Refused`) / "Password prompts are off" (`Disabled`); first connections to secured networks still work (ND5) |
| permission refused | the row: "Not allowed" |

#### 2.8.3 The Bluetooth popup (400 px wide, up to 560 px high)

```
+-----------------------------------------------------------+
| [Bluetooth (o-)]                      [Scanning...] [settings]|  header
+-----------------------------------------------------------+
| Connected                                                   |
| (hp) WH-1000XM5   Headphones, 80% battery      [Disconnect] |
| Paired                                                      |
| (kb) MX Keys      Keyboard, 100% battery          [Connect] |
| Nearby devices                                              |  live: only while open
| (sp) JBL Flip 6   Speaker, -62 dBm                   [Pair] |  named, strongest first
| (ph) Pixel 8      Phone, -71 dBm                     [Pair] |
| ---- Unnamed devices (3) -------------------------------- |  MAC-only devices below
| (?)  4C:1A:3D:00:11:22   Unknown, -80 dBm            [Pair] |
+-----------------------------------------------------------+
```

* **Rows** are the same widget as the network's: type glyph (Headset, Headphones, Audio, Keyboard,
  Mouse, Joypad, Tablet, Phone, Computer, Camera, Printer, Wearable, Health, Toy, Peripheral, Unknown),
  title (the alias; a MAC-only device shows the address), subtitle `type · battery · signal`, default
  button (Connect, Disconnect, Pair), spinner for `Connecting`/`Disconnecting`/`Pairing`. A device
  row expands to the details (remote name if it differs, address, adapter name and `hciN`, paired,
  trusted with a **Trust** switch, profiles in words) and the action **Forget** (inline
  confirm, paired devices only). Blocking is not offered; blocked devices are hidden (B3).
* **Battery** shows only when BlueZ reports it (`Battery1`), as `NN% battery` with a small bar glyph
  in four steps, plus the tooltip text; never a guess.
* **Pairing UI** (`BtPrompt`): the popup's list is replaced by a **pairing card** headed "Pair with
  <name>": `Confirm` -> the six-digit code in large type with "Make sure this code is shown on <name>",
  [Cancel] [Pair]; `EnterPasskey`/`EnterPin` -> a masked numeric/alphanumeric field with the digit
  limit and "Type the code, then press Enter"; `DisplayPasskey` -> the code with the remote typing
  progress (filled/empty dots from `entered`) and "Type this code on <name>, then press Enter";
  `DisplayPin` -> the PIN and the same line; `Authorize` -> "<name> wants to connect" [Reject]
  [Accept] [Accept and trust]; `AuthorizeService` -> "<name> wants to use <service>" with the same
  buttons. A pairing the user started is `local`; a remote-initiated one carries "<name> wants to
  pair with this computer" instead.
* **Remote-initiated prompts** open the popup as described for the network (no keyboard until a
  click), and the Bluetooth button shows its dot and a first tooltip line. There is **no modal
  dialog and no keyboard grab for Bluetooth, ever**: a nearby device could otherwise inject
  Enter into whatever the user is typing.
* **Scanning indicator**: the header shows a quiet "Scanning…" with a spinner while the helper holds a
  session, "Scan stopped" with [Scan again] after the cap; nothing is drawn per second.
* **States:**

| State | Headline / line / action |
|---|---|
| BlueZ not installed | "Bluetooth is not installed" / "Install BlueZ (the `bluez` and `bluez-utils` packages), then run `systemctl enable --now bluetooth`." / [Copy command] |
| not running | "The Bluetooth service is not running" / "Start it with `systemctl enable --now bluetooth`." / [Copy command] |
| no adapter | "No Bluetooth adapter found" / "Check that the adapter is plugged in and its driver loaded." |
| hardware-blocked | "Bluetooth is turned off by a hardware switch" (switch disabled) |
| soft-blocked / powered off | "Bluetooth is off" / [Turn on] (unblocks, then powers) |
| powered, nothing paired | "No devices paired" / "Nearby devices appear below." (the nearby list still shows) |
| nothing nearby | under "Nearby devices": "No devices found yet" while scanning |
| helper restarting | dimmed, controls disabled |
| agent not registered | a line under the header: "Pairing requests are handled by another program" |

#### 2.8.4 Keyboard, focus and accessibility

* The popup takes the keyboard on open (`OnOpen`), unless it was opened by a prompt (`OnClick`).
  Initial focus: the switch. **Tab** order: switch, extra header buttons, the list (one focus stop,
  `VirtualList`), footer buttons. In the list: Up/Down move, **Enter** = the default action, Right/Left
  expand/collapse, `Delete` = Forget (opens the inline confirm), `Menu`/`Shift+F10` = no menu in v1.
  **Esc** closes, in order: an open password field or confirm, the expanded row, the sub page, the popup
  (and then the keyboard returns as for every popup).
* A password field's Enter submits when valid; the field is zeroed on submit, on cancel, on close, and
  after **30 s** without a key (the polkit dialog's rule, `IDLE_CLEAR`).
* **Anchors** (the test seam): `network`, `network:row:<id>`, `network:row:<id>:action`,
  `network:switch`, `network:rescan`, `network:hidden`, `network:saved`, `network:prompt:field`, `bluetooth`,
  `bluetooth:row:<id>`, `bluetooth:row:<id>:action`, `bluetooth:switch`, `bluetooth:scan`,
  `bluetooth:prompt:accept`, ... with `state` strings (`open`, `busy`, `failed`, `connected`, `stale`) so
  the headless suite and the `panel-layout` verb can read what the user sees.
* **States are never colour-only**: signal is a bucketed glyph and the percent is in the tooltip, secured
  is a lock glyph and the word in the subtitle, failure is text plus the `negative` colour, connected
  is the section name and the subtitle, busy is a spinner and the word "Connecting". Contrast follows
  the theme tokens; `panel_negative` and `panel_neutral` are never the only carrier.

#### 2.8.5 Idle cost

Nothing runs while the popups are closed: no timers, no helper polling, no D-Bus signal traffic
beyond the two cached streams (a Wi-Fi AP list changes are coalesced in the helper and published only
past the hysteresis). Open, the popup repaints on batches of changes (a scan every 10 s, a device
appearing), never per frame; spinners are the only animation and stop when nothing is busy.

#### 2.8.6 Notifications

When an attempt fails while the popup is closed, Skarn raises one notification through its own
`notify` path (as "Locking is unavailable" does): app "Skarn", title "Could not connect to <name>",
body from the failure text, normal urgency; at most one per kind per 5 s. While the popup is open the
row says it and nothing else does. Successful connections raise nothing (KDE raises none).

### 2.9 Why not the control centre

Considered and rejected for the quick toggles: the control centre (560 px, four read-only cards,
opened rarely) would need new tiles whose popups duplicate the lists; KDE's own model (a tray
applet per radio) is what the user asked to match; and the bar's tooltips and middle-click already
give one-gesture toggles. A compact "quick toggles" row in the control centre can be added later
without touching this design (§7).

---
## 3. Configuration

Two new tables, in the S2 style (`deny_unknown_fields`, validated, applied on reload; `docs/PANEL.md`
"Configuration" gets two sections, `config.example.toml` the keys with their defaults, and
`skarn --check-config` reports what it finds). Only the first four keys of each table reach the
helper (`PanelHelperConfig { network: Option<NetworkSettings>, bluetooth: Option<BluetoothSettings> }`,
`None` = the table's `enable = false`); `show_in_bar`, `hide_unnamed` and `settings_command` stay in
Skarn (the toast timings are the precedent).

### 3.1 `[panel.network]`

| Key | Default | Meaning |
|-----|---------|---------|
| `enable` | `true` | be NetworkManager's client and secret agent and show the Network button; `false` shows no button, makes no D-Bus call and registers no agent. Applies on reload |
| `show_in_bar` | `"auto"` | `"auto"`, `"always"` or `"never"`. `auto` and `always` both show it while `enable` is on (the popup carries the "NetworkManager is not running" message); `never` hides the button, `panel-toggle network` still opens the popup |
| `scan_seconds` | `10` | how often the popup, while open, asks for a Wi-Fi scan: 10 to 120, or 0 for "only when it opens and on the rescan button" (NetworkManager refuses scans closer than 10 s; scanning briefly disturbs a connected radio) |
| `agent` | `true` | register as NetworkManager's secret agent (the password prompts for wrong or missing secrets); `false` leaves it to nm-applet or another agent. Applies on reload |
| `settings_command` | `""` | shell words that run the "Network settings" button (`"nm-connection-editor"`); `""` = `nm-connection-editor` when installed, else the button is hidden |

### 3.2 `[panel.bluetooth]`

| Key | Default | Meaning |
|-----|---------|---------|
| `enable` | `true` | be BlueZ's client and pairing agent and show the Bluetooth button; `false`: nothing is called or registered |
| `show_in_bar` | `"auto"` | `"auto"`: shown when BlueZ is on the bus, or an adapter exists in sysfs, or rfkill lists a Bluetooth switch; `"always"`; `"never"` |
| `agent` | `true` | register the pairing agent and ask to be the default one (so a phone's pairing request reaches the panel); `false` leaves it to another program (Blueman) |
| `scan_timeout_seconds` | `600` | the most one open popup scans for devices: 30 to 3600, or 0 for "until the popup closes"; then "Scan again" |
| `hide_unnamed` | `false` | `true` hides devices BlueZ shows only as an address (KDE's default); `false` lists them below the named ones |

### 3.3 The settings inventory (`settings/src/fields.toml`)

Every key needs an entry (a test fails otherwise); page `"Panel"`, source `"src/panel/config.rs"`.
Written out so the implementer only pastes them (they go after `panel.mixer` and `panel.tray`,
alphabetical by path as the file is):

```toml
[[field]]
path = ["panel", "bluetooth", "agent"]
kind = "bool"
page = "Panel"
label = "Agent"
help = "Register the panel's Bluetooth pairing agent and ask to be the default one, so a pairing request from a phone or a keyboard reaches the Bluetooth popup. false leaves pairing to another program (Blueman, bluetoothctl's agent)."
sample = "true"
source = "src/panel/config.rs"
default = "true"

[[field]]
path = ["panel", "bluetooth", "enable"]
kind = "bool"
page = "Panel"
label = "Enable"
help = "Show the Bluetooth button and talk to BlueZ (bluetoothd). false calls and registers nothing."
sample = "true"
source = "src/panel/config.rs"
default = "true"

[[field]]
path = ["panel", "bluetooth", "hide_unnamed"]
kind = "bool"
page = "Panel"
label = "Hide unnamed"
help = "Devices BlueZ knows only by their address (no name) are listed below the named ones in the nearby list; true hides them (KDE's default)."
sample = "false"
source = "src/panel/config.rs"
default = "false"

[[field]]
path = ["panel", "bluetooth", "scan_timeout_seconds"]
kind = "integer"
page = "Panel"
label = "Scan timeout"
help = "The longest one open Bluetooth popup scans for devices, 30 ... 3600 seconds; 0 scans until the popup closes. Scanning always stops when the popup closes, the session locks or a pairing starts."
sample = "600"
source = "src/panel/config.rs"
default = "600"
min = 0
max = 3600

[[field]]
path = ["panel", "bluetooth", "show_in_bar"]
kind = "enum"
page = "Panel"
label = "Show in bar"
help = "\"auto\": the button shows when BlueZ is running, an adapter exists or rfkill lists a Bluetooth switch; \"always\"; \"never\" (panel-toggle bluetooth still opens the popup)."
sample = "\"auto\""
source = "src/panel/config.rs"
default = "\"auto\""
choices = ["auto", "always", "never"]

[[field]]
path = ["panel", "network", "agent"]
kind = "bool"
page = "Panel"
label = "Agent"
help = "Register as NetworkManager's secret agent, which asks for a Wi-Fi password again after a wrong one and for 802.1X secrets. false leaves it to nm-applet or another agent; the first connection to a secured network still works."
sample = "true"
source = "src/panel/config.rs"
default = "true"

[[field]]
path = ["panel", "network", "enable"]
kind = "bool"
page = "Panel"
label = "Enable"
help = "Show the Network button and talk to NetworkManager. false calls and registers nothing."
sample = "true"
source = "src/panel/config.rs"
default = "true"

[[field]]
path = ["panel", "network", "scan_seconds"]
kind = "integer"
page = "Panel"
label = "Scan seconds"
help = "How often the open Network popup asks for a Wi-Fi scan, 10 ... 120 seconds; 0 scans only when the popup opens and on the rescan button. Scanning briefly disturbs a connected radio."
sample = "10"
source = "src/panel/config.rs"
default = "10"
min = 0
max = 120

[[field]]
path = ["panel", "network", "settings_command"]
kind = "string"
page = "Panel"
label = "Settings command"
help = "What the Network popup's settings button runs, as shell words (\"nm-connection-editor\"). \"\" = nm-connection-editor when it is installed; the button is hidden when it is not."
sample = "\"\""
source = "src/panel/config.rs"
default = "\"\""

[[field]]
path = ["panel", "network", "show_in_bar"]
kind = "enum"
page = "Panel"
label = "Show in bar"
help = "\"auto\" and \"always\" show the button; \"never\" hides it (panel-toggle network still opens the popup)."
sample = "\"auto\""
source = "src/panel/config.rs"
default = "\"auto\""
choices = ["auto", "always", "never"]
```

`config.example.toml` gets the two tables with these defaults and one-line comments; `docs/PANEL.md`
gets the two configuration sections, the two button descriptions and the two actions' names in the
`panel-toggle` list. Other additions the packages must make, listed so none is forgotten: the
`PanelKind::Network` / `PanelKind::Bluetooth` effects kinds (`[panel.effects.network]`,
`[panel.effects.bluetooth]`; they join the `popups` group, so the documented list of "the first eight
popups" changes), the `panel-toggle` argument names in `ipc/src/action.rs` and `docs/IPC.md`, the
seams in the `PANEL.md` table (`SKARN_PANEL_RFKILL`, `SKARN_PANEL_BT_SYSFS`), and the
`--check-config` notes (a `bluetooth.service` that is not running while `[panel.bluetooth] enable`
is on is **a note, never an error**, and the same for NetworkManager).

---

## 4. Sandbox, secrets and failure handling

### 4.1 The helper's sandbox and permissions

* **The system bus is already reachable.** `panel-helper/src/sandbox.rs` handles only write-type
  Landlock rights and `Execute`; it does not handle connecting to Unix sockets (no `ResolveUnix`), so
  `/run/dbus/system_bus_socket` works, as the logind services already prove. `Buses.system` connects
  once at start. **No new Landlock rule is needed for D-Bus.**
* **`/dev/rfkill` must become writable** (the rfkill write is Bluetooth's soft-unblock and airplane
  mode): `Plan::new` adds `/dev/rfkill` next to `/dev/null` and the `/dev/nvidia*` devices, and the
  `SKARN_PANEL_RFKILL` seam path when set. On this machine the device is `crw-rw-r-- root:rfkill`
  with an ACL for the session user (logind's `uaccess`), so no group membership is needed; where
  it is not writable, the airplane button is hidden and the Bluetooth switch can only power the
  adapter. Reading `/dev/rfkill` and `/sys/class/bluetooth` is unrestricted (reads are not handled).
  A test in `sandbox.rs` (`the_plan_allows_rfkill`) and in `tests/sandbox.rs` (a write to the seam
  file succeeds, one beside it fails) covers it.
* **No new execute rights**: the "Network settings" program is started by **Skarn** through its
  launch path (with an activation token, like the launcher), never by the helper.
* **There is no seccomp filter** in the helper today (the brief assumed one; `sandbox.rs` is
  Landlock plus `no_new_privs` only). This design adds none.
* **Hardening to add (package NB.0, secrets):** the panel helper does not call
  `PR_SET_DUMPABLE 0` or `RLIMIT_CORE 0` (skarn-auth does, `auth/src/harden.rs`). Once the helper holds
  passwords and PINs it should: make `main` set both on the main thread before the runtime, as the
  sandbox does, and a test checks `/proc/self/status`. **Verify before merging** that nothing in Skarn
  reads the helper's `/proc/<pid>/` files that a non-dumpable process hides (`comm` stays readable).
* **polkit.** NetworkManager's own polkit actions (`enable-disable-wifi`, `settings.modify.system`,
  `network-control`) are `yes` for an active local session on the stock policy. The helper calls
  **non-interactively**; a `challenge` answer becomes `Failure::Denied` and "Not allowed" in the row.
  (Interactive authorisation would route through the polkit dialog; it is a possible later step.)
* **The session.** NetworkManager accepts a secret agent only from a process in a logind session of
  an authorised user; the helper is a child of the compositor in that session. `AgentWhy::NoSession` is
  reported when `Register` is refused for that reason.

### 4.2 The secrets policy

**Non-negotiable rules** (each has a test, §5):

1. **Skarn never stores a password, passkey or PIN**: not in `prefs.json`, not in any state file, not
   in the clipboard history, not in the notification history. NetworkManager stores the Wi-Fi
   password (system-owned secret in its own root-owned profile file); BlueZ keeps its own pairing keys.
   `SaveSecrets` and `DeleteSecrets` from NM are acknowledged and ignored.
2. **Never in a log, at any level.** Not `tracing` fields, not `Debug` output, not error strings,
   not the D-Bus message trace. `Secret`'s `Debug` prints `Secret(<redacted>)` and it has no
   `Display` (existing); the dictionaries the settings builder makes are never formatted with
   `{:?}`; the `kind()` of the three secret messages is what links log. The helper's logger has a
   test that runs a whole connect with a recognisable fake password through the fake NM and greps
   the captured output for it.
3. **Never in a command line or environment.** No process is started with a secret; the only
   program started is the settings editor, with no arguments from the network.
4. **In memory:** the popup's field is the kit's `SecretEdit` (a locked, `MADV_DONTDUMP` page that is
   zeroed on drop), its content moves into a `Secret` without a copy (`Secret::from_page`) and goes
   to the helper in a message that never prints; the helper decodes it into a fresh `SecretPage`
   (the link's buffers are zeroed after use), builds the settings with the page's bytes **borrowed**
   (`zvariant::Str` over the slice) and drops the page the moment `AddAndActivateConnection` or the
   `GetSecrets` reply returns. **The unavoidable residue** is the D-Bus message buffer zbus makes
   (and NetworkManager's own memory); it is freed, not zeroed. The helper is therefore made
   non-dumpable (§4.1). The same holds for BlueZ PINs and passkeys (which are short-lived and
   shown on screen anyway, but are still treated as secrets: `PromptSecret`).
5. **The popup's field is a password field:** masked (no reveal button, deliberately: revealing would
   put the text into the text-layout buffers), zeroed on submit, cancel, close, lock and after 30 s
   of no key; the kit's usual input rule applies (the key queue keeps no copy of typed keys).
   **Paste is allowed** (password managers), the clipboard manager already ignores offers that carry
   `x-kde-passwordManagerHint`. Popups **are captured** by screenshots and screen casts
   (docs/PANEL.md), which show only the mask; the Bluetooth confirmation code is visible there, which is
   acceptable for a six-digit code valid for one pairing.
6. **Direction of travel**: Skarn -> helper only, on the private socketpair; the helper -> NM/BlueZ
   only on the system bus, in one reply or one call. Nothing flows back (the replicated state never
   contains a secret: `KnownProfile.secrets_stored` is a boolean).
7. **Wipe on failure paths**: a prompt that times out, is cancelled or whose peer disappears drops its
   page; a `PromptSecret` for a prompt that no longer exists is dropped (page zeroed on drop) with no
   reply and no log of its content.
8. **No retrieval**: there is no "show saved password", no QR code sharing and no `GetSecrets` call
   from the panel to NM (the helper never reads a stored secret).
9. **Locked session**: no prompt is shown and no secret is accepted while locked (§2.5).

**Untrusted strings.** SSIDs and Bluetooth names are chosen by strangers. The helper replaces C0/C1
control characters and Unicode bidirectional overrides and isolates with U+FFFD, truncates names at 64
characters for display (the raw SSID bytes are kept only for connecting), and the UI draws them as
plain text, never as `RichText`.

### 4.3 Failure handling

| Event | What happens |
|---|---|
| no system bus | both services `Unavailable { NoSystemBus }`; the popups say so; nothing retries (as 01 §7.3.1) |
| NetworkManager / bluetoothd not installed | `NotInstalled` (name neither owned nor activatable); message with the package and the enable command; no polling: the helper waits for `NameOwnerChanged` |
| installed, not running | `NotRunning`; message with `systemctl enable --now <unit>`; the helper **never starts it** (KDE's `startService()` is deliberately not copied) |
| the daemon **restarts** while connected | `NameOwnerChanged` (old owner gone): drop the cache, publish an empty snapshot with `NotRunning`, drop prompts and held calls; when the name returns: `GetManagedObjects`, re-register the agent, re-assert discovery if the popup is open; the UI dims during the gap (`stale`) |
| the helper crashes or restarts | supervised as every service (S2 §7.2); BlueZ ends our discovery session with our connection; on the new helper's `Hello`, Skarn re-sends `Watch`, which restarts a scan; pending prompts are gone (NM/BlueZ cancel them with the dead connection) and Skarn shows no prompt |
| agent registration fails | `Refused` (another agent registered the same id / NM refused: not in a session / BlueZ `AlreadyExists`): retried with back-off 1, 2, 4 ... 30 s while the service lives; the status line in the popup says it; the rest works |
| a call times out (NM 25 s, BlueZ `Connect` 30 s, `Pair` 60 s) | the row/device gets `Timeout`/`ConnectionFailed`, the operation lock is released, one notification as in §2.8.6 |
| `Failure::Busy` | a second request on a row or device with an attempt running is refused; the UI disables the button while `Activating`/`op != Idle` anyway |
| `/dev/rfkill` unreadable or unwritable | `rfkill: Unknown`/`None`; airplane hidden; the Bluetooth switch only powers the adapter and says "Blocked by rfkill" if BlueZ refuses |
| rfkill hard block | switches disabled with "Turned off by a hardware switch" |
| a stale device (BlueZ cache) | not published (§2.7); never an error |
| helper cannot validate what the daemon sent (a missing property, an unexpected type) | the object is skipped with one `warn` per path; never a panic: `model.rs` works on `Option`s |
| a message with a nonsense id | `Failure::Gone` or a dropped secret message; never a protocol error (the link ends only on a malformed message, 01 §4.5) |
| the user presses Connect twice, or Pair on two devices | the second is refused (`Busy`); BlueZ allows one pairing at a time per adapter: a second `Pair` while one runs is queued by the UI as disabled buttons |

---

## 5. Testing plan

The user's standing rules apply everywhere: **no test touches the real system bus, the real network,
the real Bluetooth stack, `/dev/rfkill` or the real `/sys/class/bluetooth`.** D-Bus tests run on a
**private `dbus-daemon`** (`skarn_testkit::PrivateBus::system()`) against **mock `org.bluez` and
`org.freedesktop.NetworkManager` services** in `testkit/`, which refuse to start on the real system
bus (the existing `refuse_real_system_bus` guard, extended to the two new fakes). The two seams for
the files (`SKARN_PANEL_RFKILL`, `SKARN_PANEL_BT_SYSFS`) point at temporary files in every test that
starts a helper.

### 5.1 Unit tests (pure code, no bus)

**Network comparator** (`src/panel/network/sort.rs`; rows are literals; the order is asserted as a list):

| Case | Input rows (name: state, known, signal, last_used, kind) | Expected order |
|---|---|---|
| connected first | A idle known 90; B activated unknown 10 | B, A |
| connecting under connected, above idle | A idle known 90; B activating; C activated | C, B, A |
| activating above deactivating | A deactivating; B activating | B, A |
| known before unknown, even weaker | A unknown 90; B known 20 | B, A |
| wired above wifi when equal | A wifi known 50; B wired known | B, A |
| most recently used first | A known last_used 100; B known last_used 200; C known None | B, A, C |
| stronger first among unknown | A unknown 30; B unknown 80; C unknown 55 | B, C, A |
| name tie-break, case-insensitive | "beta", "Alpha" equal otherwise | Alpha, beta |
| total order | two rows equal in every field | by id, stable under shuffling the input (property test: any permutation sorts the same) |
| visible filter | known out of range (not hidden); known hidden SSID out of range; unknown out of range | first hidden from the list, second shown, third not present |
| section | activating row | Connected |
| duplicate names across devices | same name on wlan0 and wlan1 | both titles get " (iface)" |
| hysteresis (helper) | strength 61 -> 63 -> 66 on an Idle row | only 66 is published (>= 4); 59 -> 61 across a bucket boundary is published |

**Bluetooth comparator** (`src/panel/bluetooth/sort.rs`):

| Case | Input | Expected |
|---|---|---|
| named above unnamed regardless of RSSI | A unnamed -40 dBm; B named -90 dBm | B, A |
| RSSI descending among named | -80, -50, None | -50, -80, None |
| alias then address | equal RSSI "b", "A", same alias different address | A, b, then by address |
| paired list: connected first | A paired; B connected | B, A |
| paired list: alphabetical, case-insensitive | "beta", "Alpha", "ÅÅ" | locale-aware ascending |
| blocked hidden | blocked paired device | not listed anywhere |
| nearby excludes paired and connected | | |
| `hide_unnamed` | one unnamed | hidden only with the key |
| duplicate address on two adapters | | titles with " - hci0" / " - hci1" |
| the divider | named x2, unnamed x3 | divider "Unnamed devices (3)" before the first unnamed one |

**The "named" rule** (`bluetooth/model.rs`): `Name = "Foo"` -> named; `Name` absent, `Alias =
"AA-BB-CC-DD-EE-FF"` for address `AA:BB:CC:DD:EE:FF` -> unnamed; `Name` absent, `Alias = "Kitchen"` (the
user renamed it) -> named; `Name = ""` and dashed alias -> unnamed; lower-case address vs upper-case
alias -> compared case-insensitively.

**Other pure tests:** AP grouping by SSID (empty SSID dropped; strongest or active AP is the
reference; stale `LastSeen` dropped); security classification table (AP flags x device
capabilities -> `WifiSecurity`: open, privacy-only = WEP, RSN PSK = WPA2, RSN PSK+SAE (transition) =
SAE when the device has RSN else WPA2, RSN SAE only = SAE, OWE, EAP, WPA1-only); **the settings dictionary** for
each security (`key-mgmt`, `psk`/`wep-key0`, `autoconnect`, no `permissions`, `mode`, `hidden`, the
SSID as bytes), asserted as a snapshot of the `a{sa{sv}}` and **including that no secret appears in the
`Debug` of the builder's output type**; profile <-> AP matching with BSSID and restricted-MAC
variants; state-reason -> `NetFailure` mapping (all 63 values); BlueZ error -> `BtFailure` mapping
(`Failed` + "Host is down", `NotReady`, `AlreadyConnected` is success, `AuthenticationRejected`, ...);
device-type derivation (Class table, Appearance table); PSK validation (8..=63, 64 hex, WEP 5/13/10/26);
the passkey formatter (zero padding); the prompt queue (one shown, three queued, same-device
replacement, rejection when full, rejection while locked); the 45 s freshness rule on a fake
clock; the scan scheduler (10 s rate limit against `LastScan` and the last request; retry after 2 s;
no scan during activation; stop on close) on a fake clock; discovery start/stop/grace/cap on a fake
clock; the name sanitiser (controls, bidi overrides, truncation, invalid UTF-8 SSID).

### 5.2 Protocol tests (`panel-proto`)

Golden-bytes tests for every appended variant and type (they fail on any reorder); `Validate` tests
at and one past each bound; the replica property ("snapshot + deltas == fresh snapshot") with the new
objects in `core/model.rs`; **`ToHelper` with a `Secret` is not `Clone`** (a compile-fail doc test is
not available; instead a test asserts `PromptSecret`'s `Debug` is `PromptSecret { .. }` without the
content) and a round trip decodes the secret into a locked page; `fuzzing.rs` adds the two new domains'
messages to its corpus (the existing target decodes `ToSkarn`/`ToHelper`; it must keep never panicking
and never leaking a secret into the error text); `testing.rs`'s `Peer` helpers need no change.

### 5.3 The mock services (`testkit/src/bluez.rs`, `testkit/src/networkmanager.rs`)

Both follow `FakeLogind`: a zbus connection on a runtime of its own, **blocking** methods callable from
any thread, calls recorded as text (never a secret), refusing the real bus, going away with its names when
dropped. The probe (§9) showed this works with zbus 5.19 and the testkit's bus; its findings are
built in: **property names must be set explicitly** (`#[zbus(name = "RSSI")]`; zbus PascalCases
`rssi` to `Rssi`), **errors must be `#[derive(zbus::DBusError)]` enums** with
`#[zbus(prefix = "org.bluez.Error")]` / the NM prefixes so error *names* are real, and **ObjectManager
is served at `/`** (BlueZ) and `/org/freedesktop` (NM) so `InterfacesAdded/Removed` come for free.

**`FakeBluez`** (name `org.bluez`):

* Objects: `/org/bluez` (`AgentManager1`), `/org/bluez/hciN` (`Adapter1`: `Powered` rw,
  `Discovering`, `Pairable`, `Alias`, `StartDiscovery`/`StopDiscovery` with **per-caller session
  counting** (discovery ends when the last session ends or the caller's connection drops),
  `RemoveDevice`), `/org/bluez/hciN/dev_XX_XX_XX_XX_XX_XX` (`Device1`: every property of §2.2 incl. an
  absent `Name` and `RSSI`; `Connect`, `Disconnect`, `Pair`, `CancelPairing`; `Trusted` rw), optional
  `Battery1`.
* Test API: `add_adapter(spec)`, `add_device(spec)` (named, unnamed, paired, rssi), `set_rssi(dev, v)`,
  `set_property(...)`, `remove_device(dev)`, `set_powered_externally(adapter, bool)`, `block_rfkill(bool)`
  (rewrites the rfkill seam file and sets `Powered` false), **`stop()` / `start()`** (releases and
  re-requests the name: a bluetoothd restart, the helper's resync trigger), `drop_agent_connection()`,
  `calls()`, `sessions(adapter)` (who holds a discovery session), `discovering(adapter)`.
* **Pairing scripts** (`PairScript`): `JustWorks`, `NumericComparison(passkey)` (calls the registered
  agent's `RequestConfirmation`), `Passkey` (`RequestPasskey`), `PinCode` (`RequestPinCode`),
  `DisplayPasskey { passkey, steps }` (calls `DisplayPasskey` with increasing `entered`),
  `DisplayPin`, `Authorization` (`RequestAuthorization`), `ServiceAuthorization(uuid)` (`AuthorizeService`),
  and `RemoteInitiated(script)` (calls the agent with no `Pair` in flight); each honours **a held-open
  agent call**, a **60 s fake timeout** (configurable to 200 ms for the timeout tests) and a
  `cancel_from_bluetoothd()` that calls the agent's `Cancel()` and fails `Pair` with
  `AuthenticationCanceled`; failures: `fail_connect(error)`, `fail_pair(error)`.
* Fidelity checks (a test of the fake): `GetManagedObjects` matches an adapter + devices; property
  names equal BlueZ's; `StopDiscovery` without a session errors `Failed`; `RegisterAgent` twice errors
  `AlreadyExists`; devices unseen for the (test-set) cache time are removed with `InterfacesRemoved`.

**`FakeNetworkManager`** (name `org.freedesktop.NetworkManager`):

* Objects: `/org/freedesktop/NetworkManager` (`NetworkManager`: `WirelessEnabled` rw,
  `WirelessHardwareEnabled`, `State`, `Connectivity`, `ConnectivityCheckUri`, `ActivateConnection`,
  `AddAndActivateConnection(2)`, `DeactivateConnection`, `GetAllDevices`, `Devices`), the object
  manager at `/org/freedesktop`, `AgentManager` (`Register`, `RegisterWithCapabilities`, `Unregister`,
  the registering **caller recorded**), `Settings` (+ `Settings/N` `Connection`: `GetSettings`,
  `Update`, `Update2`, `Delete`, `GetSecrets`, `Updated`/`Removed`, `Flags`, `Filename`; **secrets kept
  and returned only by `GetSecrets`, and kept across `Update` calls that omit them, with a switch that
  makes the fake drop them to model the opposite behaviour**), `Devices/N` (`Device` + `Device.Wired`
  `Carrier`, `Speed` + `Device.Wireless` `RequestScan`, `AccessPoints`, `ActiveAccessPoint`, `Bitrate`,
  `LastScan`, `WirelessCapabilities`, `StateChanged(new, old, reason)`), `AccessPoint/N`, `ActiveConnection/N`,
  `IP4Config/N`, `IP6Config/N`.
* Test API: `add_ethernet(iface)`, `add_wifi(iface, caps)`, `add_ap(device, ssid, flags, wpa, rsn,
  strength)` (several BSSIDs per SSID, an empty SSID), `set_strength`, `remove_ap`, `age_ap`
  (`LastSeen`), `add_profile(spec)` (autoconnect, timestamp, hidden, secret flags, secrets),
  `set_carrier(device, bool)` (cable unplug and replug: device state `Unavailable` <-> `Disconnected`
  / auto-activation of the wired profile), `set_wifi_radio(bool, hardware: bool)`, `set_connectivity`,
  `set_expected_psk(ssid, psk)`, `fail_next_activation(reason)`, **`stop()` / `start()`** (an NM
  restart), `calls()`, `agent_registrations()`.
* **The activation state machine** (scripted, with a fake clock, so tests are fast): `Activating`
  -> `Preparing` -> `Config` -> (secrets needed? psk missing or `REQUEST_NEW`) -> `NeedAuth` -> calls the
  registered agent's `GetSecrets(connection, path, "802-11-wireless-security", hints, flags)` and
  **waits for the held reply** -> compares the PSK with the expected one -> `IpConfig` -> `Activated`
  (IP config objects appear) or, on mismatch, the **wrong-password sequence**: up to three more
  `GetSecrets(REQUEST_NEW | ALLOW_INTERACTION)` calls, then `Failed` with reason `NoSecrets`; a
  user-cancel error from the agent ends it with `Failed`/`NoSecrets` at once;
  `ActivateConnection` of a profile whose secret is stored goes straight to `Activated`;
  `RequestScan` enforces NM's refusal inside 10 s of `LastScan` (an error the helper must survive) and
  moves `LastScan`; **a scan makes a scripted list of APs appear/vanish** (`script_scan(Vec<ApChange>)`).
* Fidelity checks: the fake's introspection must contain every property and method name of a
  **table we write ourselves** (names and types only, copied from the XML by hand into the test;
  **the NetworkManager XML files are GPL/LGPL and are not copied into the repository**); a second,
  *optional* test compares the fake with `/usr/share/dbus-1/interfaces/org.freedesktop.NetworkManager*.xml`
  when those files exist (it reads files only, never the bus, and skips quietly otherwise); error names
  are real (`org.freedesktop.NetworkManager.SecretAgent.UserCanceled` ...).
* Both fakes get their own `testkit/tests/*.rs` against an in-process zbus client, like
  `tests/logind.rs`.

### 5.4 Helper integration tests (`panel-helper/tests/network.rs`, `bluetooth.rs`)

The helper core runs against a fake Skarn (`skarn_panel_proto::testing::Peer`) with a fake clock, a
`PrivateBus::system()` and the two fakes:

*Network:* (1) start with NM stopped -> `Unavailable { NotRunning }`, start the fake -> a snapshot with
the devices and rows; (2) `NotInstalled` when the fake does not even claim an activatable name (the
test provides a `.service` directory); (3) a scan adds an AP row, strength changes under the
hysteresis publish nothing, over it publish once; (4) `NetActivate` of a known profile calls
`ActivateConnection` with the reference AP; (5) `NetConnectSecret` on a WPA2 AP calls
`AddAndActivateConnection` with `wpa-psk`, the right `psk`, `autoconnect=true`, no `permissions`;
SAE AP -> `sae`; open AP -> no security section; (6) **wrong password**: the fake demands a different PSK
-> `NetPrompt { retry: true }` appears, `PromptSecret` with the right one connects, with a cancel the
row `failure = WrongPassword`/`NoSecrets`, the profile is deleted, one `Event::NetAttemptFailed`;
(7) the agent: `GetSecrets` without `ALLOW_INTERACTION` answers `NoSecrets` without a prompt; a VPN
setting answers `NoSecrets`; `CancelGetSecrets` removes the prompt; the 100 s (fake) timeout answers
and removes; (8) `NetSetAutoconnect` updates the profile and **the stored PSK survives** (run once
with the fake's keep-secrets switch each way: the second documents the fallback); (9) `NetForget`
deletes; (10) Wi-Fi radio `Set`, hardware-off disables; (11) cable unplug/replug updates the Ethernet
row's `carrier`/`conn`; (12) **NM restart** mid-session: empty snapshot, resync, agent re-registered;
(13) hidden connect builds `hidden=true` with specific object `"/"`; (14) scan scheduler: the fake
refuses a second request inside 10 s, the helper does not send it; (15) **the secret never appears in
the captured log** (§4.2 rule 2) nor in `calls()`; (16) a locked session -> `NoSecrets` without a prompt.

*Bluetooth:* (1) BlueZ stopped/not installed states; hci in the sysfs seam but no daemon ->
`hardware = true`; (2) adapters and devices published; unnamed device `named = false`, a renamed
one `named = true`; (3) **discovery**: the `Watch` bit starts one session on the first powered adapter;
clearing it stops it after 1.5 s; re-setting inside 1.5 s keeps the session (one `StartDiscovery` call
in `calls()`); the cap (fake clock 10 min) ends it with `scan_capped`; a helper restart leaves **no
session** (`sessions()` empty after the peer is dropped); (4) devices appearing, RSSI changing (>=5 dB
published, less not), disappearing (45 s fake clock; `InterfacesRemoved`); (5) `BtPair` with each
`PairScript`: Confirm -> `BtPrompt` -> `PromptDecision{accept}` -> paired -> `Trusted` set -> connected;
reject -> `BtFailure::AuthRejected` and one event; passkey/PIN entry via `PromptSecret`; DisplayPasskey
progress updates the same prompt object; Authorization and ServiceAuthorization with accept-and-trust;
(6) **prompt timeout** (fake 55 s) replies and removes; `cancel_from_bluetoothd` removes at once;
(7) remote-initiated prompt while locked is rejected immediately; (8) queue limits; (9) `BtConnect` on
an unpaired device pairs first; failures map (`Host is down`, `NotReady`); (10) `BtForget` calls
`RemoveDevice`; `BtSetTrusted`; (11) power on while rfkill soft-blocked clears the block first;
hard block disables; (12) BlueZ restart: resync, agent re-registered, discovery re-asserted if the
bit is set; (13) the PIN/passkey never in the log.

### 5.5 Skarn in-process tests (`PanelHarness`, `FakeHelper`)

By anchor, with a `FakeHelper` feeding fixture snapshots: the buttons' visibility for each
`show_in_bar`; middle-click sends `NetSetWifi`/`BtSetPowered`; opening sets `WatchSet::NETWORK` /
`BLUETOOTH`, closing clears it; **opening a popup while the other is open replaces it**; every state
of the two tables of §2.8 appears for the matching fixture (service state x object set); the row
order for a fixture equals the comparator's; the delay rule (a row expanded -> a new row is not
inserted until collapse); the password field: invalid input disables Connect, valid input sends
**one** `NetConnectSecret` through the outbox and zeroes the field, the field is zeroed on close, on
lock and after 30 s (fake clock); a `NetPrompt` appears in its row; a prompt while another popup is open
lights the dot and does not open; a prompt arriving with the popup closed opens it with
`KeyboardMode::OnClick` (keys typed elsewhere do not reach it); `PromptDecision` payloads for every
`BtPromptKind`; Esc closes in the order of §2.8.4; failure notification only when the popup is closed
and at most once per 5 s; the tooltips' texts; `panel-toggle network|bluetooth` through the IPC; **the
secret never appears in the harness's recorded `Intent`s** (a test greps their `Debug`).

### 5.6 Kit and preview scenes (`skarn --ui-preview`, `tests/golden/panel/`)

New scenes in `src/panel/preview.rs` fed by new fixtures in `fixtures.rs`; each runs at the three
scales, SDR and HDR, with the damage checks (idle repaint damages nothing, a hover damages the two
rows). Goldens are blessed in a **separate commit** after the PNGs are looked at.

| Scene | Sample state |
|---|---|
| `net-bar` | the bar with the Network and Bluetooth buttons in six states (wired, Wi-Fi 4 bars, connecting, off, airplane, unavailable) |
| `net-popup` | connected Ethernet + Wi-Fi (expanded details), two known, three unknown (one open), signal buckets 1..4, locks |
| `net-popup-password` | an unknown WPA2 row expanded with the empty field; with an invalid short entry (hint, disabled button); retry state "Wrong password" |
| `net-popup-failed` | a row with a failure subtitle; a row activating with a spinner |
| `net-popup-hidden` | the hidden-network form |
| `net-popup-saved` | the Saved networks page with in- and out-of-range profiles |
| `net-empty-*` | one scene per state of the §2.8.2 table (not installed, not running, Wi-Fi off, airplane, scanning, nothing found, stale, agent-refused line, portal bar) |
| `bt-popup` | Connected / Paired / Nearby with named and unnamed devices, batteries, RSSI, every device type glyph |
| `bt-popup-scanning` | the header's scanning indicator; the capped state with "Scan again" |
| `bt-pair-confirm`, `bt-pair-passkey-entry`, `bt-pair-display-passkey`, `bt-pair-pin`, `bt-pair-authorize` | the pairing cards |
| `bt-empty-*` | not installed, not running, no adapter, hardware-blocked, off, nothing paired, nothing nearby, stale, agent-refused line |

### 5.7 Headless end-to-end (`e2e/tests/network_bluetooth.rs`; the suite runs only when the user runs
`make e2e`, not in this package)

Run the panel in a private session with the private system bus and both fakes (the harness already
sets `DBUS_SYSTEM_BUS_ADDRESS` for the fake logind), scenario ids `NB-1`...:

NB-1 Network button and popup open from `panel-toggle network`, rows match the fake; NB-2 connect to a known
network: the fake records `ActivateConnection`, the row turns Connected and moves to the top; NB-3 connect to an
unknown WPA2 network with a typed password (the harness types it as physical input) and the fake
accepts; NB-4 the wrong-password loop and the cancel; NB-5 forget and the autoconnect switch; NB-6 hidden
network; NB-7 Wi-Fi switch and the cable unplug; NB-8 NM stopped/restarted while the popup is open; NB-9 a
scan every `scan_seconds` while open and **none after close** (`calls()` has no `RequestScan` after
the close); NB-10 Bluetooth popup lists adapter devices, named above unnamed; NB-11 **discovery starts when
the popup opens and `sessions()` is empty 2 s after it closes**; NB-12 pair with numeric comparison from the
popup; NB-13 a remote-initiated pairing while the popup is closed lights the dot, opens the popup
without taking keyboard focus (typing into another window is unaffected), accepts on a click;
NB-14 bluetoothd stopped: the message; started: the list returns; NB-15 airplane writes the rfkill seam
file; NB-16 no secret in the helper's log file or in `panel-stats`. The scenarios are written in this
package's follow-up (NET.3, BT.3, DOC); this section fixes their intent.

### 5.8 Never

No test, fake or example calls `StartServiceByName`, `systemctl`, `nmcli`, `bluetoothctl`, `rfkill` or
`nm-connection-editor`; no test reads or writes `/etc/NetworkManager`, `/var/lib/bluetooth` or the real
`/dev/rfkill`; the fakes use fixture SSIDs, fixture addresses and the testkit's `TEST_PASSWORD`
(`skarn-test-password`), never a real password, and a real address is never a literal in a test.

---
## 6. Work packages

Principles: every package is **independently mergeable** (each leaves `main` building, tests green
and the panel working with the new button hidden or inert); two lanes can run in parallel because
**one serial plumbing package does every edit to a file both lanes need** and the lanes then own
disjoint files. This differs from the naive "NET.1 does proto" split on purpose: the proto enums,
the config, the registry, the bar slots and the popup ids are the hot files of both areas, and an
implementer who owns them for one area blocks the other.

```
NB.0 (plumbing, serial) ──┬── NET.1 helper ──┬── NET.2 UI ───────── NET.3 password + agent ──┐
                          │                  └─────────────────────────────┘                │
                          └── BT.1 helper ───┬── BT.2 UI ────────── BT.3 agent + pairing ────┴── NB.9 docs + checklist
```

NET.2 can start from fixtures before NET.1 merges (it only needs NB.0's types and `FakeHelper`), and
BT.2 likewise; NET.3 needs NET.1 and NET.2; BT.3 needs BT.1 and BT.2; NB.9 needs everything.

### NB.0: plumbing (one implementer, small; do it first)

Everything shared, once, with stubs where a lane will fill in:

* `panel-proto`: `src/common.rs` (`Service::{Network, Bluetooth}`, `Domain::{Network, Bluetooth}`,
  `DomainSet::ALL`, `Unavailable::NotRunning`, `WatchSet::{NETWORK, BLUETOOTH}`, `bounds`),
  `src/panel.rs` (all types, `Object`/`ObjectRef`/`Event`/`Req`/`ToHelper` variants of §2.2, `Validate`,
  `WireMessage::kind`, **`ToHelper` loses `Clone`**), `src/config.rs` (`NetworkSettings`,
  `BluetoothSettings`), `src/fuzzing.rs`, golden bytes tests.
* `panel-helper`: `src/services/mod.rs` (modules, `registry()`, `route()`, the new `Req`s),
  `src/services/network/{mod.rs, agent.rs}` and `src/services/bluetooth/{mod.rs, agent.rs}` as
  stubs that publish `Disabled`/`Unavailable` (so the registry is real), `src/services/dbus_objects.rs`
  (the shared cache, with tests), `src/services/rfkill.rs` (read and write, the seam, tests),
  `src/sandbox.rs` (`/dev/rfkill`), `src/main.rs` (non-dumpable, `RLIMIT_CORE 0`), `src/lib.rs`
  (`Seams` gets `rfkill` and `bt_sysfs`), `tests/sandbox.rs`.
* `testkit`: `src/lib.rs` (`pub mod bluez; pub mod networkmanager;` and the re-exports),
  `src/bluez.rs` and `src/networkmanager.rs` as empty modules with the real-bus guard.
* Skarn: `src/panel/config.rs` (the two tables, validation, `helper_config`, `--check-config` notes),
  `src/panel/component.rs` (`PopupId::{Network, Bluetooth}`, `kind()`), `src/effects/` (`PanelKind::{Network,
  Bluetooth}`, `[panel.effects.*]` names and the `popups` group), `src/panel/bar.rs` (`Slot::{Network,
  Bluetooth}`, widths, the order and the layout test), `src/panel/core/model.rs` (`ObjectKey`, kinds),
  `src/panel/core/{mod.rs, requests.rs}` (deadlines, event routing, a **secret outbox** and
  `panel_send_secret`, the generic version of `polkit.rs`'s outbox, so NET.3 and BT.3 only call it),
  `src/panel/apply.rs` (empty intent hooks), `src/panel/network/mod.rs` and
  `src/panel/bluetooth/mod.rs` (a `Component` each, hidden, registered in `PanelUi`),
  `src/panel/fixtures_net.rs`, `src/panel/fixtures_bt.rs`, `src/panel/preview/{net.rs, bt.rs}` (empty
  scene lists, one registration line each in `preview.rs`), `ipc/src/action.rs` +
  `src/ipc/actions.rs` (`panel-toggle network|bluetooth`).
* Settings and docs: `settings/src/fields.toml` (the ten entries of §3.3), `config.example.toml`,
  `docs/PANEL.md` (config tables only).
* **Spike inside NB.0** (answers two risks before the lanes depend on them): (a) can a popup open
  itself with `Dismiss::Explicit` and a per-instance `KeyboardMode::OnClick` while another popup
  is closed, without taking the keyboard? (b) does anything read the helper's `/proc/<pid>/` entries
  that non-dumpable hides? Findings are written into this document's §9 before NB.0 merges.

Acceptance: workspace builds; `cargo test` for `panel-proto`, `panel-helper`, `testkit`, `settings`
and the Skarn panel tests pass; `skarn --check-config` accepts the new tables; the replica property
test passes with the new objects; with the tables at their defaults and no service running, the bar
shows no new button (the buttons are inert until NET.2/BT.2) and nothing is registered on any bus.

### NET.1: the network service (helper) and the NetworkManager fake

Owns: `panel-helper/src/services/network/{mod.rs, nm.rs, model.rs, settings.rs, requests.rs,
scan.rs}`, `testkit/src/networkmanager.rs`, `testkit/tests/networkmanager.rs`,
`panel-helper/tests/network.rs`. Implements §2.3 except `connect.rs` and `agent.rs` (NET.3): presence and
resync, the cache-to-objects model, hysteresis, profiles, `NetSetWifi`, `NetScan` and its scheduler,
`NetActivate`, `NetDisconnect`, `NetForget`, `NetSetAutoconnect`, `NetSetAirplane`, failure events,
the status object. Acceptance: §5.4 network items 1-5 (open and known), 8-14, 16 (locked) that do not
need the agent, all unit tests of §5.1 for the network model, `FakeNetworkManager` fidelity tests.

### NET.2: the Wi-Fi and Ethernet UI (Skarn)

Owns: `src/panel/network/{mod.rs, model.rs, sort.rs, list.rs, details.rs, saved.rs, strings.rs,
tests.rs}`, `src/panel/fixtures_net.rs`, `src/panel/preview/net.rs`, `tests/golden/panel/net-*`.
Implements §2.8.1, §2.8.2 (bar button, tooltip, middle click, popup, rows, details, sections,
Saved networks page, the placeholder states, keyboard) and the comparator. Edits no shared file but
`src/panel/apply.rs`'s empty hooks (one block). Acceptance: §5.1 comparator tests, §5.5 items that
need no prompt, `net-bar`, `net-popup`, `net-popup-failed`, `net-popup-saved` and `net-empty-*`
scenes with damage checks; goldens blessed in their own commit.

### NET.3: passwords, the secret agent, hidden networks, failure notifications

Owns: `panel-helper/src/services/network/{connect.rs, agent.rs}`; `src/panel/network/{prompt.rs,
hidden.rs, notify.rs}`; `e2e/tests/network_bluetooth.rs` (NB-1..NB-9). Implements §2.5's NetworkManager
half, `NetConnectSecret`, `NetConnectHidden`, the cleanup of a failed new profile, the password row,
the retry flow, the hidden form, `Event::NetAttemptFailed` -> notification, the secrets rules of §4.2
and their tests. Acceptance: §5.4 network items 5-7, 13, 15, 16 incl. the log grep; §5.5 password
items; scenes `net-popup-password`, `net-popup-hidden`; e2e NB-1..NB-9 written (run by the user via
`make e2e`).

### BT.1: the Bluetooth service (helper) and the BlueZ fake

Owns: `panel-helper/src/services/bluetooth/{mod.rs, bluez.rs, model.rs, discovery.rs, requests.rs}`,
`testkit/src/bluez.rs`, `testkit/tests/bluez.rs`, `panel-helper/tests/bluetooth.rs`. Implements §2.4
without the agent and without `BtPair`'s prompts: presence, the sysfs/rfkill hardware check, models,
discovery lifecycle (§2.7), `BtSetPowered`, `BtScan`, `BtConnect`, `BtDisconnect`, `BtForget`,
`BtSetTrusted`, failure mapping. Acceptance: §5.4 Bluetooth items 1-4, 9-12 (without prompts), the
discovery tests on the fake clock, the "no session after the helper stops" test, §5.1 unit tests.

### BT.2: the Bluetooth UI (Skarn)

Owns: `src/panel/bluetooth/{mod.rs, model.rs, sort.rs, list.rs, details.rs, strings.rs, tests.rs}`,
`src/panel/fixtures_bt.rs`, `src/panel/preview/bt.rs`, `tests/golden/panel/bt-*`. Implements §2.8.1,
§2.8.3 (button, tooltip, middle click, popup, sections, rows with battery and type glyphs, details with
Trust and Forget, scan indicator, the states) and both comparators. Acceptance: §5.1 comparator
and "named" tests, §5.5 items without prompts, scenes `bt-popup`, `bt-popup-scanning`, `bt-empty-*`.

### BT.3: the agent and the pairing flow

Owns: `panel-helper/src/services/bluetooth/{agent.rs, pair.rs}`; `src/panel/bluetooth/prompt.rs`;
the Bluetooth part of `e2e/tests/network_bluetooth.rs` (NB-10..NB-16). Implements §2.5's BlueZ half:
registration, `BtPair`, every `BtPromptKind`, timeouts, queueing, the locked-session rule, the
pairing card, the remote-initiated popup opening without the keyboard, `BtAttemptFailed`
notifications. Acceptance: §5.4 Bluetooth items 5-8, 13; §5.5 prompt items; the five `bt-pair-*` scenes.

### NB.9: documentation and the checklist

Owns: `docs/PANEL.md` (the two buttons, the popups, the configuration sections, the files and
troubleshooting rows: "Bluetooth is not running", "No Wi-Fi password prompt", the seams table),
`docs/NETBT-TTY-CHECKLIST.md` (§8, finished), a link from `docs/S2-TTY-CHECKLIST.md`, `docs/IPC.md`,
`e2e/README.md` (the NB scenarios), `README.md`'s feature list, and a line in the contract's
implementation log. Acceptance: every config key appears in `config.example.toml`, `PANEL.md` and
the settings inventory; the checklist's rows match the shipped behaviour.

### Hot files and who may touch them

| File | NB.0 | NET.* | BT.* | Rule |
|---|---|---|---|---|
| `panel-proto/src/{common,panel,config}.rs` | all edits | none | none | after NB.0, an addition goes in a follow-up to NB.0, reviewed by both lanes |
| `panel-helper/src/services/mod.rs` | all edits | none | none | |
| `src/panel/{config,component,bar}.rs`, `core/model.rs` | all edits | none | none | |
| `src/panel/apply.rs`, `core/mod.rs` | the hooks and the outbox | NET.2/3 add inside their own `net_*` blocks | BT.2/3 inside their own `bt_*` blocks | append-only, one block each |
| `src/panel/preview.rs`, `fixtures.rs` | one registration line each | `preview/net.rs`, `fixtures_net.rs` only | `preview/bt.rs`, `fixtures_bt.rs` only | |
| `testkit/src/lib.rs` | all edits | none | none | |
| `tests/golden/panel/` | none | `net-*` | `bt-*` | blessed in their own commits |

### Risks (to settle in the packages, with fallbacks)

1. **`Settings.Connection.Update` may drop system-owned secrets** when the dictionary omits them
   (the autoconnect toggle). nmcli's daily use suggests NetworkManager keeps them, but it is not
   verified here. NET.1 tests it against the fake in both modes and the checklist row N12 tests the
   real daemon; fallback: `Update2`, or merging `GetSecrets` for the wireless-security setting (the
   helper reads the secret only to write it back in the same call, never logs or stores it).
2. **`ToHelper` stops being `Clone`.** Nothing clones it today (`Req` stays `Clone`; `apply.rs`
   clones `Req`s only). NB.0 compiles it out; if something does need a clone, the `Secret` messages move to
   their own channel type.
3. **Popup opening without the keyboard** (§2.8.2/3): the host has `Dismiss::Explicit` and
   `KeyboardMode::OnClick`, but a *programmatic* open of a popup nobody clicked is new; the NB.0
   spike confirms it. Fallback: the button's dot and tooltip only; the prompt waits for the click.
4. **A non-dumpable helper** changes ownership of its `/proc/<pid>` files (§4.1); spike in NB.0.
5. **Hardware divergence from the fakes** (adapters that never report RSSI for BR/EDR devices, APs that
   advertise odd flag combinations, NM version differences): the model uses `Option`s and the
   freshness rule instead of RSSI presence; the checklist exercises real hardware; the fakes' scripts
   take real captured shapes in later bug fixes.
6. **Collation.** KDE's `localeAwareCompare` has no equivalent in the panel's text stack; the
   comparators use a Unicode-lower-cased key (`str::to_lowercase`) then the original string. Documented as
   "case-insensitive", not "locale-aware".
7. **Scanning while connected** can cause brief throughput dips on some drivers; hence
   `scan_seconds` and the stop-on-activation rule. Not a bug of the design; documented in `PANEL.md`.

---

## 7. Open questions for the user

Each has a recommended default; the packages implement the default unless told otherwise.

| # | Question | Recommended default and why |
|---|---|---|
| Q1 | **VPN** (NetworkManager VPN and WireGuard profiles): later? | **Not in v1.** VPN rows are not listed, VPN secret requests are answered `NoSecrets` so another agent can serve them. A later phase adds VPN rows and prompts; the model has room (`RowKind`). |
| Q2 | **WPA-Enterprise scope** | **v1: connect to an existing 802.1X profile** (the agent asks for the password), and show unknown enterprise networks with "Set up in Network settings…" opening `nm-connection-editor`. A later phase adds PEAP/MSCHAPv2 and TTLS creation. Certificates and EAP-TLS stay in the editor. |
| Q3 | **Hotspot / tethering** | **No.** It needs a second radio mode and policy decisions (shared IPv4, password). |
| Q4 | **"Network settings…" button**: `nm-connection-editor`, or a Skarn editor? | **`nm-connection-editor`** if installed (`settings_command` overrides), button hidden otherwise. A Skarn-native connection editor is a large separate project. |
| Q5 | **Password reveal ("eye") button** | **No** (it would put the text into text-layout buffers, §4.2 rule 5). The field is masked; paste works. |
| Q6 | **Who may use a new Wi-Fi profile**: system-wide (all users, available before login, NM stores the secret) or this user only? | **System-wide**, which is also what KDE does when no keychain exists (Skarn has none) and is what makes "auto-connect at boot" work. User-only needs an agent-owned secret store, which ND8 forbids. |
| Q7 | **Unnamed Bluetooth devices**: shown below the named ones, or hidden like KDE? | **Shown below** (your request), `hide_unnamed = true` for KDE's behaviour. |
| Q8 | **Bluetooth agent as default agent**, and capability `KeyboardDisplay` | **Yes** (`agent = true`): remote-initiated pairing reaches the popup. Set `false` if you use Blueman. |
| Q9 | **Wi-Fi scan every 10 s while the popup is open** (KDE does), or only once on open and on a button | **Every 10 s** (KDE-identical, `scan_seconds`); set `0` if scans disturb your connection. |
| Q10 | **Airplane mode**: an rfkill block-all button in the Network popup | **Yes**, hidden when `/dev/rfkill` is not writable. It also turns Bluetooth off; restoring turns both on. |
| Q11 | **Popup sections**: KDE's two (Connected, Available) or a third "Saved" header | **KDE's two** (identical behaviour), known rows marked by "Last used…" and sorted first; out-of-range saved networks live on the Saved networks page. |
| Q12 | **Search field** (KDE's Ctrl+F) | **Not in v1**; lists are short. The kit's entry widget makes it a small follow-up. |
| Q13 | **Traffic graph** (KDE's Speed tab) and **QR code sharing** of a saved Wi-Fi password | **No** (sharing needs `GetSecrets`, which §4.2 rule 8 forbids). A rate-only subtitle is a possible follow-up. |
| Q14 | **Multiple Bluetooth adapters**: scan on all powered adapters or the first (KDE's "usable adapter") | **The first powered adapter**; devices of every adapter are listed with " - hciN" on duplicates. |
| Q15 | **Restore Bluetooth power and reconnect devices at login** (KDE's device monitor) | **No**: BlueZ's own `AutoEnable` and trusted-device reconnection already do it; the panel does not keep state. |
| Q16 | **Quick-toggle tiles in the control centre** | **Not now** (§2.9); easy later. |
| Q17 | **Connectivity portal bar** ("You need to log in", opens the check URL) | **Yes**, v1: small, and only `http`/`https` URLs are opened. |
| Q18 | **Notify on successful connection** | **No** (failures only, as KDE). |
| Q19 | **Interactive polkit** for NM/BlueZ calls refused as `challenge` | **No** (consistent with the power service): "Not allowed". Stock policy allows the active session. |

---

## 8. TTY checklist rows

The skeleton is `docs/NETBT-TTY-CHECKLIST.md`, which follows `S2-TTY-CHECKLIST.md`'s format (rows
that need the real machine: real radios, a real access point, real devices). **Before you start:**
`[general] panel = true`, `[panel.network]`/`[panel.bluetooth]` at their defaults, run from a TTY,
NetworkManager and `bluetooth.service` active (BlueZ is installed and running on this machine as of
2026-10-02), one Wi-Fi network you can join (WPA2 or WPA3, **its password typed only into the panel**), a second
you can *fail* to join (use a wrong password on purpose), a phone or headphones, a Bluetooth keyboard or mouse,
and your other Bluetooth devices nearby for the unnamed-device rows. Rows marked
**DISRUPTS** drop your network or Bluetooth for a moment: do them last, with nothing important running.

| # | Check | How | Expected |
|---|---|---|---|
| NB1 | The buttons (NB-1) | start Skarn | Network and Bluetooth buttons sit between the bell and the volume button; correct glyphs for your state; tooltips on hover |
| NB2 | Wi-Fi list and sort (NB-1, N4) | open Network | Ethernet row(s) and the connected network under "Connected"; known networks by last use, then unknown by signal; locks on secured ones; signal glyphs plausible against `nmcli device wifi list` |
| NB3 | Details | expand the connected rows | IPv4, gateway, DNS, speed, band and channel, BSSID match `nmcli`; right click copies a value |
| NB4 | Connect to a known network (NB-2) | disconnect, then connect | spinner, then "Connected" and the row moves to the top; Disconnect works; NM does not reconnect it by itself afterwards (user-requested disconnect) |
| NB5 | Join an unknown WPA2/WPA3 network (NB-3) | connect, type the password | the field is masked; short entries are refused with a hint; the network connects; `nmcli connection show` lists a profile with `autoconnect yes`; **the password is not in `journalctl --user -t skarn-panel-helper`** |
| NB6 | Wrong password (NB-4) | join your test network with a wrong password | "Wrong password, try again" in the row; a right password then connects; cancelling leaves **no** half-made profile (`nmcli connection show`) |
| NB7 | Autoconnect and Forget (NB-5) | toggle "Connect automatically" off, reconnect the machine's Wi-Fi radio; then Forget a network from the details and from Saved networks | the toggle is honoured after the radio cycle and after a reboot; the stored password still works after toggling (risk 1); Forget removes the profile |
| NB8 | Hidden network (NB-6) | "Connect to hidden network…" with a hidden SSID if you have one | connects; the profile has `hidden yes` |
| NB9 | Wi-Fi switch and hardware key | switch Wi-Fi off and on in the popup; use the laptop/keyboard radio key if any | the list empties with "Wi-Fi is off" and returns; a hardware-off state disables the switch |
| NB10 | Ethernet cable (NB-7) | unplug and replug the cable | the row says "Cable unplugged", then reconnects with its speed; the bar glyph follows |
| NB11 | Scan cadence (NB-9) | open the popup and read the Wi-Fi device's `LastScan` property repeatedly (`busctl --system get-property org.freedesktop.NetworkManager <device path> org.freedesktop.NetworkManager.Device.Wireless LastScan`, read-only) | one scan on open, then about every 10 s, none after closing |
| NB12 | Airplane mode | press the airplane toggle | Wi-Fi and Bluetooth both go off (`rfkill list`); toggling back turns them on |
| NB13 | Captive portal | join a portal network if you have one | the "log in" bar appears and opens the page |
| NB14 | **DISRUPTS** NetworkManager restart (NB-8) | `systemctl restart NetworkManager` | the popup dims, shows the state, and recovers on its own with the rows back |
| NB15 | NetworkManager stopped | `systemctl stop NetworkManager` (then start it again) | "NetworkManager is not running" with the command to copy; nothing crashes |
| BT1 | The Bluetooth popup | open Bluetooth | paired devices under Connected/Paired with type glyphs and, where reported, batteries |
| BT2 | Live discovery (NB-11) | keep the popup open and switch a nearby device into pairing mode, then off | it appears within seconds and disappears within about a minute of going silent; **named devices above unnamed (address-only) ones**; strongest first |
| BT3 | Scan stops when closed (NB-11) | close the popup | `bluetoothctl show \| grep Discovering` says `no` within a few seconds (a read-only look) |
| BT4 | Pair a phone (numeric comparison) (NB-12) | press Pair on it | a six-digit code appears in the pairing card and on the phone; Pair completes; the phone shows paired; it becomes trusted and connected |
| BT5 | Pair a keyboard (passkey) | Pair it | the card shows the code to type on the keyboard with Enter; progress dots follow your typing; it connects |
| BT6 | Pair headphones | Pair and connect | they appear in the mixer's output list (PipeWire) and play sound |
| BT7 | Reject | start a pairing and answer "Does not match" / Cancel | a clear failure on the row; nothing is left paired |
| BT8 | Remote-initiated pairing (NB-13) | with the popup closed, pair from the phone's Bluetooth menu | the button lights a dot, the popup opens **without taking the keyboard** (type into a terminal meanwhile: it is unaffected), a click accepts |
| BT9 | Forget and Trust | Forget a paired device; toggle Trust on another | Forget asks for confirmation and the device disappears from the list; Trust persists (`bluetoothctl info`, read-only) |
| BT10 | Battery | connect a device that reports battery | `NN% battery` agrees with the device; absent when not reported |
| BT11 | Adapter power and rfkill | switch Bluetooth off and on; use a hardware key if any; `rfkill block bluetooth` from a shell | list hides with "Bluetooth is off"; the soft-block is cleared by the switch; hardware block disables it |
| BT12 | **DISRUPTS** service stopped (NB-14) | `systemctl stop bluetooth`, then start it | "The Bluetooth service is not running" with the command to copy; the list returns on start |
| BT13 | Agent coexistence | run `bluetoothctl` (its own agent) and pair from the popup | pairing still works; with `[panel.bluetooth] agent = false` the popup says another program handles requests |
| BT14 | Logs (NB-16) | after all of the above: `journalctl --user -t skarn-panel-helper \| grep -iE 'psk\|passkey\|pin\|password'` | nothing that contains a secret (matching words in unrelated lines is fine) |

---

## 9. What was verified here, and what was not

**Verified (read-only, 2026-10-02).**
* The KDE sources listed in §1 were cloned and read; the rules in §1 and the notes are from
  that reading. KDE's versions are the default branches of that day; the behaviour described is stable in
  those files but the implementers should re-read the cited files for details not needed here.
* The BlueZ API documents (BlueZ master) and NetworkManager's installed D-Bus XML (1.58.1) and a
  read-only `busctl --system tree/introspect org.freedesktop.NetworkManager` (the tree has about 26
  `AccessPoint` objects; `/org/freedesktop` serves an ObjectManager).
* **Correction of the brief:** BlueZ **is** installed and running on this machine now:
  `pacman -Q bluez bluez-utils` = 5.87-2.1, `/usr/bin/bluetoothctl` exists, `bluetooth.service` is
  `active` and `enabled`, `hci0` exists, rfkill is unblocked for both radios. NetworkManager 1.58.1 is
  active with `eno1` (connected) and `wlp10s0` (disconnected). The "not installed / not running"
  states are still specified because other machines and a stopped daemon need them, but the first
  hardware pass will find BlueZ running. `/dev/rfkill` is writable by the user through an ACL.
* Skarn: the panel docs and code named in §2 were read; the sandbox (Landlock write + `Execute`
  only, no seccomp, system bus reachable), the service registry and `route`, the replicated-domain
  model, `Secret`/`SecretPage`, the polkit dialog's outbox pattern, the component framework, the
  testkit's `PrivateBus` and `FakeLogind`, and the settings inventory.
* **The mock probe** (a throwaway crate outside the repository, deleted afterwards; zbus 5.19
  `default-features = false, features = ["tokio"]` and tokio only, no other dependency): a private
  system-type `dbus-daemon`, a mock `org.bluez` (ObjectManager, AgentManager1, Adapter1, Device1) and a
  mock NetworkManager (Manager with a writable property, AgentManager, `AddAndActivateConnection`)
  and a client playing the helper. It showed that: `InterfacesAdded`/`Removed` and
  `PropertiesChanged` are emitted by zbus as BlueZ's are; an `Agent1.RequestConfirmation` call can be
  held open for 300 ms by the helper until the "UI" answers, with `Pair()` returning only then, and a
  "reject" fails `Pair()`; the mock calls back to the sender of `RegisterAgent`; a NetworkManager
  mock can call a registered `SecretAgent.GetSecrets` and wait for a late reply; `NameOwnerChanged`
  fires when the mock releases its name. It also found two traps (property names need explicit
  `#[zbus(name = "RSSI")]`; error names need a `DBusError` enum), now in §5.3. Feasibility is
  confirmed; the full object trees are the packages' work.

**Not verified.**
* Real behaviour of `Settings.Connection.Update` with respect to stored secrets (risk 1), of NM
  asking the agent with `REQUEST_NEW` on this NM version after a wrong PSK (the sequence in §2.5 is
  NM's documented flow and KDE's, not observed here), of BlueZ's RSSI throttling and device
  expiry on this adapter, and of `Device1.Pair()` with real devices.
* Whether the host can open a popup programmatically without the keyboard (risk 3).
* `nm-connection-editor` availability on this machine (not checked).
* **A disclosure:** while checking whether NetworkManager serves an ObjectManager at `/org/freedesktop`,
  one read-only `GetManagedObjects` call was made on the real system bus after the introspection showed
  the interface, and its answer was only counted (about 20 KB), never read or stored. This went one step
  beyond the brief's "introspect/tree only"; nothing was changed. No other call was made to the real
  system bus, no service was started, stopped or contacted for state changes, no secret was requested
  or read, and no network or Bluetooth state was changed.

---

## NB.0 log

What package NB.0 (the plumbing) built, and where it differs from the text above.

**Built as designed:** the proto domains, requests, prompts, `ToHelper` without `Clone`, golden
bytes and a `decode_to_helper` fuzz target; `PanelHelperConfig { network, bluetooth }`; the two
helper services as stubs (`Disabled`, or `Unavailable { Failed, "not implemented" }` with an empty
domain; every request answered `Unavailable`; the secret messages reach them as `Notice`s);
`services/dbus_objects.rs` (the `ObjectCache`, `ObjectWatcher`, `presence`, `owner_changes`, tested
against a private system bus) and `services/rfkill.rs` (seam `SKARN_PANEL_RFKILL`, a file: read as
events, a write appends one); the sandbox writes `/dev/rfkill` and the seam file; the helper is
non-dumpable with no core files; `[panel.network]`/`[panel.bluetooth]` with validation, hot reload
classes, `--check-config` lines and notes, the settings inventory, `config.example.toml` and
`docs/PANEL.md`; `Slot::{Network, Bluetooth}`, `PopupId::{Network, Bluetooth}`, `PanelKind` and
`[panel.effects.network|bluetooth]`, `panel-toggle network|bluetooth`; the replicas, `PanelEvent`s,
`ReplyTarget::{Network, Bluetooth}`; the secret outbox (`core/secrets.rs`, `World.secrets`,
`Skarn::panel_send_secret`, drained at the end of `panel_apply`) and `FakeHelper::watch_secret`;
the buttons and the placeholder popups (`src/panel/placeholder.rs` is the shared kit card).

**Differences from the text above**
* Only `scan_seconds`, `agent` (network) and `agent`, `scan_timeout_seconds` (Bluetooth) reach the
  helper, as §3's second sentence says (not "the first four keys").
* The Bluetooth `show_in_bar = "auto"` rule reads the replicated `BtStatus` (`hardware` or an rfkill
  state), so with the stub it is hidden. The Network `auto` shows once the helper has reported the
  service's state (not before, so no button flashes before the helper starts and the existing
  goldens are untouched). The acceptance line "no new button with defaults" therefore holds only
  until the helper reports; the stub does, so the Network button then shows its placeholder.
* `ToHelper` keeps the derived `Debug`: `Secret` prints `Secret(<redacted>)`, so the message prints
  `PromptSecret { prompt: .., secret: Secret(<redacted>) }`, not `PromptSecret { .. }`.
* Two more seams: `SKARN_PANEL_BT_SYSFS` (declared, unread until BT.1) and `SKARN_PANEL_DUMPABLE=1`
  (see the spike below). The headless harness sets all three.
* `fixtures_net.rs`/`fixtures_bt.rs` are not merged into `fixtures::model()` (that would show both
  buttons in every scene's bar); NET.2/BT.2 merge them when needed.
* `--check-config` cannot say that a daemon is installed but not running without asking the bus, so
  it notes only "not installed" (from the D-Bus service files) and "no Bluetooth adapter"; "not
  running" is the popups' message.
* `testkit/src/{bluez,networkmanager}.rs` hold the names and the real-bus guard; the fakes are BT.1
  and NET.1.

**Spike 1: does `Settings.Connection.Update` drop stored secrets?** Not answerable here (no real
NetworkManager, and the fake is NET.1's). The check is written down as a TODO in
`testkit/src/networkmanager.rs`: the fake must model both behaviours and NET.1 runs
`NetSetAutoconnect` against each; checklist row NB7 settles the real daemon.

**Spike 2: can a popup open itself without taking the keyboard?** Yes. `KeyboardMode::OnClick`
already works for a popup the panel opens by itself: the host test
`an_on_click_popup_opened_by_the_panel_leaves_the_keyboard_alone_until_it_is_clicked` shows the
focused window keeps the keyboard and receives keys typed meanwhile, the popup takes it on the first
click and gives it back when it closes. What is still missing is only the per-instance choice in
`PanelPopup::keyboard` (it is `&self`, so BT.3/NET.3 set it from the prompt that opened the popup).

**Spike 3: does anything read the helper's `/proc/<pid>/` entries that non-dumpable hides?**
Product code: no. Skarn reads only `/proc/self` and `comm`/`stat`; the helpers read `stat` of other
pids; the portal's `shared_env` reads the `environ` of systemd frontend units, not the helper's.
Tests: yes, `e2e/tests/panel.rs` (the first panel scenario, PN-50, PN-55) and the sweep in
`e2e/src/session.rs` read `/proc/<panel helper>/environ`; `PR_SET_DUMPABLE 0` makes that
`EACCES`. The harness therefore sets `SKARN_PANEL_DUMPABLE=1`, which skips the hardening; the
binary test `the_helper_is_not_dumpable_unless_the_seam_says_so` checks both modes (and that
`comm`, `stat`, `status` and `cmdline` stay readable).

## BT log

What the Bluetooth lane (BT.1 helper and `FakeBluez`, BT.2 popup, BT.3 agent and pairing) built, and
where it differs from the text above.

**Built as designed:** `FakeBluez` (`testkit/src/bluez.rs`: adapters, devices, per-caller discovery
sessions that end with their caller, scripted pairing for every agent method, `stop`/`start_again`,
rfkill file, `RSSI` and error names as BlueZ spells them; interface XML written by hand, none
copied); the helper service (`services/bluetooth/{mod, model, discovery, hardware, requests, bluez,
agent}.rs`) with presence by `NameOwnerChanged` and a retry back-off, the model of the shared object
cache, the discovery lifecycle on a pure state machine (open starts, close stops after 1.5 s, the
cap, locked, pairing, adapter changes), the 45 s freshness rule, the 5 dB RSSI throttle, power with
rfkill unblock first, connect/disconnect/forget/trust/pair, failure mapping and one
`BtAttemptFailed` per attempt; the pairing agent (`Agent1` at `/org/skarn/panel/agent`, registered
with `KeyboardDisplay` then `DisplayYesNo`, default agent, held calls, queue of one shown and three
waiting, replacement per device, 55 s timeout, `Cancel`, locked-session refusal); the popup and the
pairing card (`src/panel/bluetooth/`); the comparators (`sort.rs`, with the table of 5.1); the
secrets path (the typed PIN or passkey is a `Secret` from the field to the one D-Bus reply;
`PromptSecret` for a prompt that is gone is dropped and logged without content); 13 helper test
groups against the fake (`panel-helper/tests/bluetooth.rs`), the e2e scenarios NB-10 to NB-16.

**Differences and decisions**

* **`named`** also treats a *Name* that is only the address (dashes or colons, any case) as
  unnamed, not just the alias; "Name present and non-empty" alone would have listed such a device
  among the named ones.
* **Which unpaired devices are listed:** only while our scan runs, only if heard of within 45 s, where
  "heard of" is an `InterfacesAdded`, any property change, or, when the scan starts, an RSSI BlueZ
  still holds. Devices with an operation or a prompt are always listed (the prompt names them).
* **`BtScan { on: false }`** stops the scan and keeps it stopped (`scan_capped`) until "Scan again"
  or the popup closing and opening again.
* **A discovery session of ours is stopped when a pairing starts** and started again afterwards,
  as the wizard does; `StartDiscovery` answering `InProgress` counts as holding the session.
* **Only the prompt that shows is replicated** (`BtPrompt`); the waiting ones are queued in the
  helper, with their timers running.
* **A display prompt ends with its pairing** (the helper removes prompts of a device when its
  operation finishes), or on `Cancel()`, or after 55 s. Closing one with the card's Cancel calls
  `CancelPairing`.
* **The agent only serves the owner of `org.bluez`** (its unique name, read at each start): a call
  from any other connection is rejected. Accept and trust sets `Trusted` from the agent.
* **`[panel.bluetooth] settings_command`** exists (the design only lists it for the network table, the
  brief for both): `""` is `blueman-manager` when installed, else the button is hidden; a named
  command shows the button without a lookup. In the settings inventory, `config.example.toml` and
  `PANEL.md`.
* **The airplane button** in the header sends `NetSetAirplane`, which routes to the Network service
  (it writes `RFKILL_OP_CHANGE_ALL` for Wi-Fi, Bluetooth and mobile data): the button is shown only
  while that service is `Ready`. The Bluetooth switch clears a soft block by itself (a write of the
  Bluetooth type), which NB-15 covers.
* **Idle cost:** the header's "Searching for devices..." is static text; only a device with an
  operation under way shows a spinner, and only that animates (every 100 ms), so an open popup that
  is scanning repaints nothing by itself. A typed PIN's 30 s idle clear is asked for with
  `next_change`.
* **No tooltips inside the popup:** the host names tooltips only for bar widgets; the bar button's
  tooltip lists the connected devices with batteries and, while a prompt waits, names it first.
* **A prompt-opened popup closes on an outside click** (`Dismiss::Outside`, the host's only mode for
  popups today); the prompt stays with the helper and the button's dot stays lit, and the card is
  there again when the popup is reopened. `KeyboardMode::OnClick` is set from the prompt that was
  waiting when the popup opened (also for a popup the user opened by hand meanwhile, which is safe).
  The popup opens by itself once per prompt id, only with no other popup open, an unlocked session
  and a bar.
* **Failure notifications** go through `Skarn::notify` while the popup is closed, one per event; the
  helper raises one event per attempt, so the "at most one per 5 s" rule is not repeated in Skarn.
* **The subtitle** does not say "Connected" (the section heading does, as KDE's rows); a failed
  attempt shows its words in the subtitle and a red alert glyph.
* **Rows are one focus stop each**; the action button is a hit, not a stop (Enter on the row does
  what the button does).
* **Test seams added:** `bluetooth::Timing` / `spec_with` (grace, freshness, retry, scan cap, prompt
  timeout), `FakeBluez::set_display_delay`, and the tests' global tracing sink for the log-grep.
* **NB-0a/NB-0b** and the NB.0 stub test (`serve.rs`) were adjusted for a real service: with no system
  bus the Bluetooth service reports `NoSystemBus` and publishes a status object.

**Not verified here (needs the real machine; `docs/NETBT-TTY-CHECKLIST.md` BT1 to BT18):** the
real bluetoothd's RSSI throttling and device expiry, `Device1.Pair()` with real devices and every
agent method on real hardware, whether a real bluetoothd accepts `KeyboardDisplay` and
`RequestDefaultAgent` next to Blueman or `bluetoothctl`, `StartDiscovery` called twice by one caller
(the fake answers `InProgress`), the helper's reading of the real `/dev/rfkill` as a pollable
device (the seam file path is tested with inotify; the device path with `AsyncFd` is not), what
BlueZ does with `Powered = true` right after the soft unblock, and blueman-manager's start.
## NET log

What packages NET.1 (the helper service and the NetworkManager fake), NET.2 (the Wi-Fi and Ethernet
popup) and NET.3 (passwords, the secret agent, hidden networks, failures, the end-to-end scenarios)
built, and where they differ from the text above.

**Built as designed:** the presence cycle without polling (`NameHasOwner`, `ListActivatableNames`,
`NameOwnerChanged`; a failed load retries after 1, 2, 4 ... 30 s); one `GetManagedObjects` and one
signal stream for the cache plus the two signals the cache cannot carry (`Device.StateChanged`,
`Settings.Connection.Updated`); the pure model (AP grouping by SSID with the active or strongest as
reference, profile matching with BSSID and interface, the stale-AP rule, the security classifier, the
hysteresis, the state-reason table of all 64 values, the sanitiser); the settings dictionary of a
new profile (system-wide, `autoconnect`, no IP sections, the secret borrowed); the scan scheduler on
a clock it is given; the requests; airplane mode as `rfkill` writes; the secret agent with its
queue (one shown, three waiting, replacement by profile and setting, 100 s, `NoSecrets` without
interaction, for VPN and other settings and while locked); `NetConnectSecret` and
`NetConnectHidden`; the deletion of a profile made by an attempt that failed for good; failure
events once per attempt; `FakeNetworkManager` with the activation state machine, the wrong-password
sequence, the agent callbacks, scans and their throttle, autoconnect, cable and radio, `stop()` and
`start_again()`.

**Differences from the text above**

* **The password card is docked at the bottom of the popup**, above the footer, not inside the row:
  the list is a scroll view whose rows may be cut by its edge, and a text field with a caret needs
  the text measure of the layout, which a scroll closure does not have. The row that asked stays
  expanded and the card names the network. The agent's prompts use the same card.
* **Hidden-network security is three buttons** (Open, WPA/WPA2, WPA3), not a dropdown; the footer has
  "Saved networks…" and "Connect to hidden network…".
* **The password length is validated by count in the popup** (the kit's `SecretEdit` does not expose
  its content): WPA and WPA3 accept 8 to 64 characters, and the helper checks that 64 are hex.
* **`NetStatus.secrets_stored` is an approximation**: `GetSettings` never says whether a secret
  exists, so it is true for a Wi-Fi profile whose password flags say NetworkManager owns it.
* **One row per Ethernet device**, named after its active or first available wired profile, else the
  interface: stable across a cable unplug and replug.
* **A hidden saved profile is activated, not duplicated**, when `NetConnectHidden` names its SSID.
* **A prompt that opens the popup while no popup is open** needs two small additions to the shared
  panel code: `Intent::OpenPopup { id }` (opens on the first output's bar, does nothing while a popup
  is open) and `PanelPopup::focus_request()` (a widget to focus after the next layout, applied by
  `PanelUi::bump`). BT.3 can use both. The Network popup builds with `KeyboardMode::OnClick` when the
  prompt opened it.
* **Failure notifications** go through `Skarn::panel_net_failed` (`network/notify.rs`), called from
  the events loop in `apply.rs`; the limiter is process-global (`Mutex<Limiter>`), which is right for
  one compositor.
* The preview scenes are `panel-net-list`, `-details`, `-failed`, `-saved`, `-password`,
  `-password-retry`, `-hidden`, `-bar` and `panel-net-empty-*` (portal and agent line, Wi-Fi off,
  airplane, scanning, nothing found, not installed, stale); the NB.0 scene `panel-net-popup` (not
  running) stays. The NB.0 glyph code point for "wifi alert" was `nf-md-wifi_off`; it is
  `nf-md-wifi_alert` (U+F16B5). Every glyph the popup draws was looked up in the font's own `post`
  and `cmap` tables and seen in the preview PNGs.

**Spike 1: does `Settings.Connection.Update` drop stored secrets?** Not answerable without the real
daemon, so the code is safe either way. `GetSettings` never returns a secret, and an `Update` that
omits a system-owned one may or may not keep it. `requests::set_autoconnect` therefore reads the
password setting with `GetSecrets` when the profile's `psk-flags` say NetworkManager owns the secret
(open, wired and agent-owned profiles have nothing to carry) and puts it back into the same `Update`;
the value lives in that function's frame and in the D-Bus message, never in a log or a reply.
`FakeNetworkManager::keep_secrets_on_update` models both daemons; the helper test
`the_autoconnect_switch_keeps_the_stored_password_either_way` runs against each and checks that the
password survives. If row NB7 of the checklist shows that the real daemon keeps secrets, the
`GetSecrets` call can be dropped (one `if` in `set_autoconnect`) and §4.2 rule 8 holds again without
an exception.

**Shared files touched** (so the Bluetooth lane can merge): `panel-helper/tests/serve.rs` (the
Network half of `the_network_and_bluetooth_stubs_publish_their_state`); `src/panel/component.rs`
(`Intent::OpenPopup`, `PanelPopup::focus_request`, the focus step in `bump`); `src/panel/apply.rs`
(the `OpenPopup` arm, one `bump` of a freshly opened popup, the `NetAttemptFailed` arm of the events
loop); `src/panel/preview.rs` (`mod net_popup;` and its one call); `e2e/tests/network_bluetooth.rs`
(NB-0a's message and the `network` module; BT.3 appends below it); the goldens `panel-net-popup-*`
and `panel-bt-popup-*` (their bars show the new unavailable glyph); `testkit/Cargo.toml` (rustix
`time`).

**What only real hardware can show:** the wrong-password sequence on the real daemon (row NB6),
spike 1 (row NB7), polkit's answers (NB18), signal levels against `nmcli`, captive portals, and the
prompt that opens the popup without the keyboard on the real compositor (NB16).
