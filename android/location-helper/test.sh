#!/bin/sh
# Runs the tests of everything that does not need Android. Needs only a JDK, 17
# or newer, so it also works on a development machine (on Windows in Git Bash).
set -eu
cd "$(dirname "$0")"

out=build/test-classes
rm -rf "$out"
mkdir -p "$out"

# The classes that use android.* are left out; build.sh compiles them.
src=src/org/fordpilink/location
javac -Xlint:all -Xlint:-options -Xlint:-try -source 8 -target 8 -encoding UTF-8 -d "$out" \
    "$src/Fix.java" "$src/FixFeed.java" "$src/GpsdClient.java" "$src/IsoTime.java" \
    "$src/Json.java" "$src/LineReader.java" "$src/Report.java" \
    test/org/fordpilink/location/Tests.java
java -cp "$out" org.fordpilink.location.Tests
