# FordPiLink location helper

A small Android app (`org.fordpilink.location`) that gives Waze and Google Maps
inside Waydroid the car's position. Waydroid has no GPS bridge on a desktop Linux
host, so the app reads the position from gpsd on the Pi and publishes it as
Android's `gps` and `fused` test providers, with speed and bearing. This is option
L1 of `docs/spec/06-apps-phone.md` section 1.3.7 and the one part of the project
that is not Rust. It is original code without third-party dependencies.

**State: runs on the Pi (Waydroid, Android 13).** With a simulated drive at 2 Hz the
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
| `No connection to gpsd at ...` | gpsd does not listen on the bridge, or the address differs |
| `Android refused the position: allow android:mock_location` | the grant is missing; the app retries by itself |

On the bench, `gpsfake` with a recorded NMEA track gives a moving position.

## Tests

`sh test.sh` runs the tests of parsing, timing and the connection (against a
local fake server). It needs only a JDK 17 or newer, and works in Git Bash too.

## What was checked

- On Windows with JDK 17: the tests pass, and the app compiles against the real
  `android.jar` of API 34 and 35.
- On Windows, a copy of `build.sh` ran to the end with an installed Android SDK
  (build tools 35, API 34) in place of the Debian tools, and `d8` in place of `dx`.
  The APK had valid v1, v2 and v3 signatures. This was a check only; the SDK is not
  needed for the build, and that APK was thrown away.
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
