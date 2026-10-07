# NETBT TTY checklist

What only a real session on the real machine can show for the panel's **Network** (Wi-Fi, Ethernet)
and **Bluetooth** popups: real radios, a real access point, real Bluetooth devices, the real
NetworkManager and BlueZ daemons and their policy. Everything else is checked automatically (unit
tests, the helper's tests against mock `org.bluez` and `org.freedesktop.NetworkManager` services on a
private `dbus-daemon`, `skarn --ui-preview`, the headless suite NB-1...NB-16). It follows
[S2-TTY-CHECKLIST.md](S2-TTY-CHECKLIST.md); the design is
[design/panel/05-network-bluetooth.md](design/panel/05-network-bluetooth.md), which is right where the
two differ. **Status: both are final: the Network rows (NB1-NB17, packages NET.1-NET.3) and the Bluetooth rows
(BT1-BT18, packages BT.1-BT.3) match the shipped behaviour.**

## Before you start

* **Setup.** `[general] panel = true`, `[panel.network]`/`[panel.bluetooth]` at their defaults, run from a TTY,
NetworkManager and `bluetooth.service` active (BlueZ is installed and running on this machine as of
2026-10-02), one Wi-Fi network you can join (WPA2 or WPA3, **its password typed only into the panel**), a second
you can *fail* to join (use a wrong password on purpose), a phone or headphones, a Bluetooth keyboard or mouse,
and your other Bluetooth devices nearby for the unnamed-device rows. Rows marked
**DISRUPTS** drop your network or Bluetooth for a moment: do them last, with nothing important running.

## Checks

| # | Check | How | Expected |
|---|---|---|---|
| NB1 | The buttons (NB-1) | start Skarn | Network and Bluetooth buttons sit between the bell and the volume button; correct glyphs for your state; tooltips on hover |
| NB2 | Wi-Fi list and sort (NB-1, N4) | open Network | Ethernet row(s) and the connected network under "Connected"; known networks by last use, then unknown by signal; locks on secured ones; signal glyphs plausible against `nmcli device wifi list` |
| NB3 | Details | expand the connected rows | IPv4, gateway, DNS, speed, band and channel, BSSID match `nmcli`; right click copies a value |
| NB4 | Connect to a known network (NB-2) | disconnect, then connect | spinner, then "Connected" and the row moves to the top; Disconnect works; NM does not reconnect it by itself afterwards (user-requested disconnect) |
| NB5 | Join an unknown WPA2/WPA3 network (NB-3) | Connect, type the password into the card at the bottom of the popup | the field shows dots only; short entries are refused with a hint and Connect stays dimmed; the network connects; `nmcli connection show` lists a profile with `autoconnect yes`; **the password is not in `journalctl --user -t skarn-panel-helper`** |
| NB6 | Wrong password (NB-4): **settles the real NetworkManager's sequence** | join your test network with a wrong password | the card asks again with "Wrong password, try again" (NetworkManager's `GetSecrets` with `REQUEST_NEW`; if it does not, the helper's retry flow is wrong for this NetworkManager version); a right password then connects; cancelling leaves **no** half-made profile (`nmcli connection show`) |
| NB7 | Autoconnect and Forget (NB-5): **settles spike 1** | toggle "Connect automatically" off and on for a network whose password NetworkManager stores, reconnect the machine's Wi-Fi radio; then Forget a network from the details and from Saved networks | the toggle is honoured after the radio cycle and after a reboot; **the stored password still works after each toggle** whether or not NetworkManager keeps secrets across an `Update` (the helper carries the secret across with `GetSecrets`; write down which it was: `sudo nmcli -s connection show <name>` is the check, never pasted anywhere); Forget removes the profile |
| NB8 | Hidden network (NB-6) | "Connect to hidden network…" with a hidden SSID if you have one | connects; the profile has `hidden yes` |
| NB9 | Wi-Fi switch and hardware key | switch Wi-Fi off and on in the popup; use the laptop/keyboard radio key if any | the list empties with "Wi-Fi is off" and returns; a hardware-off state disables the switch |
| NB10 | Ethernet cable (NB-7) | unplug and replug the cable | the row says "Cable unplugged", then reconnects with its speed; the bar glyph follows |
| NB11 | Scan cadence (NB-9) | open the popup and read the Wi-Fi device's `LastScan` property repeatedly (`busctl --system get-property org.freedesktop.NetworkManager <device path> org.freedesktop.NetworkManager.Device.Wireless LastScan`, read-only) | one scan on open, then about every 10 s, none after closing |
| NB12 | Airplane mode | press the airplane toggle | Wi-Fi and Bluetooth both go off (`rfkill list`); toggling back turns them on |
| NB13 | Captive portal | join a portal network if you have one | the "log in" bar appears and opens the page |
| NB14 | **DISRUPTS** NetworkManager restart (NB-8) | `systemctl restart NetworkManager` | the popup dims, shows the state, and recovers on its own with the rows back |
| NB15 | NetworkManager stopped | `systemctl stop NetworkManager` (then start it again) | "NetworkManager is not running" with the command to copy; nothing crashes |
| NB16 | A prompt with the popup closed (NB-4) | with the popup closed, start a connection from `nmcli` to a secured profile whose stored password is wrong (a profile you made for the test) | the Network button gets a dot; if no other popup is open the popup opens by itself **without taking the keyboard** (type into a terminal meanwhile: it is unaffected); clicking it shows the card |
| NB17 | Failure notification | join a network with a wrong password with the popup closed (`nmcli device wifi connect` with a wrong password) | one notification "Could not connect to <name>", at most one per kind every five seconds; none for a success or for your own cancel |
| NB18 | Polkit refusal | as a user who is not in an active session (a `ssh` login running a client is not the panel: use a policy that denies `org.freedesktop.NetworkManager.network-control` for the test) | the row says "Not allowed"; nothing is asked interactively |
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
| BT15 | Settings button | with `blueman-manager` installed (or `settings_command` set) click the cog in the header | the program starts; without one the cog is absent |
| BT16 | Failure notification | close the popup, then make a connect fail (switch the device off and use the middle-click-free route: `panel-toggle bluetooth`, press Connect, close the popup before it fails) | one notification "Could not connect to <name>" with the reason; none for a success |
| BT17 | Live rfkill | with the popup open, press the hardware radio key or run `rfkill block bluetooth` from a shell, then unblock | the popup swaps to the "Bluetooth is off" card and back without being reopened (the helper follows `/dev/rfkill`) |
| BT18 | Device kinds | look at your real devices' glyphs and subtitles | a keyboard, mouse, headphones, phone and a speaker each get their own glyph and kind word; a device BlueZ cannot classify says what it does ("Input", "Audio") or "Other device" |
