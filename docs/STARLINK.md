# Starlink

An app of the shell with two parts: a page of ours with the state of the dish, and the account website
of Starlink. The official Android app cannot be installed here: Google Play offers it only to certified
devices, and Waydroid is none. That is not got around.

FordPiLink is not affiliated with Starlink or SpaceX. The sign of the app is our own drawing.

## The page of the dish

`carlinkd` asks the dish at `192.168.100.1:9200` every two seconds, only while the page is in front and the
screen is connected (`watch::starlink`, `carlink-apps/src/starlink/dish.rs`). It sends one gRPC request,
`get_status`, without a sign-in. Nothing here can change the dish. `ShellEvent::Starlink` carries the state,
speeds, latency, uptime, how much of the sky is blocked, and the alerts. Ids and the position are skipped and
have no place in that event. Two missed answers keep the last numbers; the third says so.

| The page says | Meaning |
|---|---|
| Can't reach the dish | Nobody answers: another Wi-Fi, the dish is off, or a router between that has no way to it |
| Can't read the dish | Something answers, but not with a status that this version knows |

**Unproven.** The path of the service (`/SpaceX.API.Device.Device/Handle`) and all field numbers in
`dish.rs` were written down from memory. No real dish has answered this code yet. A missing or strange field
costs only itself, but a wrong number would show a wrong or empty value, and "No warnings" is only as good
as the numbers of the alerts. Compare the page with the official app on a phone once.

| Field | Number | Field | Number |
|---|---|---|---|
| request `get_status` | 1004 | latency | 1009 |
| response, status of a dish | 2004 | outage (cause: 1) | 1014 |
| device state (uptime: 1) | 2 | obstruction (share: 1, now: 5) | 1004 |
| share of lost pings | 1003 | alerts (1 to 10) | 1005 |
| download, upload | 1007, 1008 | | |

## The account

"Open account" starts Chromium with a profile of its own (`/var/lib/carlink/chromium-starlink`) at
`https://starlink.com/account`. YouTube and the Spotify sign-in have other profiles and go on undisturbed.

- **Signing in** is done by the owner on the page. Codes and passwords are typed on our keyboard and go
  straight to the field; they are never logged, and there is no dictation in such a field. A field in the frame
  of a payment always counts as secret.
- **Staying signed in**: the cookies are in the profile. Chromium writes them after up to 30 seconds, so a
  power cut right after signing in can lose it. Cookies that the site sets for one session only are kept too
  (`--restore-last-session`; tried with Chrome on a PC, also after the browser was killed). They are in the same file
  `Cookies`, which gets good copies against a power cut (section 3.10 of `ARCHITECTURE.md`). How long a sign-in
  lasts is up to Starlink.
- **A code in single boxes** is typed at once and spread over them.
- **Back** goes one page back; from the first page to the page of the dish. The bar at the right edge
  has the start page and "load again"; it goes away while the page moves down.
- **Other sites** do not open, and a note says so. New windows open in the same one. A payment may leave the site,
  for a bank too, and Back leads out of it again.
- **Without internet** there is a page of ours; the account loads by itself when the internet is back.
- **Dark**: Chromium asks the site for dark colours. A site without them stays light.
- **Memory**: after ten minutes out of sight the browser is closed (`close_after_min`).
- **While driving** nothing here is limited. Only an owner who switches off "Keyboard while moving" himself cannot type
  then, as on every other page.
- Settings > Apps > Starlink > Restart closes the browser; the sign-in stays.

Settings are in `[apps.starlink]` of `deploy/carlink.example.toml`. `page_scale_pct` makes the page larger,
`enabled = false` takes the app away.

## Tests

The dish and the browser are played by fakes in `cargo test`. One test wants a real Chromium and is ignored
otherwise. It never reaches the internet:

1. Make a certificate: `openssl req -x509 -newkey rsa:2048 -nodes -keyout key.pem -out cert.pem -subj /CN=test`.
2. `python crates/carlink-apps/src/starlink/account/site.py cert.pem key.pem 18443` plays the site.
3. Start Chromium with an empty profile: `--headless=new --remote-debugging-port=19333
   --user-data-dir=<empty folder> --ignore-certificate-errors
   --host-resolver-rules="MAP starlink.com:443 127.0.0.1:18443,MAP js.stripe.com:443 127.0.0.1:18443" about:blank`.
4. `CARLINK_BROWSER=19333 cargo test -p carlink-apps --lib -- a_real_browser --ignored`.
