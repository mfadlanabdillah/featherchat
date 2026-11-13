# Feather roadmap: what is still missing for public use

This file is deliberately blunt. Feather 1.2.0 is hardened for a trusted circle
(self-hosted, invite-only) but it is **not** a drop-in replacement for
WhatsApp, Signal or Telegram yet. The gaps below are known, not accidental.

## 1. Web notifications today, real push next

**Now:** the phone page updates the instant a message arrives (long poll) and,
while the page is open but hidden, it raises a system notification and sets the
app badge. Enabling that is a button in the profile sheet.

**Missing:** a notification when the page is closed or the phone is asleep.
That needs a service worker with a Web Push subscription (RFC 8030/8291) and a
VAPID key pair held by the hub.

**Why it is not in 1.2.0:** the hub would need an encryption path
(ECDH P-256 + HKDF + AES-128-GCM), a VAPID JWT signer, subscription storage and
a delivery worker with retries. That is a sizeable, security-sensitive addition
and it cannot be verified without a real device. Shipping untested crypto for
notifications is worse than shipping none.

**To add it:** `web-push` crate (or `ring` directly), one `push_subscriptions`
section in `hub.json` per account+device, `POST /api/push/subscribe`, a worker
that sends on new messages, and a `push` handler in `sw.js`. Test on one Android
device and one iOS 16.4+ device before calling it done.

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

## 3. Text only

**Now:** text, replies, reactions, read receipts, typing, groups, search,
pagination, delete, invite-only sign-up.

**Missing:** photos, voice notes, video, files, real calls.

**Why:** media needs an upload path with a size cap, MIME sniffing, image
re-encoding, per-message storage, authenticated delivery (a browser `<img>` cannot
send a Bearer token, so it needs a signed short-lived URL) and quota cleanup. It
is a feature sprint, not a hardening fix. Piping arbitrary bytes into a hub whose
whole storage is one JSON file is how self-hosted chat apps get abused for file
hosting.

**Plan:** store blobs in `/var/lib/feather/blobs/<id>` with a content-addressed
name, cap at 10 MB, allow `image/jpeg|png|webp` and `audio/webm|mp4` only, verify
magic bytes, strip EXIF, serve through `/api/blob/<id>?token=<short-lived HMAC>`,
and delete blobs when the message is deleted.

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
message/account deletion; CSP and frame protection; long-poll delivery; 50-message
snapshot window with backwards pagination; whole-history search; daily backup
timer in the installer; 20 unit/integration tests plus a 21-check HTTP smoke
test.
