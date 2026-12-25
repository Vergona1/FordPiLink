#!/bin/sh
# Builds and signs build/fordpilink-location.apk on Debian 13 (the Pi, or a
# debian:trixie container). Only Debian packages are used: no Google SDK, no
# Gradle, no SDK licence. See README.md.
#
#   sh build.sh --install-deps   install the Debian packages first (needs root)
#   sh build.sh                  build
set -eu
cd "$(dirname "$0")"

PACKAGES="aapt apksigner ca-certificates curl default-jdk-headless unzip zip zipalign"

# Debian 13 no longer packages a dex compiler or an Android platform jar. These
# two packages of Debian 11 are architecture independent, so they are unpacked
# below build/ and used from there; nothing of them is installed.
POOL=pool/main/a
DX_DEB="dalvik-exchange_10.0.0+r36-1_all.deb"
DX_SHA256=8fc128db7c27253d963eb9b33de79b197162a4749d2ba69019b2fd0664cbd7fe
PLATFORM_DEB="libandroid-23-java_6.0.1+r72-6_all.deb"
PLATFORM_SHA256=8af1b6df556971dda0a6da3536ea526a838e0c363afcdd454213d8bce94793e3

die() {
    echo "build.sh: $*" >&2
    exit 1
}

case "${1:-}" in
    --install-deps)
        [ "$(id -u)" = 0 ] || die "--install-deps needs root"
        apt-get update
        # shellcheck disable=SC2086 # a list of words on purpose
        DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends $PACKAGES
        ;;
    "") ;;
    *) die "unknown argument $1" ;;
esac

for tool in aapt apksigner curl dpkg-deb javac keytool sha256sum unzip zip zipalign; do
    command -v "$tool" >/dev/null || die "$tool is missing; run sh build.sh --install-deps as root"
done

# fetch <pool directory> <file> <sha256>: downloads and unpacks into build/debs.
# The checksum, not the mirror, is what makes the file trusted.
fetch() {
    deb="build/debs/$2"
    if ! echo "$3  $deb" | sha256sum --check --status 2>/dev/null; then
        curl -fsSL --retry 3 -o "$deb.part" "https://deb.debian.org/debian/$POOL/$1/$2" ||
            curl -fsSL --retry 3 -o "$deb.part" "https://archive.debian.org/debian/$POOL/$1/$2" ||
            die "cannot download $2"
        echo "$3  $deb.part" | sha256sum --check --status || die "$2 has the wrong checksum"
        mv "$deb.part" "$deb"
    fi
    dpkg-deb -x "$deb" build/debs/root
}

sh ./test.sh

mkdir -p build/debs
rm -rf build/debs/root
fetch android-platform-dalvik "$DX_DEB" "$DX_SHA256"
fetch android-framework-23 "$PLATFORM_DEB" "$PLATFORM_SHA256"
dx_jar=build/debs/root/usr/lib/android-sdk/build-tools/debian/lib/dx.jar
# In the package this path may be a link to an absolute path, so take the file.
[ -f "$dx_jar" ] || dx_jar=$(find build/debs/root/usr/share/java -name 'com.android.dx*.jar' -type f | head -n 1)
android_jar=build/debs/root/usr/lib/android-sdk/platforms/android-23/android.jar
[ -f "$android_jar" ] || android_jar=$(find build/debs/root/usr/share -name '*android-23.jar' -type f | head -n 1)
[ -f "$dx_jar" ] || die "no dx.jar in $DX_DEB"
[ -f "$android_jar" ] || die "no android.jar in $PLATFORM_DEB"

echo "Compiling"
rm -rf build/classes build/dex build/*.apk
mkdir -p build/classes build/dex
# Java 8 class files without lambdas: that is what dx can translate.
javac -Xlint:all -Xlint:-options -Xlint:-deprecation -source 8 -target 8 \
    -encoding UTF-8 -bootclasspath "$android_jar" -d build/classes \
    src/org/fordpilink/location/*.java
java -cp "$dx_jar" com.android.dx.command.Main --dex --min-sdk-version=23 \
    --output=build/dex/classes.dex build/classes

echo "Packaging"
aapt package -f -M AndroidManifest.xml -S res -I "$android_jar" -F build/unsigned.apk
(cd build/dex && zip -q -X ../unsigned.apk classes.dex)
zipalign -f 4 build/unsigned.apk build/aligned.apk

# Android installs an update only when it has the same key as the installed app,
# so the key is made once and kept. It is ignored by git and must stay private.
if [ ! -f signing/release.keystore ]; then
    echo "Making a signing key in signing/"
    (
        umask 077
        mkdir -p signing
        head -c 24 /dev/urandom | base64 >signing/password
        rm -f signing/new.keystore
        keytool -genkeypair -keystore signing/new.keystore -storetype PKCS12 \
            -storepass:file signing/password -alias fordpilink -keyalg RSA -keysize 3072 \
            -validity 18250 -dname "CN=FordPiLink location"
        mv signing/new.keystore signing/release.keystore
    )
fi
apksigner sign --ks signing/release.keystore --ks-pass file:signing/password \
    --ks-key-alias fordpilink --min-sdk-version 23 \
    --out build/fordpilink-location.apk build/aligned.apk

echo "Verifying"
apksigner verify --min-sdk-version 23 build/fordpilink-location.apk
zipalign -c 4 build/fordpilink-location.apk
unzip -l build/fordpilink-location.apk classes.dex >/dev/null
# The icon is one of Android's own, so aapt needs the platform to read it.
badging=$(aapt dump -I "$android_jar" badging build/fordpilink-location.apk)
case "$badging" in
    *"package: name='org.fordpilink.location'"*) ;;
    *) die "the APK does not have the expected package name" ;;
esac
# The screen service must stay limited to the two navigation apps.
screen=$(aapt dump xmltree build/fordpilink-location.apk res/xml/screen_service.xml)
case "$screen" in
    *'="com.waze,com.google.android.apps.maps"'*) ;;
    *) die "the screen service is not limited to Waze and Google Maps" ;;
esac
# Only Android itself may bind the services that read other apps.
manifest=$(aapt dump xmltree build/fordpilink-location.apk AndroidManifest.xml)
for right in BIND_ACCESSIBILITY_SERVICE BIND_NOTIFICATION_LISTENER_SERVICE; do
    case "$manifest" in
        *"android.permission.$right"*) ;;
        *) die "a service that reads other apps is not protected by $right" ;;
    esac
done
rm -f build/unsigned.apk build/aligned.apk
echo "Built $(pwd)/build/fordpilink-location.apk"
