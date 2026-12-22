# Waiting for the user

Decisions and checks that need a person. Remove an entry once it is settled
(and record the result in ARCHITECTURE.md).

## To decide

- **Windows Defender flagged the desktop app** (2026-12-22, on another PC):
  `Behavior:Win32/DefenseEvasion.A!ml`, a behaviour guessed by its model,
  not a known threat. The app was run straight from the Desktop, without
  the installer, unsigned. Likely causes, strongest first: "Allow EchoSync"
  restarts the app as administrator, switches off the firewall rules that
  block it and adds one for every network, public ones too; reading every
  inbound rule at each start; an unknown file outside Program Files. Not
  confirmed: `Get-NetFirewallRule -DisplayName "EchoSync*"` on that PC tells
  whether the elevated change ran. Proposed, waiting for a go:
  1. The app no longer changes the firewall. It points to Windows' "Allow
     an app through firewall" page instead; only the installer adds the rule.
  2. The rule is for private networks only, not public ones.
  3. No reading of all the rules at start: the window mentions the firewall
     only when a sender cannot get through.
  Also possible, at a cost: a code-signing certificate, and reporting a
  false positive to Microsoft (the binary goes to them).

- **Auto mode on Windows is "live" for videos.** Windows players cannot know
  EchoSync's delay, so media mode (about 430 ms to the phone) would put the
  sound behind the picture. Music apps get media mode. The price: a film
  sent to a phone with its screen off may have short dropouts. Keep, or use
  media mode for films too? (`apps/desktop/src/auto_mode.rs`)
- **On Linux the PC goes silent while sending**, like with Bluetooth
  headphones: that is what keeps videos in sync. "Heard here too" is the
  other choice under "From". Is silent the right default?

- **"Sound control on the remote sender device"** was read as: the sender
  shows and sets the receiver's volume, and the receiver's own volume keys
  show there. The sender's own volume is left alone (on Windows it does not
  change what is sent). Is that what was meant?
- **Titles are sent to the receiver** (what plays, artist, app), over the
  encrypted connection to a paired device. `send --no-player` turns it off;
  the apps have no switch for it. Add one?

- **The French texts** are mine: please read them once, in the window and on
  the phone. "Associer" was taken for "pair", "Direct" for "live".
- **The phone's colours** are now the app's green, like the desktop, instead
  of the ones Android takes from the wallpaper. Fine?

## To check

- **A screen reader** (Narrator, TalkBack): names, headings and
  announcements are in place, but were only checked by reading the trees.
- **Android 8**: a crash there was fixed without a device to try it on.


- **Headphone buttons with real headphones** on the phone (Bluetooth and
  wired): tested with the same key events, sent by adb.

- **The Windows installer** (`cargo tauri build` in `apps/desktop`, then
  `target/release/bundle/nsis/EchoSync_*-setup.exe`) needs an administrator
  prompt, so it was built but never run. Check: it installs, the rule
  "EchoSync (…)" is in the firewall, a phone can send to the PC, and
  uninstalling removes the rule. Then "Allow EchoSync" in a copy that was
  not installed.
- **The `.deb` was unpacked and its scripts tried against stand-in
  firewalls**, not installed (no root on the test VM).
- **Lip sync with real ears and eyes** on a phone with its screen off, from
  the Ubuntu VM. It was measured on one machine only (see step 5).
- **The old phone app must be updated.** Control protocol v4: an app built
  before 2026-12-19 02:00 and one built after refuse each other.
