# Waiting for the user

Decisions and checks that need a person. Remove an entry once it is settled
(and record the result in ARCHITECTURE.md).

## To decide

- **Auto mode on Windows is "live" for videos.** Windows players cannot know
  EchoSync's delay, so media mode (about 430 ms to the phone) would put the
  sound behind the picture. Music apps get media mode. The price: a film
  sent to a phone with its screen off may have short dropouts. Keep, or use
  media mode for films too? (`apps/desktop/src/auto_mode.rs`)
- **On Linux the PC goes silent while sending**, like with Bluetooth
  headphones: that is what keeps videos in sync. "Heard here too" is the
  other choice under "From". Is silent the right default?

## To check

- **Lip sync with real ears and eyes** on a phone with its screen off, from
  the Ubuntu VM. It was measured on one machine only (see step 5).
- **The old phone app must be updated.** Control protocol v4: an app built
  before 2026-12-19 02:00 and one built after refuse each other.
