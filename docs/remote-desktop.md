# Remote desktop (RDP)

RustPi can serve its desktop over RDP, the Remote Desktop Protocol, to Windows' Remote Desktop
Connection and to Remmina (FreeRDP) on Linux. The client sees the Pi's screen as it is on the
monitor and controls it with its keyboard and mouse; the clipboard follows both ways, and the
Pi's sound can play on the client's speakers. The server is `/bin/rdpd`, written for RustPi
like everything else: the protocol is `libs/rdp`, the TLS 1.3 server `libs/tls`.

## Turning it on

Settings → **Remote Login** → *Remote Desktop (RDP)*:

1. Set a password (6 characters or more) and press **Set password**. Only a PBKDF2-SHA-256
   hash of it is stored, in `/data/etc/rdpd.conf`; without a password nobody can log in.
2. Switch **Allow Remote Desktop** on. The server starts at once and listens on TCP port 3389.
3. The page shows how to connect (the Pi's address) and the SHA-256 fingerprint of the
   server's certificate. Compare it with the one your client shows the first time.

The certificate is self-signed (ECDSA P-256), made on the first start and kept in
`/data/etc/rdp/`; clients warn about it once. Any user name is accepted: only the password
counts.

## Connecting

**Windows 11**: Remote Desktop Connection (`mstsc`), the Pi's address, then accept the
certificate. Windows sends no password unless one is saved: the Pi then shows its own login
screen in the session, where you type it.

**Remmina** (Linux), a new RDP connection:

| Setting | Value |
|---|---|
| Server | the Pi's address |
| Password | the one set in Settings |
| Advanced → Security protocol negotiation | **TLS** (the Pi refuses NLA) |
| Advanced → Audio output mode | **Local**, for the Pi's sound (otherwise FreeRDP discards it) |

Accept the certificate when asked (check the fingerprint against Settings).

## Sound

Settings → **Sound** → output **Remote desktop** sends the sound of apps such as Video to the
connected client (`rdpsnd`: 16-bit PCM, converted to a rate the client takes, 48 kHz stereo
for Remmina). The output is a desktop setting like the others: the Video app follows it live,
and the dock's Sound menu has it too. With no client connected, or a client that plays no
sound, apps fall back to the Pi's own output.

## Limits

- One client at a time; a second one is refused while the first is connected.
- The client sees a mirror of the Pi's screen at its size (the client scales it); the session
  does not resize the desktop.
- **Videos are not seen remotely**: they are shown on the display's video planes, which are
  combined with the desktop only on the way to the monitor, so the client sees an empty area
  where the picture is (their sound does play). Sending video would mean H.264 over RDP's
  graphics pipeline, which Ubuntu's FreeRDP is built without.
- TLS 1.3 only, so Windows 10's client (TLS 1.2) cannot connect; no NLA (CredSSP), no
  standard RDP security.
- Bitmaps are sent losslessly (planar compression): fine on a local network, heavy over slow
  links. A dragged window is sent as a screen-to-screen copy (the client moves the pixels it
  has) plus the 64×64 tiles that really changed, without its shadow until it is dropped; frames
  the network cannot take yet are merged, never queued. Over WiFi a fast drag peaks near
  10 MB/s; a larger TCP send buffer (`tcptx=512`) did not raise that.
- While a large update is being drawn, Remmina may for an instant show part of the old picture
  next to the new one (it paints its buffer while FreeRDP is still writing into it); the final
  picture is always right.
- No drive, printer or microphone redirection (the device channel is answered, every device
  refused).

## Troubleshooting

- *Remmina says the connection failed at once*: set Security protocol negotiation to TLS.
- *No sound on the client*: Remmina's Audio output mode must be Local; Settings → Sound on
  the Pi must say Remote desktop. Remmina's log shows `Loaded fake backend for rdpsnd` when
  sound is off on its side.
- *The Pi's log* (the serial console) has `rdpd:` lines: the certificate's fingerprint when it
  starts, each connection and the client's name, logins and wrong passwords, `sound ready` once
  the client accepted sound, and the format of each sound stream.
