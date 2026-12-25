# FordPiLink helper app

A small Android app (`org.fordpilink.location`) that gives Waze and Google Maps
inside Waydroid the car's position. Waydroid has no GPS bridge on a desktop Linux
host, so the app reads the position from gpsd on the Pi and publishes it as
Android's `gps` and `fused` test providers, with speed and bearing. This is option
L1 of `docs/spec/06-apps-phone.md` section 1.3.7 and the one part of the project
that is not Rust. It is original code without third-party dependencies.

It also reads and presses the screens of Waze and Google Maps for the voice
assistant, see "Screen link", and if the owner switches it on their notifications for the
next turn, see "Next turn".

**State: the position part runs on the Pi (Waydroid, Android 13); the screen link
has not run on Android yet.** With a simulated drive at 2 Hz the
`gps` and `fused` providers both showed every position, stamped within 1 ms of
its sending. See "What was checked".

## Behaviour

- `FeedService` is a foreground service. It starts on boot and after an update,
  and Android restarts it if it is killed. There is no app screen; its
  notification says what it is doing.
- It connects to `192.168.240.1:2947` (the Pi on Waydroid's bridge) and sends
  `?WATCH`. After a failure it waits 2, 4, 8, then 15 s between attempts. After 5 s
  of silence it asks gpsd for its version; after 5 more it reconnects.
- Every current fix (`mode >= 2`) is published at once. If reports pause, the last
  position is repeated once a second until it is 5 s old. When the speed is known,
  the accuracy radius grows by the distance the car may have covered. Then the app publishes nothing, and apps see the position age.
- Every position has a bearing as soon as the car has moved once: while it stands, the
  one of the last move. Bearing, speed and altitude come with an estimated error.
- When the receiver reports that it lost its fix, publishing stops at once.
- Reports buffered while the container was frozen are dropped: a report whose GNSS
  time lags the best one seen by over 3 s is not current. This uses the monotonic
  clock, so a wrong clock on the Pi does not matter here. A receiver stuck on one
  instant goes stale the same way.
- With several receivers in gpsd, one is used until it gives no fix for 3 s.

| File | Contents |
|---|---|
| `Json`, `IsoTime`, `Report`, `Fix` | parsing of gpsd's TPV messages |
| `FixFeed` | what is published and when |
| `LineReader`, `GpsdClient` | the connection |
| `TestProvider`, `FeedService`, `BootReceiver` | the Android side |
| `Element`, `Node`, `Look`, `ScreenControl` | what is read and pressed |
| `ControlRequests`, `ControlClient`, `ControlTarget` | the protocol and its connection |
| `Settle`, `Guidance` | waiting for a quiet screen; notification texts |
| `AndroidElement`, `ScreenService`, `ControlLink` | the Android side of the screen link |
| `TurnFeed`, `TurnReport` | which notifications are told, and what of them |
| `TurnListener` | the Android side of that |
| `IconShape` | the rough shape of an icon |
| `PanelWatch` | Waze's turn panel, read while Waze is in front |

## Screen link

`ScreenService` is an accessibility service. While it is on and the daemon has given
a token, the app connects to the daemon and answers its requests.

**What it can read:** the visible texts, labels, resource names and positions in the
window in use, if that window belongs to `com.waze` or `com.google.android.apps.maps`,
and the texts of new ongoing notifications of these two.

**What it does not read:** any other app, password fields, anything invisible. It
types only what the daemon sends, and it logs only the kind of request, its result and
its duration.

The limit to two apps is kept in two places. `packageNames` in
`res/xml/screen_service.xml` makes Android send events of these two only. Android
does not apply that list to reading a window, so `ScreenControl` compares the package
of the window before every look and every act, and `Look` that of every element.
Android itself would let this service read any window: the check in our code is what
prevents it.

### Protocol

The app connects to the `host` it gets the position from, TCP port 2948. One JSON
object per line, UTF-8, at most 512 KiB.

    app:    {"hello":1,"token":"<64 hex digits>"}
    daemon: {"id":7,"app":"com.waze","op":"look"}
    app:    {"id":7,"ok":{"look":3,"nodes":[{"id":0,"class":"FrameLayout","enabled":true,"bounds":[0,0,800,480]}]}}
    daemon: {"id":8,"app":"com.waze","op":"act","look":3,"action":{"do":"press","node":5}}
    daemon: {"id":9,"app":"com.waze","op":"guidance"}
    app:    {"id":9,"ok":{"lines":["..."]}}
    daemon: {"id":10,"op":"ping"}
    app:    {"id":10,"ok":{}}

- Other actions: `{"do":"set_text","node":5,"text":"..."}`, `{"do":"scroll","node":5}`
  and `{"do":"back"}`. An act answers with a new look, taken when the app has been
  quiet for 200 ms, after 1 s at most.
- An error is `{"id":7,"error":{"kind":"...","message":"..."}}`: `not_found` (the app
  is not in front, or the screen changed), `unavailable` (the button is off, or the
  app did not take the press), `invalid`, `internal`.
- A node leaves out what is empty or false. `checked` also stands for a selected
  entry. A look ends at 1500 nodes, 500 KiB or 1.5 s; what is beyond is missing.
- An act must name the newest look. The element is read again first, and nothing is
  pressed when its text, label, resource name or class, or a text inside it, differs.
  After an act, also one the app did not take, the old look is used up.
- `not_found` after an act can also mean that the act itself left the app.
- Scrolling at the end of a list is no error: the screen stays the same.
- After a failure the app waits 1, 2, 4, 8, 16, then 30 s between attempts. A daemon
  without this port costs nothing more than that, and the position is not affected.

**Guidance lines are often empty.** Without the permission to read all notifications,
Android tells the app when a notification is new or makes a sound, not when it is
updated silently, and not when it goes. Nor does it say what is already there when the
service starts. So lines are kept for 15 s only. For the next turn, a look at
the app is the better source.

Only the window in use is read. A bubble the app shows in a separate window that does
not take the focus is not seen.

### Switch it on and off

The daemon switches it on through its root helper, which also hands over a new token
at each start. With `nav.control.enabled = false` it switches it off once per start of
Android, and the app forgets its token (start extra `--ez control_off true`).

By hand, off: in Android's settings, Accessibility, FordPiLink voice control. Or with
these commands, but **they switch off the accessibility services of all other apps too**:

    sudo waydroid shell -- settings delete secure enabled_accessibility_services
    sudo waydroid shell -- settings put secure accessibility_enabled 0

While `nav.control.enabled` is true the daemon switches it on again when it next starts
the app. The position works without it.

The start extras are `--es control_token <64 hex digits> --ei control_port 2948`. The
app takes them only with a private IPv4 address as `host`, and keeps them in its private
storage, so that the link comes back when Android restarts the app.

## Next turn

`TurnListener` is a notification listener. **It is off by default.** The daemon gives it its
right only with `nav.control.turns = true`, and takes the right away without it. Reading Waze
this way probably conflicts with Waze's terms: that is the owner's choice.

Android gives a listener the notifications of **every** app. `TurnFeed` compares the package
name first and drops all but `com.waze` and `com.google.android.apps.maps` before anything
else is read. Of these two nothing is read either until the daemon has asked, and nothing any
more once its connection has ended.

It uses the connection of the screen link, so that has to be on. The daemon asks once for
each connection; then lines without an `id` come by themselves, on a thread of their own that
does not wait for a look at a screen:

    daemon: {"id":7,"op":"turns","on":true,"panel":["navBarDistance"],"screen":false}
    app:    {"id":7,"ok":{}}
    app:    {"turns":{"listening":true}}
    app:    {"turns":{"app":"com.waze","key":"<hash>","ongoing":true,"category":"...","channel":"...",
             "texts":[["title","..."]],"kinds":[["user","Person"]],"icons":[["large","<hash>"]],
             "shapes":[["large","<256 digits>"]],"age_ms":3}}
    app:    {"turns":{"app":"com.waze","key":"<hash>","gone":true,"age_ms":0}}

- After the request, and when the listener comes back, all notifications that are there are told.
- Of each notification only the newest state waits for sending. `age_ms` counts from its posting.
- `listening` false: Android took the right away or stopped the listener. All that was told is void.
- `texts` has texts, numbers and switches by field name, at most 60 of 200 characters; `kinds`
  only the type of any other value. A layout of the app's own gives `view.<resource name>`.
- An icon is only a hash of 16 digits, of the icon drawn in 32 x 32 with 4 steps for each
  colour. The picture never leaves the app.
- `shapes` has the rough shape of the same icon: 16 x 16 cells from `0` (empty) to `3` (full), row
  by row, cut to the drawing. Size, place and colour do not count.
- Nothing of a notification is logged.

**Waze's own turn panel.** Waze's notification has no turn. So when the request has a `panel`, the
accessibility service of the screen link also reads the panel while Waze is in front. It never
brings Waze to the front. `panel` has the resource names to look for:

    app:    {"turns":{"app":"com.waze","panel":"names","found":1,"nodes":[["<name>","<class>","<text>","<description>"]],"age_ms":0}}
    app:    {"turns":{"app":"com.waze","panel":"away","age_ms":0}}
    app:    {"turns":{"app":"com.waze","screen":[["<name>","<class>","9.9 xx","xxx"]],"visited":90,"with_text":12,"age_ms":0}}

- It looks after Waze changed something, at most once a second, and then only below the panel. A panel
  that stands still is confirmed every 2 s.
- `names`: found by a name. Without a distance and a road around it, the element is told once and
  looked for again after 2 s. `search`: found by its look, a distance beside a name on a screen that
  also shows a time. That search looks at up to 400 elements, so it runs at most every 10 s, then
  every 20, 40 and 60 s, also when a panel was found and lost. The pause begins at 10 s again after a
  panel that stayed.
- `found` is another number each time a panel was found anew, so it may be something else.
- With `"screen":true` in the request, which the daemon sends for its diagnostic only, what a search
  saw comes as `screen`, with every letter as `x` and every digit as `9`.
- `none`: Waze is in front without a panel, the panel went before Waze did, or reading it failed.
  `away`: another app came to the front with the panel still there; that app is not read.
- Texts of the panel go over the link only and are not logged.

By hand, on and off:

    sudo waydroid shell -- cmd notification allow_listener org.fordpilink.location/org.fordpilink.location.TurnListener
    sudo waydroid shell -- cmd notification disallow_listener org.fordpilink.location/org.fordpilink.location.TurnListener

## Build

On the Pi (Debian 13), in this directory:

    sudo apt install aapt apksigner ca-certificates curl default-jdk-headless unzip zip zipalign
    sh build.sh

Or in a container on any machine, from the repository root:

    docker run --rm -v "$PWD/android/location-helper:/src" debian:trixie sh /src/build.sh --install-deps

The result is `build/fordpilink-location.apk`.

All tools are Debian packages, so no Google SDK licence is involved. Debian 13
dropped two of the needed pieces, the dex compiler (`dalvik-exchange`) and the
platform jar (`libandroid-23-java`). The script downloads both from Debian 11's
part of the Debian archive (about 15 MB, checked against SHA-256 sums in the
script) and unpacks them below `build/`; it does not install them. This is why the
app is compiled against API 23 and uses no lambdas.

**Signing key.** The first build makes a key in `signing/`, which git ignores.
Keep a private copy: Android accepts an update only with the same key. Without it,
uninstall the app first and repeat the grant below. Never commit it.

## Install

With the Waydroid session running, on the Pi:

    waydroid app install build/fordpilink-location.apk
    sudo waydroid shell -- appops set org.fordpilink.location android:mock_location allow
    sudo waydroid shell -- am start-foreground-service -n org.fordpilink.location/.FeedService

- The second line grants the right to publish positions. It should survive reboots
  and updates, but not an uninstall.
- The third line is needed once: Android sends no boot message to an app that was
  never started.
- Another address for gpsd: add `--es host 192.168.241.1 --ei port 2947` to the
  third line. It is remembered. `ip addr show waydroid0` shows the Pi's address.

Requirements on the Pi:

- `carlinkd` serves the car's position on Waydroid's bridge itself, in gpsd's protocol, so
  gpsd is not needed and must not hold that address.
- Android's location setting must be on:
  `sudo waydroid shell -- settings put secure location_mode 3`.
- The host's `cmd location` feed must not run at the same time. Both would own the
  `gps` test provider (`apps.waydroid.mock_location_method`).

## Check that it works

    sudo waydroid shell -- logcat -s FordPiLinkLocation
    sudo waydroid shell -- dumpsys location

| Log text | Meaning |
|---|---|
| `Sending the car's position` | working |
| `Connected to gpsd, no current position` | gpsd has no fix, or no source |
| `Turns: notifications can be read` | Android has given the right for the next turn |
| `Turn panel: ...` | looking at Waze failed; the type of the first error in a row, tried again after 10 s |
| `Screen link: connected` | the daemon can read Waze and Google Maps |
| `Screen link: no connection (...)` | the daemon does not listen, or took a newer token |
| `No connection to gpsd at ...` | gpsd does not listen on the bridge, or the address differs |
| `Android refused the position: allow android:mock_location` | the grant is missing; the app retries by itself |

On the bench, `gpsfake` with a recorded NMEA track gives a moving position.

## Tests

`sh test.sh` runs the tests of parsing, timing, reading and pressing (on fake
screens) and both connections (against local fake servers). It needs only a JDK 17 or newer, and works in Git Bash too.

## What was checked

- On Windows with JDK 17: the tests pass, and the app compiles against the real
  `android.jar` of API 34 and 35.
- On Windows, a copy of `build.sh` ran to the end with an installed Android SDK
  (build tools 35, API 34) in place of the Debian tools, and `d8` in place of `dx`.
  The APK had valid v1, v2 and v3 signatures. This was a check only; the SDK is not
  needed for the build, and that APK was thrown away.
- For version 3, on Windows: the tests pass, the app compiles against the
  `android.jar` of API 35, every Android member it names exists since API 23 or
  earlier by the SDK's own list, and `aapt` packs the manifest and resources. No
  complete APK of version 3 was built.
- For version 4, on Windows: the tests pass, the app compiles against the `android.jar` of
  API 35, and `aapt` packs the manifest. It was not compiled against API 23 and no APK was built.
- For version 5, on Windows: the tests pass, and the Android side of the turns and of the screen
  link compiles against hand-written stand-ins for Android's classes. It was not compiled
  against an `android.jar`, and no APK was built.
- For version 6, on Windows: the tests pass. `TestProvider` and `Modern` were not compiled
  against an `android.jar`, and no APK was built.
- **UNCONFIRMED on a real Waydroid:** whether Waze shows its turn panel to an accessibility
  service, under which names, and what shapes the arrows of Google Maps have.
- **UNCONFIRMED on a real Waydroid:** the whole screen link, and how much Waze and
  Google Maps show to an accessibility service.
- **Not run:** `build.sh` with the Debian packages, because Docker was not running.
  So the downloads and their checksums, `dx`, the API 23 `android.jar` and Debian
  13's `aapt` are untested. That the two Debian 11 packages contain the needed
  files comes from Debian's file lists and package source.
- **UNCONFIRMED on a real Waydroid:** the install and `am` commands, whether the
  `fused` provider can be replaced (Google Play services may ignore it), and
  whether Waze accepts mock positions.

## Notes

- `ACCESS_FINE_LOCATION` is declared as the spec asks. Publishing needs only the app
  op, so the permission can stay ungranted.
- `targetSdkVersion` is 33, the Android of the container; newer calls than the
  API 23 platform has are in `Modern.java`.
- gpsd's `altHAE` is preferred over `altMSL`, because Android defines altitude above
  the ellipsoid.

## REQUESTS

- `carlink-apps`: with `mock_location_method = "companion"`, or `"auto"` with
  the package installed, start the service with the third install command after the
  container is ready, and do not run the `cmd location` feed.
- Install files: the `gpsd.socket` drop-in above and the three install commands.
