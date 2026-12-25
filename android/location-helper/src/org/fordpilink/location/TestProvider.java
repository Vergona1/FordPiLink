package org.fordpilink.location;

import android.location.Criteria;
import android.location.Location;
import android.location.LocationManager;
import android.os.SystemClock;
import android.util.Log;

/** One Android test provider ("gps" or "fused"), added when it is first needed. */
final class TestProvider {
    private static final long RETRY_MS = 5000;

    private final LocationManager manager;
    private final String name;
    private boolean added;
    private long retryAtMs;
    private String lastError;

    TestProvider(LocationManager manager, String name) {
        this.manager = manager;
        this.name = name;
    }

    /** Publishes a position as the current one. Returns whether Android took it. */
    boolean publish(Fix fix) {
        long now = SystemClock.elapsedRealtime();
        if (!added && now < retryAtMs) {
            return false;
        }
        try {
            if (!added) {
                add();
            }
            manager.setTestProviderLocation(name, location(fix));
        } catch (SecurityException e) {
            // The mock location app op is not granted (yet), or was revoked.
            failed(e, now);
            return false;
        } catch (IllegalArgumentException e) {
            // Something else removed the provider, or this Android refuses it.
            failed(e, now);
            return false;
        } catch (IllegalStateException e) {
            // Android's location service starts or ends. Without this the app would
            // end with it, and the maps would stand until it runs again.
            failed(e, now);
            return false;
        }
        if (lastError != null) {
            Log.i(FeedService.TAG, name + " provider works again");
            lastError = null;
        }
        return true;
    }

    private void failed(RuntimeException e, long now) {
        added = false;
        retryAtMs = now + RETRY_MS;
        String error = String.valueOf(e.getMessage());
        if (!error.equals(lastError)) {
            Log.w(FeedService.TAG, name + " provider refused: " + error);
            lastError = error;
        }
    }

    private void add() {
        // One left over from a killed process would make addTestProvider fail.
        removeQuietly();
        manager.addTestProvider(name,
                false, // requiresNetwork
                false, // requiresSatellite
                false, // requiresCell
                false, // hasMonetaryCost
                true, // supportsAltitude
                true, // supportsSpeed
                true, // supportsBearing
                Criteria.POWER_LOW,
                Criteria.ACCURACY_FINE);
        manager.setTestProviderEnabled(name, true);
        added = true;
    }

    /** Gives the provider name back to Android. */
    void remove() {
        if (added) {
            removeQuietly();
            added = false;
        }
    }

    private void removeQuietly() {
        try {
            manager.removeTestProvider(name);
        } catch (SecurityException e) {
            // Not allowed to mock; adding the provider reports that.
        } catch (IllegalArgumentException e) {
            // There was no such test provider.
        } catch (IllegalStateException e) {
            // Android's location service starts or ends.
        }
    }

    private Location location(Fix fix) {
        Location location = new Location(name);
        location.setLatitude(fix.latitude);
        location.setLongitude(fix.longitude);
        if (!Double.isNaN(fix.altitudeM)) {
            location.setAltitude(fix.altitudeM);
            Modern.setVerticalAccuracy(location, (float) (1.5 * fix.accuracyM));
        }
        if (!Double.isNaN(fix.speedMps)) {
            location.setSpeed((float) fix.speedMps);
            Modern.setSpeedAccuracy(location, (float) Fix.SPEED_ACCURACY_MPS);
        }
        if (!Double.isNaN(fix.bearingDeg)) {
            location.setBearing((float) fix.bearingDeg);
            // An app may take a bearing without its error for a bad one.
            Modern.setBearingAccuracy(location, (float) fix.bearingAccuracyDeg());
        }
        location.setAccuracy((float) fix.accuracyM);
        location.setTime(System.currentTimeMillis());
        location.setElapsedRealtimeNanos(SystemClock.elapsedRealtimeNanos());
        return location;
    }
}
