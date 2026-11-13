# Feather roadmap: what is still missing for public use

This file is deliberately blunt. Feather 1.2.0 is hardened for a trusted circle
(self-hosted, invite-only) but it is **not** a drop-in replacement for
WhatsApp, Signal or Telegram yet. The gaps below are known, not accidental.

## 1. Web Push is in; delivery polish is not

**Now:** the browser registers a Web Push subscription (VAPID + RFC 8291
encryption), the hub stores it per account and device, and sends an encrypted
notification for every new message to every other member. The service worker
shows it with the sender as the title, opens the right chat on click, and the
page also raises an in-tab notification while hidden.

**Limits:**
- One try per message, no retry queue. A 404/410 from the push service removes
  the dead subscription; other failures are logged and dropped.
- iOS needs the page added to the home screen (iOS 16.4+) before Web Push works.
- `FEATHER_VAPID_SUBJECT` should be set to a real `mailto:` for the operator;
  the default `mailto:feather@localhost` is accepted by most services but is not
  a contact address.
- No per-chat mute or quiet hours yet.

## 2. No end-to-end encryption

**Now:** HTTPS protects messages in transit. The hub stores plain text in
`hub.json`, so the operator, anyone with root, and anyone with a backup can read
every message. PINs and session tokens are hashed.

**Missing:** Signal-style end-to-end encryption.

This is not a patch, it is a different architecture:

- Key pairs per **device**, not per account. Today an account is one name + PIN
  shared by every phone and the desktop app, so there is no device identity to
  attach a key to.
- Pre-key bundles, X3DH (or PQXDH) for the first message, and the Double Ratchet
  for every message after it.
- Server-side search, unread counts and the current message shape all assume the
  server can read text. With E2E, search must happen on-device and the hub sees
  ciphertext only.
- Multi-device history needs an encrypted sender-key or per-device copy.
- Local key storage on the phone (IndexedDB is not a secure enclave).

**Interim mitigations:** run the hub on a machine you control, encrypt the disk,
keep backups in an encrypted archive, and treat the operator as trusted. That is
the same trust model as a group chat on a self-hosted Matrix homeserver without
E2E.

**Do not** advertise this app as private against the server. It is not.

## 3. Media works, with limits

**Now:** photos, voice notes and short videos up to 4 MB. Files are stored
content-addressed in `<data>/blobs`, checked by magic bytes rather than by
extension, served through short-lived HMAC-signed URLs, and deleted when the
message is deleted. JPEG EXIF, PNG text/EXIF chunks and WebP EXIF/XMP chunks are
removed before storage. The browser makes a 480 px JPEG thumbnail before upload,
so a chat list and chat view do not fetch full photos. `Range: bytes=` is
supported, so audio and video can seek without downloading the whole file. The
backup archive includes the blob folder.

**Missing:**
- No server-side transcoding: a 4 MB video is stored and sent as uploaded.
- Quota is a flat 512 MB with no per-user fairness and no size report.
- Range requests are single-range only (fine for players, not for parallel
  download managers).
- WebRTC calls: not implemented. Voice/video calls need signalling plus a TURN
  relay; Cloudflare TURN or coturn are both extra infrastructure and credentials.

## 4. Known smaller limits

- No federation, no import from another messenger.
- One hub is one process; a restart drops long polls (clients reconnect within
  a second).
- The whole store is rewritten on every message. Fine to a few thousand
  messages per chat; move to SQLite when the file passes ~50 MB
  (`ponytail:` note in `core/src/net.rs`).
- Search scans messages in memory, capped at 50 hits.
- No admin panel: closing sign-ups, invites and backups are installer commands.
- Desktop app shares the phone client's account model; there is no per-device
  session list yet.

## What is already done (1.2.0)

Random 256-bit session tokens with 90-day expiry and server-side revoke;
per-address and per-name login throttles; six-character PIN floor with salted
200k-round hashing; invite codes and sign-up rate limit; contact-scoped
directory plus explicit lookup; per-user message throttle and 2,000-message
per-chat cap; atomic fsync writes and refusal to start on a corrupt store;
message/account deletion; CSP and frame protection; long-poll delivery; Web Push
(VAPID + RFC 8291) with dead-subscription cleanup; 50-message snapshot window
with backwards pagination; whole-history search; daily backup timer in the
installer; 23 unit/integration tests plus a 24-check HTTP smoke test and an
11-check headless-browser test.
